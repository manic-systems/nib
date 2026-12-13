//! Wrapper command and option signatures.
use nib_analysis::{
  arguments::nixpkgs,
  callee,
  nixon::ast::{Apply, AstNode as _, Binding, Expression},
  origin,
  packages,
  resolve::unparenthesise,
};

use crate::{bash::Word, build::Build, shell::Script};

pub(crate) const COMMANDS: &[&str] = &[
  "makeWrapper",
  "makeShellWrapper",
  "makeBinaryWrapper",
  "wrapProgram",
  "wrapProgramShell",
  "wrapProgramBinary",
];

/// One command or option, with positional operands in consumption order.
#[derive(Clone, Copy)]
pub struct Signature {
  /// Literal command or flag.
  pub name: &'static str,
  /// Required arguments, excluding the command or flag.
  pub args: &'static [&'static str],
  /// Meaning of the operation.
  pub doc:  &'static str,
}

impl Signature {
  /// Display form used in hover, signature help and diagnostics.
  #[must_use]
  pub fn label(self) -> String {
    std::iter::once(self.name)
      .chain(self.args.iter().copied())
      .collect::<Vec<_>>()
      .join(" ")
  }
}

const fn sig(name: &'static str, args: &'static [&'static str], doc: &'static str) -> Signature {
  Signature { name, args, doc }
}

const PATH_ARGS: &[&str] = &["VAR", "SEP", "VALUE"];
const COMMON: &[Signature] = &[
  sig("--set", &["VAR", "VALUE"], "Set an environment variable."),
  sig(
    "--set-default",
    &["VAR", "VALUE"],
    "Set a variable only if unset.",
  ),
  sig("--unset", &["VAR"], "Remove an environment variable."),
  sig("--prefix", PATH_ARGS, "Prepend VALUE to VAR using SEP."),
  sig("--suffix", PATH_ARGS, "Append VALUE to VAR using SEP."),
  sig(
    "--prefix-unchecked",
    PATH_ARGS,
    "Prepend without checking for empty segments.",
  ),
  sig(
    "--suffix-unchecked",
    PATH_ARGS,
    "Append without checking for empty segments.",
  ),
  sig("--argv0", &["NAME"], "Set the process name."),
  sig("--inherit-argv0", &[], "Inherit the wrapper's argv[0]."),
  sig(
    "--resolve-argv0",
    &[],
    "Resolve a bare argv[0] through PATH.",
  ),
  sig("--chdir", &["DIR"], "Change working directory."),
  sig("--add-flag", &["ARG"], "Prepend one argument."),
  sig("--append-flag", &["ARG"], "Append one argument."),
  sig("--add-flags", &["ARGS"], "Prepend a list of arguments."),
  sig("--append-flags", &["ARGS"], "Append a list of arguments."),
];
const SHELL: &[Signature] = &[
  sig(
    "--run",
    &["COMMAND"],
    "Run a shell command before starting the program.",
  ),
  sig("--prefix-each", PATH_ARGS, "Prepend each word in VALUE."),
  sig("--suffix-each", PATH_ARGS, "Append each word in VALUE."),
  sig("--prefix-contents", PATH_ARGS, "Prepend values from files."),
  sig("--suffix-contents", PATH_ARGS, "Append values from files."),
];

/// The wrapper signature at a particular word.
#[derive(Clone, Copy)]
pub struct Position {
  /// Command or option accepting this argument.
  pub signature:    Signature,
  /// Zero-based operand index, absent on command and option names.
  pub active:       Option<usize>,
  /// Cursor is on an option name or at the start of a new option.
  pub option:       bool,
  shell:            Option<bool>,
  pub(crate) start: usize,
}

impl Position {
  pub(crate) fn new(build: &Build<'_>, name: &str) -> Option<Self> {
    let name = *COMMANDS.iter().find(|s| **s == name)?;
    let shell = match name {
      "makeShellWrapper" | "wrapProgramShell" => Some(true),
      "makeBinaryWrapper" | "wrapProgramBinary" => Some(false),
      _ => {
        let inputs = &build.hooks().native_inputs;
        let shell = inputs.contains("makeWrapper") || inputs.contains("makeShellWrapper");
        let binary = inputs.contains("makeBinaryWrapper");
        // An extended builder can add a second provider through its own
        // setup hooks. Avoid inferring which definition wins in that case.
        let direct = build.drv.name == "mkDerivation"
          && matches!(
            callee::binding(build.drv.attrs, nib_analysis::phase::BUILD.native)
              .and_then(Binding::value),
            Some(Expression::List(_))
          );
        (shell != binary && (shell || direct)).then_some(shell)
      },
    };
    let signature = if name.starts_with("wrap") {
      sig(name, &["PROGRAM"], "Wrap an installed executable in place.")
    } else {
      sig(
        name,
        &["EXECUTABLE", "DESTINATION"],
        "Create a wrapper at DESTINATION.",
      )
    };
    Some(Self {
      signature,
      active: None,
      option: false,
      shell,
      start: 0,
    })
  }

  /// Lists common options plus shell-only options for a known shell wrapper.
  pub fn options(self) -> impl Iterator<Item = Signature> {
    COMMON
      .iter()
      .chain(SHELL.iter().filter(move |_| self.shell == Some(true)))
      .copied()
  }

  pub(crate) fn select(&mut self, flag: &str, index: usize) -> bool {
    let Some(&signature) = COMMON.iter().chain(SHELL).find(|s| s.name == flag) else {
      return false;
    };
    if self.shell == Some(false) && SHELL.iter().any(|s| s.name == flag) {
      return false;
    }
    self.signature = signature;
    self.start = index + 1;
    self.active = None;
    true
  }

  // A flag can itself be an operand. Stop at the first word whose role
  // or expansion is uncertain and return its index.
  pub(crate) fn consume(
    &mut self,
    build: &Build<'_>,
    script: &Script,
    args: &[Word<'_>],
  ) -> Result<(), usize> {
    for (i, arg) in args.iter().enumerate() {
      if i == self.start + self.signature.args.len() {
        if !self.select(script.static_text(arg).unwrap_or_default(), i) {
          return Err(i);
        }
      } else if (self.start == 0 && script.static_text(arg).is_some_and(|s| s.starts_with("--")))
        || !single(build, script, arg)
      {
        return Err(i);
      }
    }
    let active = args.len() - self.start;
    self.option = active == self.signature.args.len();
    self.active = (!self.option).then_some(active);
    Ok(())
  }
}

// A simple package reference produces one store path. A path constructed
// by lib.makeBinPath also supplies evidence for a missing separator.
pub(crate) fn path_list(build: &Build<'_>, script: &Script, word: &Word<'_>) -> Option<bool> {
  let raw = word.raw.trim_matches(['"', '\'']);
  if raw.contains(['$', '*', '?', '[', '{', '\\']) {
    return None;
  }
  let offset = raw.find("__nib_expr__")?;
  if offset != 0 || raw.matches("__nib_expr__").count() != 1 {
    return None;
  }
  let id = script.expression(word.range.start + usize::from(word.raw != raw))?;
  let node = unparenthesise(build.parsed.document().element(id)?.as_node()?);
  let resolve = |n| origin::resolve(build.scopes, build.parsed.document(), n);
  if let Some(apply) = Apply::cast(node) {
    let f = resolve(apply.function()?.syntax());
    if f.library("meta", "getExe") {
      return Some(false);
    }
    return (raw == "__nib_expr__"
      && ["makeBinPath", "makeLibraryPath"]
        .iter()
        .any(|key| f.library("strings", key)))
    .then_some(true);
  }
  let target = resolve(node);
  let [name] = target.package()? else {
    return None;
  };
  let root = nixpkgs(build.db, build.file)?;
  (packages::variant_of(build.db, &root, name).is_some()
    || packages::source(build.db, &root, name).is_some())
  .then_some(false)
}

fn single(build: &Build<'_>, script: &Script, word: &Word<'_>) -> bool {
  let raw = word.raw;
  if raw.contains("__nib_expr__") {
    return path_list(build, script, word).is_some();
  }
  if raw.starts_with(['"', '\'']) && raw.ends_with(['"', '\'']) && !raw.contains('@') {
    return true;
  }
  if raw.contains(['*', '?', '[', '{']) {
    return false;
  }
  script.static_text(word).is_some() || raw.strip_prefix("$out/").is_some_and(|s| !s.contains('$'))
}
