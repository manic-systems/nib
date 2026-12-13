use std::{io, path::PathBuf, time::Duration};

use crate::EvalFailure;

/// Failure to prepare, run or decode a Nix query.
#[derive(Debug, flub::Error)]
pub enum EvalError {
  /// Evaluation is turned off, so an explicit request cannot run either.
  #[error("evaluation is disabled by `[eval] enable = false`")]
  Disabled,
  /// The configured binary could not be resolved to an executable.
  #[error("`{binary}` not found")]
  NotFound {
    /// The binary as configured.
    binary: String,
  },
  /// The process could not be started or waited for.
  #[error("running {program}")]
  Spawn {
    program: PathBuf,
    #[source]
    cause:   io::Error,
  },
  /// The process ran past the time limit and was killed.
  #[error("`{command}` timed out after {limit:?}")]
  Timeout { command: String, limit: Duration },
  #[error("`{command}` failed ({status}): {stderr}")]
  Failed {
    command: String,
    status:  String,
    /// Error summary from standard error.
    stderr:  String,
  },
  /// Cancellation requested before or during execution.
  #[error("`{command}` cancelled")]
  Cancelled { command: String },
  /// Nix reported an evaluation error.
  #[error("{0}")]
  Evaluation(EvalFailure),
  /// The output could not be understood.
  #[error("unexpected output from `{command}`")]
  Output {
    command: String,
    #[source]
    cause:   serde_json::Error,
  },
  /// `--version` printed nothing usable.
  #[error("`{command}` printed no version")]
  NoVersion { command: String },
  /// A flake lock could not be read, or has no such input.
  #[error("{path}: {message}")]
  Lock { path: PathBuf, message: String },
  /// The backend cannot invoke the required classic command.
  #[error("no `nix-instantiate` next to {binary}")]
  NoInstantiate { binary: PathBuf },
}
