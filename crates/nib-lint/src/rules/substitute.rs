use crate::{
  Context,
  Fix,
  Tag,
  TextEdit,
  bash::{Command, Word},
  shell::Script,
};

define_rule! {
  DEPRECATED_SUBSTITUTE {
    name: "deprecated-substitute",
    summary: "Deprecated `--replace` flag",
    category: Deprecated,
    default: On(Warning),
    check: command(&["substitute", "substituteInPlace"], deprecated),
  }
}

define_rule! {
  SUBSTITUTE_MISSING_FILE {
    name: "substitute-missing-file",
    summary: "Missing `substituteInPlace` file",
    category: Correctness,
    default: On(Warning),
    check: command(&["substituteInPlace"], missing_file),
  }
}

// File operands precede every option. Preserve their source words so a
// diagnostic can point to the original flag without rebuilding the command.
fn operands<'a, 's>(cmd: &'a Command<'s>) -> Option<(&'a [Word<'s>], &'a [Word<'s>])> {
  let count = match cmd.name.raw {
    "substitute" => 2,
    "substituteInPlace" => {
      cmd
        .args
        .iter()
        .position(|word| word.raw.starts_with("--"))?
    },
    _ => return None,
  };
  cmd.args.split_at_checked(count)
}

fn missing_file(
  context: &mut Context<'_>,
  _: &crate::build::Build<'_>,
  script: &Script,
  cmd: &Command<'_>,
) {
  if let Some(([], [first, ..])) = operands(cmd)
    && let Some(range) = script.literal_range(first)
  {
    context.report(range, "missing file before `substituteInPlace` options");
  }
}

fn deprecated(
  context: &mut Context<'_>,
  _: &crate::build::Build<'_>,
  script: &Script,
  cmd: &Command<'_>,
) {
  let Some((files, mut options)) = operands(cmd) else {
    return;
  };
  if files.is_empty()
    || !files.iter().all(|word| one_argument(script, word))
    || (cmd.name.raw == "substituteInPlace"
      && files.iter().any(|word| {
        script
          .static_text(word)
          .is_some_and(|s| s.starts_with("--"))
      }))
  {
    return;
  }
  while let Some((flag, rest)) = options.split_first() {
    let option = flag.raw;
    let count = match option {
      "--replace" | "--replace-quiet" | "--replace-warn" | "--replace-fail" | "--subst-var-by" => 2,
      "--subst-var" => 1,
      _ => return,
    };
    let Some((values, remaining)) = rest.split_at_checked(count) else {
      return;
    };
    if option == "--replace"
      && let Some(range) = script.literal_range(flag)
    {
      context
        .report(range, "`--replace` is deprecated")
        .tag(Tag::Deprecated)
        .note("on no match, `--replace-fail` fails and `--replace-warn` warns")
        .fix(Fix::unsafe_("Use `--replace-warn`", vec![
          TextEdit::replace(range, "--replace-warn"),
        ]))
        .fix(Fix::unsafe_("Use `--replace-fail`", vec![
          TextEdit::replace(range, "--replace-fail"),
        ]));
    }
    if !values.iter().all(|word| one_argument(script, word)) {
      return;
    }
    options = remaining;
  }
}

// Don't guess where the next flag starts after expansion, a quoted flag
// posing as a file, or a Nix interpolation that might inject arguments.
fn one_argument(script: &Script, word: &Word<'_>) -> bool {
  script.static_text(word).is_some() && !word.raw.contains(['*', '?', '[', '{'])
}

define_rule! {
  SOURCE_MISMATCH {
    name: "source-mismatch",
    summary: "Substitution missing from the local source",
    category: Correctness,
    default: Off(Warning),
    check: derivation(source_mismatch),
  }
}

fn source_mismatch<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  use std::io::Read as _;

  use nib_analysis::{
    callee,
    source::{Source, child},
  };
  const LIMIT: u64 = 1024 * 1024;
  let drv = build.drv;
  let set = drv.attrs;
  if !build.standard_dispatch()
    || [
      "patchPhase",
      "dontPatch",
      "preUnpack",
      "patches",
      "prePatch",
    ]
    .iter()
    .any(|k| callee::has_entry(set, k))
  {
    return;
  }
  let Some(script) = build.body("postPatch").and_then(crate::build::Body::script) else {
    return;
  };
  let Some(cmd) = script.first_command() else {
    return;
  };
  if script.static_text(&cmd.name) != Some("substituteInPlace") {
    return;
  }
  let Some(([file], [flag, old, _, ..])) = operands(&cmd) else {
    return;
  };
  if flag.raw != "--replace-fail" || !one_argument(script, file) {
    return;
  }
  let Some(name) = script.static_text(file) else {
    return;
  };
  let Some(root) = Source::root(context.db, context.file, drv) else {
    return;
  };
  let Some(path) = child(&root, name) else {
    return;
  };
  match path.metadata() {
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      if let Some(range) = script.literal_range(file) {
        context.report(range, format!("`{name}` missing from source"));
      }
      return;
    },
    Ok(meta) if meta.is_file() && meta.len() <= LIMIT => {},
    _ => return,
  }
  let (Some(needle), Some(range)) = (script.static_text(old), script.literal_range(old)) else {
    return;
  };
  if needle.is_empty() || !one_argument(script, old) {
    return;
  }
  let Ok(input) = std::fs::File::open(path) else {
    return;
  };
  let mut text = String::new();
  if input.take(LIMIT + 1).read_to_string(&mut text).is_ok()
    && text.len() as u64 <= LIMIT
    && !text.contains('\0')
    && !text.contains(needle)
  {
    context.report(range, format!("no match in `{name}`"));
  }
}
