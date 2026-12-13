//! Errors that end a command with exit code 2.

use std::io;

use nib_analysis::config::ConfigError;
use nib_lint::LintConfigError;

#[derive(Debug, flub::Error)]
pub(crate) enum CliError {
  #[error("cannot determine working directory")]
  CurrentDir(#[source] io::Error),
  #[error("cannot read stdin")]
  Stdin(#[source] io::Error),
  #[error("cannot write output")]
  Output(#[source] io::Error),
  #[error("cannot encode output")]
  Json(#[from] serde_json::Error),
  #[error(transparent)]
  Config(#[from] ConfigError),
  #[error(transparent)]
  Lint(#[from] LintConfigError),
  #[error("unknown rule `{name}`{hint}")]
  UnknownRule {
    name: String,
    // The hint supplies its own leading punctuation.
    hint: String,
  },
  #[error(transparent)]
  Lsp(#[from] nib_lsp::ServerError),
}
