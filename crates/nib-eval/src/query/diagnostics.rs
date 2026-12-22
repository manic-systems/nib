//! Evaluation errors, failed assertions and warnings before a rebuild.
//!
//! Assertions and warnings lack source positions. Their defining modules
//! and paths named in their messages help the editor place them.

use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
};

use nib_analysis::types::source_hash;
use serde::{Deserialize, Serialize};

use super::run;
use crate::{
  EvalError,
  EvalFailure,
  NixCli,
  Run,
  target::Target,
  workspace::{Workspace, holds},
};

/// The assertions and warnings query.
pub const CHECKS_NIX: &str = include_str!("../nix/checks.nix");

/// The toplevel query.
pub const TOPLEVEL_NIX: &str = include_str!("../nix/toplevel.nix");

/// A failed assertion or a warning.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Check {
  pub message:   String,
  /// The file of the module that defines it.
  pub file:      Option<PathBuf>,
  /// The files under the workspace the message names.
  #[serde(default)]
  pub mentioned: Vec<PathBuf>,
}

/// What evaluating the toplevel showed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "toplevel")]
pub enum Toplevel {
  Evaluated {
    /// Its derivation path.
    drv_path: String,
  },
  Failed {
    failure: EvalFailure,
  },
  /// It was not evaluated because an assertion failed.
  Skipped,
  /// The configuration has none.
  Unavailable,
}

/// Results of checking a configuration and evaluating its toplevel path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Diagnostics {
  pub assertions: Vec<Check>,
  pub warnings:   Vec<Check>,
  /// Evaluation error that prevented listing assertions and warnings.
  pub checks:     Option<EvalFailure>,
  pub toplevel:   Toplevel,
  /// The [`source_hash`] of each workspace file an error points into, read
  /// after evaluating.
  pub sources:    BTreeMap<PathBuf, u64>,
}

impl Diagnostics {
  /// Iterates over errors from the checks and toplevel queries.
  pub fn failures(&self) -> impl Iterator<Item = &EvalFailure> {
    self.checks.iter().chain(match &self.toplevel {
      Toplevel::Failed { failure } => Some(failure),
      _ => None,
    })
  }

  /// Hashes the files under `root` its errors point into, as they are on
  /// disk now ([`Self::sources`]).
  pub fn hash_sources(&mut self, root: Option<&Path>) {
    let sources = self
      .failures()
      .flat_map(|failure| {
        failure.position.iter().chain(
          failure
            .trace
            .iter()
            .filter_map(|frame| frame.position.as_ref()),
        )
      })
      .filter(|position| holds(root, &position.file))
      .filter_map(|position| {
        let hash = source_hash(&fs::read(&position.file).ok()?);
        Some((position.file.clone(), hash))
      })
      .collect();
    self.sources = sources;
  }
}

#[derive(Deserialize)]
struct Checks {
  assertions: Vec<Check>,
  warnings:   Vec<Check>,
}

/// Checks assertions and warnings, then evaluates the toplevel derivation path.
///
/// Skips the toplevel after failed assertions to avoid duplicate errors.
/// Records evaluation failures in the answer and hashes referenced workspace
/// sources so the editor can detect later edits.
///
/// # Errors
///
/// Fails on process errors, timeout, cancellation or malformed output.
pub fn diagnostics(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  run_with: &Run,
) -> Result<Diagnostics, EvalError> {
  let (assertions, warnings, checks) =
    match run::<Checks>(backend, workspace, target, CHECKS_NIX, &(), run_with) {
      Ok(Checks {
        mut assertions,
        mut warnings,
      }) => {
        for check in assertions.iter_mut().chain(&mut warnings) {
          check.mentioned = mentioned(&check.message, workspace.root.as_deref());
        }
        (assertions, warnings, None)
      },
      Err(EvalError::Evaluation(failure)) => (Vec::new(), Vec::new(), Some(failure)),
      Err(error) => return Err(error),
    };
  let toplevel = if assertions.is_empty() {
    match run(backend, workspace, target, TOPLEVEL_NIX, &(), run_with) {
      Ok(toplevel) => toplevel,
      Err(EvalError::Evaluation(failure)) => Toplevel::Failed { failure },
      Err(error) => return Err(error),
    }
  } else {
    Toplevel::Skipped
  };
  let mut diagnostics = Diagnostics {
    assertions,
    warnings,
    checks,
    toplevel,
    sources: BTreeMap::new(),
  };
  diagnostics.hash_sources(workspace.root.as_deref());
  Ok(diagnostics)
}

/// Returns the existing workspace files under `root` that `message` names by
/// absolute path, in order and without repeats.
#[must_use]
pub fn mentioned(message: &str, root: Option<&Path>) -> Vec<PathBuf> {
  let mut files = Vec::new();
  for word in message.split(|c: char| c.is_whitespace() || "`'\",;()[]".contains(c)) {
    let word = word.trim_end_matches(['.', ':']);
    let path = Path::new(word);
    if path.is_absolute()
      && holds(root, path)
      && path.is_file()
      && !files.iter().any(|known: &PathBuf| known == path)
    {
      files.push(path.to_owned());
    }
  }
  files
}
