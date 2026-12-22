//! Module imports recorded by `evalModules`.

use std::{
  collections::BTreeSet,
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use super::{ModuleGraphQuery, Script};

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
  /// Returns whether `paths` has `file`, or the directory holding `file` when
  /// it is a `default.nix`.
  ///
  /// `imports = [ ./dir ]` is recorded as `dir`, not `dir/default.nix`.
  #[must_use]
  fn contains(paths: &BTreeSet<PathBuf>, file: &Path) -> bool {
    paths.contains(file)
      || (file.file_name() == Some("default.nix".as_ref())
        && file
          .parent()
          .is_some_and(|directory| paths.contains(directory)))
  }

  /// Returns whether `file` itself is one of the modules.
  #[must_use]
  pub fn has_file(&self, file: &Path) -> bool {
    matches!(self, Self::Available { files, .. } if Self::contains(files, file))
  }

  /// Returns whether a module written inside `file` is one of the modules.
  #[must_use]
  pub fn has_inline(&self, file: &Path) -> bool {
    matches!(self, Self::Available { anonymous, .. } if Self::contains(anonymous, file))
  }
}

impl Script for ModuleGraphQuery {
  const SOURCE: &'static str = GRAPH_NIX;
}

#[cfg(test)]
mod tests {
  use super::*;

  fn graph(files: &[&str], anonymous: &[&str]) -> ModuleGraph {
    let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect();
    ModuleGraph::Available {
      files:     paths(files),
      anonymous: paths(anonymous),
    }
  }

  #[test]
  fn imported_files_are_members() {
    let graph = graph(&["/module/file.nix"], &[]);
    assert!(graph.has_file(Path::new("/module/file.nix")));
    assert!(!graph.has_file(Path::new("/module/other.nix")));
  }

  #[test]
  fn imported_directories_are_members_by_their_default_file() {
    // `imports = [ ./dir ]` is recorded as `dir`, but the editor opens
    // `dir/default.nix`.
    let graph = graph(&["/module/dir"], &[]);
    assert!(graph.has_file(Path::new("/module/dir/default.nix")));
    assert!(!graph.has_file(Path::new("/module/dir/other.nix")));
    assert!(!graph.has_file(Path::new("/module/dir.nix")));
    assert!(!graph.has_file(Path::new("/module/other/default.nix")));
  }

  #[test]
  fn anonymous_directories_match_inline_modules() {
    let graph = graph(&[], &["/module/dir"]);
    assert!(graph.has_inline(Path::new("/module/dir/default.nix")));
    assert!(!graph.has_file(Path::new("/module/dir/default.nix")));
  }

  #[test]
  fn imported_directories_differ_from_anonymous_locations() {
    let graph = graph(&["/module/dir"], &["/module/dir/default.nix"]);
    assert!(graph.has_file(Path::new("/module/dir/default.nix")));
    assert!(graph.has_inline(Path::new("/module/dir/default.nix")));
  }
}
