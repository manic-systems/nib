//! Evaluation against a live flake or a plain directory.
//!
//! Calling `flake.nix` in place keeps source positions in the editor's files
//! and exposes untracked files. Evaluation is impure. Locked inputs are
//! located without fetching and missing trees fail only when forced.

use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};

use nib_config::{Contexts, EvalSection};
use serde_json::{Map, Value, json};

use crate::{
  Context,
  eval::json_literal,
  inputs::{Location, LookupEntry, flake, within},
  target::TARGET_NIX,
};

/// nib's `call-flake.nix`.
pub const FLAKE_NIX: &str = include_str!("nix/flake.nix");

/// A workspace ready to be evaluated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
  /// The canonical root, or `None` when no directory is open.
  pub root:       Option<PathBuf>,
  /// How evaluation sees it.
  pub kind:       WorkspaceKind,
  /// What every evaluation in it reads besides its expression.
  pub context:    Context,
  /// Hash of the lock file for flakes, or the ordered lookup path otherwise.
  pub inputs_key: String,
  /// Context files applying to this workspace.
  pub contexts:   Contexts,
}

/// How a workspace is evaluated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceKind {
  /// Expression that evaluates to the flake outputs.
  Flake(String),
  /// A directory without `flake.nix`.
  Plain,
}

impl Workspace {
  /// Prepares the root of `contexts` with the same input snapshot used by
  /// analysis. Plain directories use `lookup_path` instead of `flake`.
  #[must_use]
  pub fn open(
    contexts: Contexts,
    section: &EvalSection,
    lookup_path: &[LookupEntry],
    flake: Option<&flake::Snapshot>,
  ) -> Self {
    let root = contexts
      .root
      .as_ref()
      .map(|root| root.canonicalize().unwrap_or_else(|_| root.clone()));
    let flake = root.as_deref().zip(flake);
    let (kind, inputs_key) = flake.map_or_else(
      || {
        let entries = lookup_path
          .iter()
          .map(|entry| format!("{}={}", entry.prefix, entry.path.display()))
          .collect::<Vec<_>>();
        (WorkspaceKind::Plain, format!("plain {}", entries.join(":")))
      },
      |(root, flake)| {
        (
          WorkspaceKind::Flake(flake_expression(root, flake)),
          format!("flake {:016x}", flake.key),
        )
      },
    );
    let context = Context {
      dir:                    root.clone(),
      lookup_path:            if flake.is_some() {
        Vec::new()
      } else {
        lookup_path.to_vec()
      },
      import_from_derivation: section.import_from_derivation,
    };
    Self {
      root,
      kind,
      context,
      inputs_key,
      contexts,
    }
  }

  /// Returns the Nix expression for the flake's outputs, if this workspace is a
  /// flake.
  #[must_use]
  pub const fn flake(&self) -> Option<&str> {
    match &self.kind {
      WorkspaceKind::Flake(expression) => Some(expression.as_str()),
      WorkspaceKind::Plain => None,
    }
  }

  /// Whether a context entry for `path` can apply to a file in this workspace.
  /// Without a root, any file can be opened.
  #[must_use]
  pub fn meets(&self, path: &Path) -> bool {
    self
      .root
      .as_deref()
      .is_none_or(|root| path.starts_with(root) || root.starts_with(path))
  }
}

/// Whether `file` lies under `root`, or `true` when `root` is `None`.
pub(crate) fn holds(root: Option<&Path>, file: &Path) -> bool {
  root.is_none_or(|root| file.starts_with(root))
}

/// Calls the flake with no external inputs if the lock is missing or invalid.
#[must_use]
fn flake_expression(root: &Path, flake: &flake::Snapshot) -> String {
  let (lock_json, sources) = flake.lock.as_ref().map_or_else(
    || {
      let mut sources = Map::new();
      sources.insert("root".to_owned(), local_source(root));
      (json!({ "root": "root", "nodes": { "root": {} } }), sources)
    },
    |lock| {
      let sources = flake
        .locations
        .iter()
        .map(|(node, location)| {
          let locked = lock.nodes.get(node).and_then(|node| node.locked.as_ref());
          (node.clone(), source(node, location.clone(), locked))
        })
        .collect::<Map<_, _>>();
      (json!(lock), sources)
    },
  );
  format!(
    "(({FLAKE_NIX}) {{ lock = {}; sources = {}; unchecked = ({TARGET_NIX}).unchecked; }})",
    json_literal(&lock_json),
    json_literal(&Value::Object(sources))
  )
}

fn local_source(path: &Path) -> Value {
  let path = path.display().to_string();
  json!({ "outPath": path, "sourceInfo": { "outPath": path } })
}

// Keep locked metadata even for unavailable trees. Tack recognises a
// placeholder by its narHash without reading outPath.
fn source(node: &str, location: Location, locked: Option<&BTreeMap<String, Value>>) -> Value {
  let mut info = locked.map_or_default(source_info);
  let (out_path, tree) = match location {
    Location::Local(path) => (path.clone(), path),
    Location::Store { root, subdir } => {
      if !root.exists() {
        return json!({
          "sourceInfo": info,
          "error": format!(
            "the flake input `{node}` is not fetched ({} is missing); run \
             `nix flake archive` to fetch it",
            root.display()
          )
        });
      }
      (within(&root, &subdir), root)
    },
    Location::Derived { .. } | Location::Unavailable(_) => {
      return json!({
        "sourceInfo": info,
        "error": format!("the flake input `{node}` has no usable source")
      });
    },
  };
  info.insert("outPath".to_owned(), json!(tree.display().to_string()));
  json!({ "outPath": out_path.display().to_string(), "sourceInfo": info })
}

fn source_info(locked: &BTreeMap<String, Value>) -> Map<String, Value> {
  let mut info = Map::new();
  for key in ["narHash", "rev", "revCount", "lastModified"] {
    if let Some(value) = locked.get(key) {
      info.insert(key.to_owned(), value.clone());
    }
  }
  if let Some(rev) = locked.get("rev").and_then(Value::as_str) {
    info.insert(
      "shortRev".to_owned(),
      json!(rev.chars().take(7).collect::<String>()),
    );
  }
  if let Some(seconds) = locked.get("lastModified").and_then(Value::as_i64)
    && let Some(date) = timestamp(seconds)
  {
    info.insert("lastModifiedDate".to_owned(), json!(date));
  }
  info
}

/// Formats Unix time `seconds` as `YYYYMMDDHHMMSS` in UTC, as Nix's
/// `lastModifiedDate`.
#[must_use]
fn timestamp(seconds: i64) -> Option<String> {
  let timestamp = jiff::Timestamp::from_second(seconds).ok()?;
  Some(timestamp.strftime("%Y%m%d%H%M%S").to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn formats_dates() {
    assert_eq!(timestamp(0).as_deref(), Some("19700101000000"));
    // `date -u -d @1763290000 +%Y%m%d%H%M%S`
    assert_eq!(timestamp(1_763_290_000).as_deref(), Some("20251116104640"));
    assert_eq!(timestamp(951_782_400).as_deref(), Some("20000229000000"));
  }
}
