//! Fixed-output hashes from `nix-build`.
//!
//! A mismatched hash makes Nix report the actual hash after `got:`.
//! [`parse_mismatch`] accepts both structured records and plain text.

use nib_analysis::hash::parse_sri;
use nib_config::EvalSection;
use serde::{Deserialize, Serialize};

use crate::{
  Cancel,
  EvalError,
  Kind,
  NixCli,
  Run,
  eval::{self, Context},
  failure::{record, strip_ansi},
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
/// Fails if `section.enable` is false, Nix cannot run, the build times out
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
pub fn arguments(kind: Kind, expression: &str, context: &Context) -> Vec<String> {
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
    ]
    .map(str::to_owned),
  );
  // iets hands `--log-format` to a real Nix in classic mode; the text
  // carries the same message.
  if kind != Kind::Iets {
    args.extend(["--log-format", "internal-json"].map(str::to_owned));
  }
  args.extend(eval::lookup_args(&context.lookup_path));
  // `-E` rather than `--expr`: iets's classic `nix-build` lists only the
  // short form.
  args.push("-E".to_owned());
  args.push(expression.to_owned());
  args
}

/// Reads the output of a build.
///
/// # Errors
///
/// Returns [`EvalError::Evaluation`] when the build failed without a hash
/// mismatch, such as an evaluation error or a failed download, and
/// [`EvalError::Failed`] when Nix printed no error at all.
pub fn read_output(command: &str, output: &Output) -> Result<HashOutcome, EvalError> {
  if output.success {
    return Ok(HashOutcome::Matched);
  }
  if let Some(outcome) = parse_mismatch(&output.stderr) {
    return Ok(outcome);
  }
  Err(eval::failed(command, output))
}

/// Finds a hash mismatch in the standard error of a build, in records or
/// text.
#[must_use]
pub fn parse_mismatch(stderr: &str) -> Option<HashOutcome> {
  // Records hold the message as a JSON string, with escaped newlines;
  // decoding them first makes both forms the same text.
  let text = stderr
    .lines()
    .map(|line| {
      record(line)
        .and_then(|record| {
          record
            .get("raw_msg")
            .or_else(|| record.get("msg"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        })
        .unwrap_or_else(|| line.to_owned())
    })
    .collect::<Vec<_>>()
    .join("\n");
  let text = strip_ansi(&text);
  let start = text.rfind("hash mismatch")?;
  let tail = &text[start..];
  let after = |label: &str| {
    let at = tail.find(label)?;
    let word = tail[at + label.len()..].split_whitespace().next()?;
    let word = word.trim_end_matches([',', '.']);
    parse_sri(word).map(|hash| hash.to_sri())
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

  #[test]
  fn reads_both_layouts() {
    let text = format!(
      r"error: hash mismatch in fixed-output derivation '/nix/store/x.drv':
  specified: {ZERO_SRI}
     got:    {EMPTY_SRI}
"
    );
    let expected = Some(HashOutcome::Mismatch {
      got:       EMPTY_SRI.to_owned(),
      specified: Some(ZERO_SRI.to_owned()),
    });
    assert_eq!(parse_mismatch(&text), expected);
    // iets folds the message into one line.
    let folded = format!(
      "status 5: hash mismatch in fixed-output derivation '/nix/store/x.drv': specified: \
       {ZERO_SRI}, got: {EMPTY_SRI}"
    );
    assert_eq!(parse_mismatch(&folded), expected);
    // Internal JSON records (CppNix & Lix with ANSI escapes and extra lines).
    let raw_msg = format!(
      "hash mismatch in fixed-output derivation '/nix/store/x.drv':
  likely URL: file:///x
  specified: \u{1b}[35;1m{ZERO_SRI}\u{1b}[0m
  got: \u{1b}[35;1m{EMPTY_SRI}\u{1b}[0m"
    );
    let record = format!(
      "@nix {}\n",
      serde_json::json!({
        "action": "msg",
        "level": 0,
        "raw_msg": raw_msg,
      })
    );
    assert_eq!(parse_mismatch(&record), expected);
    assert_eq!(parse_mismatch("hash mismatch: got: nonsense"), None);
    assert_eq!(parse_mismatch("error: something else"), None);
  }
}
