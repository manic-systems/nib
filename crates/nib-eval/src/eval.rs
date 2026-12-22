//! Strict JSON evaluation of live workspace files under [`Limits`] and
//! [`Cancel`].
//!
//! Queries use the user's store so `fetchTree` can find existing inputs.
//! By default the store is read-only and import from derivation is disabled.
//! Enabling it permits builds on CppNix and Lix. iets still receives
//! `--readonly-mode`.

use std::path::PathBuf;

use nib_analysis::syntax::quote;
use serde::Serialize;

#[cfg(doc)] use crate::{Cancel, Limits};
use crate::{
  EvalError,
  Kind,
  failure,
  inputs::LookupEntry,
  process::{Output, error_message},
};

/// How many functions to give one process at most, which keeps the command line
/// well below the limits of the system.
pub(crate) const BATCH_SIZE: usize = 40;

/// Working directory, lookup path and import policy for an evaluation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Context {
  /// The working directory, against which relative paths in the
  /// expression resolve.
  pub dir:                    Option<PathBuf>,
  /// Entries passed with `-I`. Evaluation drops the inherited `NIX_PATH`.
  pub lookup_path:            Vec<LookupEntry>,
  /// Allow imports from derivation outputs, which may require a build.
  pub import_from_derivation: bool,
}

/// Builds strict JSON evaluation arguments for the selected implementation.
///
/// CppNix and Lix use `nix-instantiate`. Native `iets eval --impure`
/// avoids forwarding `--log-format` to another Nix.
#[must_use]
pub fn arguments(kind: Kind, expression: &str, context: &Context) -> Vec<String> {
  let mut args = Vec::new();
  if kind == Kind::Iets {
    args.extend(["eval", "--impure", "--readonly-mode"].map(str::to_owned));
  } else if !context.import_from_derivation {
    args.push("--readonly-mode".to_owned());
  }
  args.extend(
    [
      "--option",
      "allow-import-from-derivation",
      if context.import_from_derivation {
        "true"
      } else {
        "false"
      },
      "--log-format",
      "internal-json",
      "--show-trace",
    ]
    .map(str::to_owned),
  );
  if kind != Kind::Iets {
    args.push("--eval".to_owned());
  }
  args.extend(["--strict", "--json"].map(str::to_owned));
  args.extend(lookup_args(&context.lookup_path));
  args.push("--expr".to_owned());
  args.push(expression.to_owned());
  args
}

/// Builds the arguments that evaluate each of `functions`, of one argument
/// `{ target }`, to a line of JSON.
///
/// All of them share the value of `target`. Not for iets, whose `eval` takes
/// one expression.
#[must_use]
pub fn batch_arguments(
  kind: Kind,
  target: &str,
  functions: &[String],
  context: &Context,
) -> Vec<String> {
  let (first, rest) = functions
    .split_first()
    .map_or(("null", functions), |(first, rest)| (first.as_str(), rest));
  let mut args = arguments(kind, first, context);
  for function in rest {
    args.extend(["--expr".to_owned(), function.clone()]);
  }
  args.extend(["--arg", "target", target].map(str::to_owned));
  args
}

/// Decodes a successful evaluation or parses its error output.
///
/// # Errors
///
/// Returns [`EvalError::Evaluation`] for a reported error,
/// [`EvalError::Failed`] for other unsuccessful exits and [`EvalError::Output`]
/// for invalid JSON on success.
pub fn read_output(command: &str, output: &Output) -> Result<serde_json::Value, EvalError> {
  if !output.success {
    return Err(failed(command, output));
  }
  serde_json::from_str(&output.stdout).map_err(|cause| {
    EvalError::Output {
      command: command.to_owned(),
      cause,
    }
  })
}

pub(crate) fn lookup_args(lookup_path: &[LookupEntry]) -> impl Iterator<Item = String> + '_ {
  lookup_path.iter().flat_map(|entry| {
    let path = if entry.prefix.is_empty() {
      entry.path.display().to_string()
    } else {
      format!("{}={}", entry.prefix, entry.path.display())
    };
    ["-I".to_owned(), path]
  })
}

pub(crate) fn failed(command: &str, output: &Output) -> EvalError {
  failure::parse(&output.stderr).map_or_else(
    || {
      EvalError::Failed {
        command: command.to_owned(),
        status:  output.status.clone(),
        stderr:  error_message(&output.stderr),
      }
    },
    EvalError::Evaluation,
  )
}

/// Encodes `value` as a quoted JSON string for `builtins.fromJSON`.
///
/// Uses JSON `null` if serialisation fails.
#[must_use]
pub fn json_literal(value: &impl Serialize) -> String {
  let json = serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned());
  format!("(builtins.fromJSON {})", quote(&json))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn arguments_per_implementation() {
    let context = Context {
      dir:                    None,
      lookup_path:            vec![LookupEntry {
        prefix: "nixpkgs".to_owned(),
        path:   PathBuf::from("/p"),
      }],
      import_from_derivation: false,
    };
    assert_eq!(
      arguments(Kind::CppNix, "1", &context).join(" "),
      "--readonly-mode --option allow-import-from-derivation false --log-format internal-json \
       --show-trace --eval --strict --json -I nixpkgs=/p --expr 1"
    );
    assert_eq!(
      arguments(Kind::Iets, "1", &context).join(" "),
      "eval --impure --readonly-mode --option allow-import-from-derivation false --log-format \
       internal-json --show-trace --strict --json -I nixpkgs=/p --expr 1"
    );
  }

  #[test]
  fn literals_escape_interpolation() {
    assert_eq!(quote("a\"b\\c${d}$e\n"), r#""a\"b\\c\${d}$e\n""#);
    assert_eq!(
      json_literal(&"x"),
      r#"(builtins.fromJSON "\"x\"")"#.to_owned()
    );
  }
}
