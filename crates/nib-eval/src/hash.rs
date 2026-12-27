//! Fixed-output hashes from `nix-build`.
//!
//! A mismatched hash makes Nix report the actual hash after `got:`.

use nib_analysis::hash::parse_sri;
use nib_config::EvalSection;
use serde::{Deserialize, Serialize};

use crate::{
  Cancel,
  EvalError,
  NixCli,
  Run,
  eval::{self, Context},
  process::Output,
};

/// Result of checking a fixed-output derivation's declared hash.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "outcome")]
pub enum HashOutcome {
  /// The declared hash was right: the build succeeded.
  Matched,
  /// The actual hash differs from the declared hash.
  Mismatch {
    /// The hash Nix found, in SRI form, such as `sha256-...=`.
    got:       String,
    /// The hash the derivation declared, in SRI form, when Nix printed it.
    specified: Option<String>,
  },
}

/// Builds a fixed-output derivation in the user's store to check its hash.
///
/// May download sources. Uses [`crate::process::FETCH_TIMEOUT`] with remote
/// builders and import from derivation disabled.
///
/// # Errors
///
/// Fails if evaluation is disabled, Nix cannot run, the build times out
/// or is cancelled, or a failure contains no recognised hash mismatch.
pub fn fill(
  section: &EvalSection,
  expression: &str,
  context: &Context,
  cancel: &Cancel,
) -> Result<HashOutcome, EvalError> {
  let run = Run::fetch(section, cancel)?;
  NixCli::new(&section.binary, run.limits)?.fixed_output_hash(expression, context, &run)
}

/// Builds `nix-build` arguments with no output link, remote builders or
/// imports from derivations.
#[must_use]
pub fn arguments(expression: &str, context: &Context) -> Vec<String> {
  let mut args = vec!["--no-out-link".to_owned()];
  // A fetch gains nothing from a remote builder, and reaching one may ask
  // for credentials.
  args.extend(
    [
      "--option",
      "allow-import-from-derivation",
      "false",
      "--option",
      "builders",
      "",
      "--log-format",
      "internal-json",
    ]
    .map(str::to_owned),
  );
  args.extend(eval::lookup_args(&context.lookup_path));
  args.push("--expr".to_owned());
  args.push(expression.to_owned());
  args
}

/// Reads the output of a build.
///
/// # Errors
///
/// Returns [`EvalError::Evaluation`] when the build failed without a hash
/// mismatch, such as an evaluation error or a failed download, and
/// [`EvalError::Failed`] when Nix printed no error record.
pub fn read_output(command: &str, output: &Output) -> Result<HashOutcome, EvalError> {
  if output.success {
    return Ok(HashOutcome::Matched);
  }
  let error = eval::failed(command, output);
  let outcome = match &error {
    EvalError::Evaluation(failure) => mismatch(&failure.message),
    _ => None,
  };
  outcome.ok_or(error)
}

fn mismatch(message: &str) -> Option<HashOutcome> {
  let (_, hashes) = message.split_once("hash mismatch")?;
  let after = |label: &str| {
    let (_, rest) = hashes.split_once(label)?;
    parse_sri(rest.split_whitespace().next()?).map(|hash| hash.to_sri())
  };
  Some(HashOutcome::Mismatch {
    got:       after("got:")?,
    specified: after("specified:"),
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  const EMPTY_SRI: &str = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
  const ZERO_SRI: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

  fn read(raw_msg: &str) -> Result<HashOutcome, EvalError> {
    let record = serde_json::json!({ "action": "msg", "level": 0, "raw_msg": raw_msg });
    read_output("nix-build", &Output {
      success: false,
      status:  "exit status: 102".to_owned(),
      stdout:  String::new(),
      stderr:  format!("warning: unknown setting\n@nix {record}\n"),
    })
  }

  #[test]
  fn reads_mismatches() {
    // CppNix, then Lix with its extra lines.
    for raw_msg in [
      format!(
        "hash mismatch in fixed-output derivation '/nix/store/x.drv':
  specified: \u{1b}[35;1m{ZERO_SRI}\u{1b}[0m
     got:    \u{1b}[35;1m{EMPTY_SRI}\u{1b}[0m"
      ),
      format!(
        "hash mismatch in fixed-output derivation '/nix/store/x.drv':
    likely URL: file:///x
     specified: \u{1b}[35;1m{ZERO_SRI}\u{1b}[0m
           got: \u{1b}[35;1m{EMPTY_SRI}\u{1b}[0m
 expected path: /nix/store/x
      got path: /nix/store/y"
      ),
    ] {
      let outcome = read(&raw_msg);
      assert!(
        matches!(
          &outcome,
          Ok(HashOutcome::Mismatch { got, specified: Some(specified) })
            if got == EMPTY_SRI && specified == ZERO_SRI
        ),
        "{outcome:?}"
      );
    }
    for raw_msg in ["hash mismatch: got: nonsense", "something else"] {
      let outcome = read(raw_msg);
      assert!(
        matches!(&outcome, Err(EvalError::Evaluation(failure)) if failure.message == raw_msg),
        "{outcome:?}"
      );
    }
  }
}
