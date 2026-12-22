//! Module imports recorded by `evalModules`.

use std::{
  collections::BTreeSet,
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{ModuleGraphQuery, Script, decode};
use crate::EvalError;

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
      Self::contains(paths, file)
        || canonical
          .as_ref()
          .is_some_and(|path| Self::contains(paths, path))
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

impl Script for ModuleGraphQuery {
  const SOURCE: &'static str = GRAPH_NIX;

  fn decode(&self, value: Value) -> Result<ModuleGraph, EvalError> {
    decode(value)
  }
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
    assert_eq!(graph.membership(Path::new("/module/file.nix")), Some(true));
    assert_eq!(
      graph.membership(Path::new("/module/other.nix")),
      Some(false)
    );
  }

  #[test]
  fn imported_directories_are_members_by_their_default_file() {
    // `imports = [ ./dir ]` is recorded as `dir`, but the editor opens
    // `dir/default.nix`.
    let graph = graph(&["/module/dir"], &[]);
    assert_eq!(
      graph.membership(Path::new("/module/dir/default.nix")),
      Some(true)
    );
    assert_eq!(
      graph.membership(Path::new("/module/dir/other.nix")),
      Some(false)
    );
    assert_eq!(graph.membership(Path::new("/module/dir.nix")), Some(false));
    assert_eq!(
      graph.membership(Path::new("/module/other/default.nix")),
      Some(false)
    );
  }

  #[test]
  fn anonymous_directories_stay_undecided() {
    let graph = graph(&[], &["/module/dir"]);
    assert_eq!(graph.membership(Path::new("/module/dir/default.nix")), None);
  }

  #[test]
  fn imported_directories_win_over_anonymous_locations() {
    let graph = graph(&["/module/dir"], &["/module/dir/default.nix"]);
    assert_eq!(
      graph.membership(Path::new("/module/dir/default.nix")),
      Some(true)
    );
  }
}
