//! Module imports recorded by `evalModules`.

use std::{
  collections::BTreeSet,
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::run;
use crate::{EvalError, NixCli, Run, target::Target, workspace::Workspace};

/// The module graph query.
pub const GRAPH_NIX: &str = include_str!("../nix/graph.nix");

/// Enabled files of a configuration, or an unavailable graph.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "graph")]
pub enum ModuleGraph {
  Available {
    /// A file may provide several modules.
    files:     BTreeSet<PathBuf>,
    /// Locations reported by anonymous modules, possibly their callers.
    anonymous: BTreeSet<PathBuf>,
  },
  /// The configuration does not record it.
  Unavailable,
}

impl ModuleGraph {
  /// Returns `None` when only the file's syntax can establish membership.
  #[must_use]
  pub fn membership(&self, file: &Path) -> Option<bool> {
    let Self::Available { files, anonymous } = self else {
      return None;
    };
    // A direct import takes precedence over an anonymous location, even
    // when the editor opened the file through a symlink.
    let canonical = std::cell::LazyCell::new(|| file.canonicalize().ok());
    let matches = |paths: &BTreeSet<PathBuf>| {
      paths.contains(file) || canonical.as_ref().is_some_and(|path| paths.contains(path))
    };
    if matches(files) {
      Some(true)
    } else if matches(anonymous) {
      None
    } else {
      Some(false)
    }
  }
}

/// Reads the module graph or [`ModuleGraph::Unavailable`] if omitted.
///
/// # Errors
///
/// Fails if the graph query fails or the result cannot be decoded.
pub fn module_graph(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  run_with: &Run,
) -> Result<ModuleGraph, EvalError> {
  run(backend, workspace, target, GRAPH_NIX, &(), run_with)
}
