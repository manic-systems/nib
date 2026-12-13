//! Offline source locations from `flake.lock`.
//!
//! Relative path inputs resolve inside their parent tree. Other locked
//! trees use the store path derived from `narHash`. In either case, `dir`
//! selects a subdirectory.

use std::{
  collections::{BTreeMap, VecDeque},
  fs,
  path::Path,
};

use nib_analysis::flake::lock::{self, LockFile};
use serde_json::Value;

use super::{InputSource, Location, Planned, Read, Reason, hashed};
use crate::key::fnv1a;

/// The files of a flake that decide its inputs.
pub const FILES: &[&str] = &["flake.lock", "flake.nix"];

/// One read of a flake's lock, shared by discovery and evaluation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Snapshot {
  /// Fingerprint of the lock contents, including malformed locks.
  pub key:              u64,
  pub(crate) lock:      Option<LockFile>,
  pub(crate) locations: BTreeMap<String, Location>,
}

/// Returns a discovery plan if `flake.lock` exists and an evaluation
/// snapshot if `flake.nix` exists. An unreadable or invalid lock adds
/// a warning and leaves only the local tree.
#[must_use]
pub fn read(
  root: &Path,
  store_dir: &str,
  warnings: &mut Vec<String>,
) -> (Option<Read>, Option<Snapshot>) {
  let path = root.join("flake.lock");
  let locked = path.is_file();
  let flake = root.join("flake.nix").is_file();
  if !locked && !flake {
    return (None, None);
  }
  let text = locked.then(|| fs::read_to_string(&path));
  let key = fnv1a(
    text
      .as_ref()
      .and_then(|t| t.as_deref().ok())
      .unwrap_or_default()
      .as_bytes(),
  );
  let lock = text.and_then(|text| {
    text
      .map_err(|e| e.to_string())
      .and_then(|t| lock::parse(&t))
      .map_err(|e| warnings.push(format!("could not read {}: {e}", path.display())))
      .ok()
  });
  let mut locations = BTreeMap::new();
  let read = locked.then(|| {
    Read {
      source:  InputSource::Flake,
      dir:     root.to_owned(),
      planned: lock.as_ref().map_or_else(
        || {
          vec![Planned {
            path:     Vec::new(),
            location: Location::Local(root.to_owned()),
            flake:    true,
            inputs:   BTreeMap::new(),
          }]
        },
        |lock| plan(lock, root, store_dir, &mut locations),
      ),
      fixed:   Vec::new(),
      content: format!("flake {key:016x}"),
    }
  });
  if let Some(lock) = &lock
    && flake
  {
    for node in lock.nodes.keys() {
      locate(lock, node, root, store_dir, &mut locations, 0);
    }
  }
  (
    read,
    flake.then_some(Snapshot {
      key,
      lock,
      locations,
    }),
  )
}

/// Lists reachable inputs by shortest input path, including `self` at
/// `flake_dir`.
#[must_use]
fn plan(
  lock: &LockFile,
  flake_dir: &Path,
  store_dir: &str,
  locations: &mut BTreeMap<String, Location>,
) -> Vec<Planned> {
  let mut paths = BTreeMap::<&str, Vec<String>>::new();
  paths.insert(lock.root.as_str(), Vec::new());
  let mut order = vec![lock.root.as_str()];
  let mut queue = VecDeque::from([lock.root.as_str()]);
  while let Some(node) = queue.pop_front() {
    let Some(entry) = lock.nodes.get(node) else {
      continue;
    };
    for (name, input) in &entry.inputs {
      let Some(target) = lock.target(input) else {
        continue;
      };
      if !paths.contains_key(target) {
        let mut path = paths.get(node).cloned().unwrap_or_default();
        path.push(name.clone());
        paths.insert(target, path);
        order.push(target);
        queue.push_back(target);
      }
    }
  }
  order
    .iter()
    .map(|node| {
      let path = paths.get(node).cloned().unwrap_or_default();
      let entry = lock.nodes.get(*node);
      let inputs = entry.map_or_else(BTreeMap::new, |entry| {
        entry
          .inputs
          .iter()
          .map(|(name, input)| {
            let target = lock
              .target(input)
              .and_then(|target| paths.get(target).cloned());
            (name.clone(), target)
          })
          .collect()
      });
      Planned {
        path,
        location: locate(lock, node, flake_dir, store_dir, locations, 0),
        flake: entry.is_none_or(|entry| entry.flake),
        inputs,
      }
    })
    .collect()
}

// A parent chain longer than the node count must contain a cycle.
fn locate(
  lock: &LockFile,
  node: &str,
  flake_dir: &Path,
  store_dir: &str,
  memo: &mut BTreeMap<String, Location>,
  depth: usize,
) -> Location {
  if let Some(location) = memo.get(node) {
    return location.clone();
  }
  let location = if node == lock.root {
    Location::Local(flake_dir.to_owned())
  } else if depth > lock.nodes.len() {
    Location::Unavailable(Reason::Invalid {
      message: "relative path inputs form a cycle".to_owned(),
    })
  } else {
    locate_locked(lock, node, flake_dir, store_dir, memo, depth)
  };
  memo.insert(node.to_owned(), location.clone());
  location
}

fn locate_locked(
  lock: &LockFile,
  node: &str,
  flake_dir: &Path,
  store_dir: &str,
  memo: &mut BTreeMap<String, Location>,
  depth: usize,
) -> Location {
  let Some(locked) = lock.nodes.get(node).and_then(|entry| entry.locked.as_ref()) else {
    return Location::Unavailable(Reason::Unlocked);
  };
  let text = |key: &str| locked.get(key).and_then(Value::as_str);
  if text("type") == Some("path")
    && let Some(path) = text("path")
    && !path.starts_with('/')
  {
    let parent = lock
      .nodes
      .get(node)
      .and_then(|entry| entry.parent.as_deref())
      .map_or(Some(lock.root.as_str()), |parent| lock.find(parent));
    let Some(parent) = parent else {
      return Location::Unavailable(Reason::Invalid {
        message: "the parent of a relative path input is missing".to_owned(),
      });
    };
    let parent = parent.to_owned();
    return locate(lock, &parent, flake_dir, store_dir, memo, depth + 1)
      .join(path)
      .join(text("dir").unwrap_or_default());
  }
  fetched(locked, store_dir)
}

/// Locates a tree from its path or NAR hash, applying any `dir` suffix.
///
/// Use [`read`] to resolve relative paths against their parent nodes.
#[must_use]
pub fn fetched(locked: &BTreeMap<String, Value>, store_dir: &str) -> Location {
  let text = |key: &str| locked.get(key).and_then(Value::as_str);
  let subdir = text("dir").unwrap_or_default();
  match (text("type"), text("path")) {
    (Some("file"), _) => return Location::Unavailable(Reason::File),
    // A local tree is used live, as tack does, rather than the store copy
    // of it Nix evaluates, which is stale once the tree is edited.
    (Some("path"), Some(path)) => {
      return Location::Local(Path::new(path).join(subdir));
    },
    _ => {},
  }
  let Some(nar_hash) = text("narHash") else {
    return Location::Unavailable(Reason::Unlocked);
  };
  hashed(store_dir, nar_hash, text("name").unwrap_or("source")).join(subdir)
}
