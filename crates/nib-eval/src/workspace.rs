//! Evaluation against a live flake or a plain directory.
//!
//! Calling `flake.nix` in place keeps source positions in the editor's files
//! and exposes untracked files. Evaluation is impure. Locked inputs are
//! located without fetching and missing trees fail only when forced.

use std::{
  collections::BTreeMap,
  path::{Path, PathBuf},
};

use nib_analysis::config::EvalSection;
use serde_json::{Map, Value, json};

use crate::{
  Context,
  eval::json_literal,
  inputs::{Location, LookupEntry, flake, within},
};

/// nib's `call-flake.nix`.
pub const FLAKE_NIX: &str = include_str!("nix/flake.nix");

/// A workspace ready to be evaluated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
  pub root:       PathBuf,
  /// How evaluation sees it.
  pub kind:       WorkspaceKind,
  /// What every evaluation in it reads besides its expression.
  pub context:    Context,
  /// Hash of the lock file for flakes, or the ordered lookup path otherwise.
  pub inputs_key: String,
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
  /// Prepares `root` with the same input snapshot used by analysis.
  /// Plain directories use `lookup_path` instead.
  #[must_use]
  pub fn open(
    root: &Path,
    section: &EvalSection,
    lookup_path: &[LookupEntry],
    flake: Option<&flake::Snapshot>,
  ) -> Self {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut context = Context {
      dir:                    Some(root.clone()),
      lookup_path:            Vec::new(),
      import_from_derivation: section.import_from_derivation,
    };
    if let Some(flake) = flake {
      let expression = flake_expression(&root, flake);
      let inputs_key = format!("flake {:016x}", flake.key);
      return Self {
        root,
        kind: WorkspaceKind::Flake(expression),
        context,
        inputs_key,
      };
    }
    context.lookup_path = lookup_path.to_vec();
    let inputs_key = lookup_path
      .iter()
      .map(|entry| format!("{}={}", entry.prefix, entry.path.display()))
      .collect::<Vec<_>>()
      .join(":");
    Self {
      root,
      kind: WorkspaceKind::Plain,
      context,
      inputs_key: format!("plain {inputs_key}"),
    }
  }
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
    "(({FLAKE_NIX}) {{ lock = {}; sources = {}; }})",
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
