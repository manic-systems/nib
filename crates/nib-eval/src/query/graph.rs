//! Module imports recorded by `evalModules`.

use std::{collections::BTreeSet, path::PathBuf};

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
    files: BTreeSet<PathBuf>,
  },
  /// The configuration does not record it.
  Unavailable,
}

impl ModuleGraph {
  /// Whether the graph contains an enabled module at `file`.
  ///
  /// Returns `false` when the graph is unavailable.
  #[must_use]
  pub fn contains(&self, file: &std::path::Path) -> bool {
    match self {
      Self::Available { files } => files.contains(file),
      Self::Unavailable => false,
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
