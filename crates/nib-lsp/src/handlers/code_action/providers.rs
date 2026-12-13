//! Query the local index on demand. A match suggests a provider but
//! says nothing about the executable on the current PATH.
use gen_lsp_types as lsp;
use nib_analysis::{
  Db as _,
  callee,
  nixon::ast::{AstNode as _, AttributeSet, Expression, Lambda},
  origin,
  phase::{BUILD, CHECK, INSTALL_CHECK, PROPAGATED, Phase},
  syntax,
};
use nib_eval::{
  Limits,
  Run,
  process::{self, Invocation},
};
use nib_lint::{TextEdit, edit, hooks};
use serde_json::{Value, json};

use crate::{Error, Snapshot, handlers::command::Background};

pub(super) const COMMAND: &str = "nib.findProviders";

fn valid(name: &str) -> bool {
  !name.is_empty()
    && name.len() <= 128
    && !name.starts_with(['-', '.'])
    && name
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
}

pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  let (snapshot, document) = (cursor.snapshot, cursor.document);
  let Some(word) = hooks::cursor_at(
    &snapshot.db,
    document.file,
    &cursor.analysis.parsed,
    &cursor.analysis.map,
    cursor.range.start(),
  )
  .filter(|w| w.kind == hooks::Kind::Command && valid(w.text) && !w.locals.contains_key(w.text)) else {
    return Vec::new();
  };
  let model = word.build.hooks();
  if model.functions().any(|f| f.name == word.text)
    || model
      .environment
      .as_ref()
      .is_some_and(|env| env.tools.contains_key(word.text))
  {
    return Vec::new();
  }
  let cached = document
    .providers
    .lock()
    .ok()
    .and_then(|map| map.get(word.text).cloned());
  if let Some(names) = cached {
    let lines = document.lines(snapshot.encoding());
    return names
      .iter()
      .filter_map(|name| {
        let (input, edits) =
          add_native_input(&cursor.analysis.parsed, &cursor.analysis.map, &word, name)?;
        edit::checked(
          &document.text,
          &edits,
          snapshot.db.settings().pipe_operators(&snapshot.db),
        )?;
        Some(super::action(
          format!("Add `{name}` to {input}"),
          lsp::CodeActionKind::QuickFix,
          document,
          edits.iter().map(|e| lines.edit(e)).collect(),
          None,
          None,
        ))
      })
      .collect();
  }
  if process::resolve("nix-locate").is_none() {
    return Vec::new();
  }
  let title = format!("Find packages providing `{}`", word.text);
  vec![super::quick_fix(super::command(title, COMMAND, vec![
    json!(document.uri),
    json!(word.text),
  ]))]
}

pub(in crate::handlers) fn add_native_input(
  parsed: &nib_analysis::Parsed,
  map: &nib_analysis::ScopeMap,
  site: &hooks::Cursor<'_>,
  name: &str,
) -> Option<(&'static str, Vec<TextEdit>)> {
  let text = parsed.text();
  let mut edits = Vec::new();
  let pattern = Lambda::cast(parsed.root().child_nodes().next()?)?.parameter_pattern()?;
  let set = site.build.drv.attrs;
  let input = site.phase.native_input();
  let scope = map.scope_at(syntax::trimmed_range(set.syntax()).start());
  if set.is_recursive()
    || !map.enclosing_withs(scope).is_empty()
    || site.build.hooks().native_inputs.contains(name)
  {
    return None;
  }
  let package = |key| origin::lookup(map, parsed.document(), scope, key);
  let arg = if package(name).is_some_and(|p| {
    p.package()
      .is_some_and(|path| matches!(path,[n] if n==name))
  }) {
    name.to_owned()
  } else if package("pkgs").is_some_and(|p| p.package() == Some(&[])) {
    format!("pkgs.{name}")
  } else {
    if map.lookup(scope, name).is_some() || map.references().iter().any(|r| &*r.name == name) {
      return None;
    }
    let first = pattern.parameters().next()?;
    edits.push(edit::insert_before_entry(
      text,
      first.syntax(),
      &format!("{name},"),
    )?);
    name.to_owned()
  };
  if callee::has_entry(set, input) {
    let Expression::List(list) = callee::binding(set, input)?.value()? else {
      return None;
    };
    if list
      .items()
      .any(|v| syntax::last_name(v.syntax()).as_deref() == Some(name))
    {
      return None;
    }
    let open = syntax::first_significant_token(list.syntax())?;
    let pos = open.range().end();
    let tail = &text[pos.as_usize()..];
    let whitespace = &tail[..tail.len() - tail.trim_start().len()];
    let sep = if whitespace.contains('\n') && list.items().next().is_some() {
      whitespace
    } else {
      " "
    };
    let end = if whitespace.is_empty() { " " } else { "" };
    edits.push(TextEdit::insert(pos, format!("{sep}{arg}{end}")));
  } else {
    edits.push(insert_input(text, set, input, &arg)?);
  }
  Some((input, edits))
}

// Only order the new list. Unknown attributes and existing bindings stay put.
fn insert_input(text: &str, set: AttributeSet<'_, '_>, input: &str, arg: &str) -> Option<TextEdit> {
  const ORDER: &[&str] = &[
    BUILD.native,
    BUILD.host,
    PROPAGATED.native,
    PROPAGATED.host,
    "configureFlags",
    "cmakeFlags",
    "mesonFlags",
    "makeFlags",
    "buildFlags",
    Phase::Unpack.name(),
    Phase::Patch.name(),
    Phase::Configure.name(),
    Phase::Build.name(),
    Phase::Check.gate().0,
    CHECK.native,
    CHECK.host,
    Phase::Check.name(),
    Phase::Install.name(),
    Phase::Fixup.name(),
    Phase::InstallCheck.gate().0,
    INSTALL_CHECK.native,
    INSTALL_CHECK.host,
    Phase::InstallCheck.name(),
    Phase::Dist.name(),
    "passthru",
    "meta",
  ];
  let later = &ORDER[ORDER.iter().position(|&name| name == input)? + 1..];
  let follows = |name: &str| {
    let key = Phase::of_script(name).map_or(name, |phase| phase.name());
    later.contains(&key)
  };
  let entry = format!("{input} = [ {arg} ];");
  if let Some(next) = set.entries().find(|&e| callee::binds(e, follows)) {
    return edit::insert_before_entry(text, edit::entry_node(next), &entry);
  }
  edit::insert_entry(text, set, &entry)
}

pub(super) fn run(
  snapshot: Snapshot,
  args: &[Value],
  token: Option<lsp::ProgressToken>,
) -> Result<Value, Error> {
  let uri = args
    .first()
    .and_then(|v| serde_json::from_value(v.clone()).ok())
    .ok_or_else(|| Error::invalid_params("expected document URI"))?;
  let doc = snapshot.document(&uri)?.clone();
  let name = args
    .get(1)
    .and_then(Value::as_str)
    .filter(|n| valid(n))
    .ok_or_else(|| Error::invalid_params("expected executable name"))?;
  let program = process::resolve("nix-locate")
    .ok_or_else(|| Error::request_failed("nix-locate unavailable"))?;
  let limits = Limits::from_config(&snapshot.eval);
  let background = Background::begin(&snapshot, token, format!("Looking up `{name}`"));
  drop(snapshot);
  let mut args = [
    "--at-root",
    "--whole-name",
    "--minimal",
    "-t",
    "x",
    "-t",
    "s",
  ]
  .map(str::to_owned)
  .to_vec();
  args.push(format!("/bin/{name}"));
  let output = Invocation {
    program,
    args,
    arg0: None,
    env: std::env::var_os("NIX_INDEX_DATABASE")
      .map(|dir| ("NIX_INDEX_DATABASE", dir))
      .into_iter()
      .collect(),
    cwd: None,
  }
  .run(&Run {
    limits,
    cancel: background.cancel().clone(),
  })
  .map_err(|e| background.fail(nib_eval::error_chain(&e)))?;
  let mut names = output
    .lines()
    .filter_map(|s| s.strip_suffix(".out").or_else(|| s.strip_suffix(".bin")))
    .filter(|s| syntax::is_identifier(s))
    .map(str::to_owned)
    .collect::<Vec<_>>();
  names.sort();
  names.dedup();
  names.truncate(12);
  let message = if names.is_empty() {
    format!("No direct top-level provider found for `{name}`")
  } else {
    format!(
      "`{name}` providers include {}. Reopen code actions to add a package.",
      names.join(", ")
    )
  };
  background.end(message.clone());
  doc.ensure_current()?;
  if let Ok(mut cache) = doc.providers.lock() {
    if cache.len() >= 32 {
      cache.clear();
    }
    cache.insert(name.to_owned(), names.clone());
  }
  background
    .outbox()
    .notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
      kind: lsp::MessageType::Info,
      message,
    });
  Ok(json!(names))
}
