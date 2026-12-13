//! Offline resolution of bare flake IDs in user and system registries.
//!
//! The first matching entry wins at each step, up to 100 lookups.
//! Only local paths and locked trees already on disk resolve. The global
//! registry is never downloaded.

use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
};

use serde_json::Value;

use super::{Location, check, flake, text};
use crate::key::{Environment, conf_dir, non_empty, xdg_dir};

const MAX_LOOKUPS: usize = 100;

/// The user and system registries, read for resolving ids.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Registries {
  // CppNix can override the XDG user registry. Require both answers to agree.
  candidates: Vec<Vec<Entry>>,
}

// Bare IDs cannot match entries qualified by ref or revision.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Entry {
  id: String,
  to: Target,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Target {
  Indirect(String),
  Tree(Location),
  Other,
}

impl Registries {
  /// Reads user registries before the system registry, ignoring broken files.
  ///
  /// Checks both the XDG location and the CppNix override in `NIX_CONFIG_HOME`.
  #[must_use]
  pub fn read(env: Environment<'_>, store_dir: &str) -> Self {
    let system = conf_dir(env).join("registry.json");
    let xdg = xdg_dir(env, "XDG_CONFIG_HOME", ".config", non_empty)
      .map(|home| home.join("nix/registry.json"));
    let cppnix = env("NIX_CONFIG_HOME")
      .filter(|value| !value.is_empty())
      .map(|home| Path::new(&home).join("registry.json"));
    let mut users = vec![cppnix.clone().or_else(|| xdg.clone())];
    if cppnix.is_some() && cppnix != xdg {
      users.push(xdg);
    }
    let system = read_file(&system, store_dir);
    let candidates = users
      .into_iter()
      .map(|user| {
        let mut entries = user.map_or_else(Vec::new, |user| read_file(&user, store_dir));
        entries.extend(system.iter().cloned());
        entries
      })
      .collect();
    Self { candidates }
  }

  /// Returns the local directory for `id` if all candidate registries agree.
  #[must_use]
  pub fn resolve(&self, id: &str) -> Option<PathBuf> {
    let mut answers = self
      .candidates
      .iter()
      .map(|entries| resolve_in(entries, id));
    let first = answers.next()??;
    answers
      .all(|answer| answer.as_ref() == Some(&first))
      .then_some(first)
  }
}

fn resolve_in(entries: &[Entry], id: &str) -> Option<PathBuf> {
  let mut id = id.to_owned();
  for _ in 0..MAX_LOOKUPS {
    match &entries.iter().find(|entry| entry.id == id)?.to {
      Target::Indirect(next) => next.clone_into(&mut id),
      Target::Tree(Location::Local(path)) if path.is_relative() => return None,
      Target::Tree(location) => return check(location, None).ok(),
      Target::Other => return None,
    }
  }
  None
}

/// Returns `reference` when it is a flake id as Nix's `flakeIdRegex`
/// (`[a-zA-Z][a-zA-Z0-9_-]*`) accepts it.
#[must_use]
pub fn indirect_id(reference: &str) -> Option<&str> {
  let mut characters = reference.chars();
  let valid = characters
    .next()
    .is_some_and(|first| first.is_ascii_alphabetic())
    && characters
      .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'));
  valid.then_some(reference)
}

fn read_file(path: &Path, store_dir: &str) -> Vec<Entry> {
  let Ok(contents) = fs::read_to_string(path) else {
    return Vec::new();
  };
  let Ok(json) = serde_json::from_str::<Value>(&contents) else {
    return Vec::new();
  };
  if json.get("version").and_then(Value::as_u64) != Some(2) {
    return Vec::new();
  }
  json
    .get("flakes")
    .and_then(Value::as_array)
    .into_iter()
    .flatten()
    .filter_map(|flake| {
      let from = flake.get("from")?;
      let bare = text(from, "type").as_deref() == Some("indirect")
        && from.get("ref").is_none()
        && from.get("rev").is_none();
      if !bare {
        return None;
      }
      Some(Entry {
        id: text(from, "id")?,
        to: target(flake.get("to")?, store_dir),
      })
    })
    .collect()
}

fn target(to: &Value, store_dir: &str) -> Target {
  let Ok(attributes) = serde_json::from_value::<BTreeMap<String, Value>>(to.clone()) else {
    return Target::Other;
  };
  let text = |key: &str| attributes.get(key).and_then(Value::as_str);
  if text("type") == Some("indirect") {
    let bare = !attributes.contains_key("ref")
      && !attributes.contains_key("rev")
      && !attributes.contains_key("dir");
    return match text("id") {
      Some(id) if bare => Target::Indirect(id.to_owned()),
      _ => Target::Other,
    };
  }
  match flake::fetched(&attributes, store_dir) {
    Location::Unavailable(_) => Target::Other,
    location => Target::Tree(location),
  }
}

#[cfg(test)]
mod tests {
  use std::ffi::OsString;

  use super::*;
  use crate::store;

  fn write(path: &Path, flakes: &str) {
    let _ = fs::create_dir_all(path.parent().unwrap_or(path));
    assert!(fs::write(path, format!("{{\"flakes\": {flakes}, \"version\": 2}}")).is_ok());
  }

  fn read(pairs: &[(&str, &Path)], store_dir: &Path) -> Registries {
    let env = |name: &str| {
      pairs
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| OsString::from(value))
    };
    Registries::read(&env, &store_dir.display().to_string())
  }

  #[test]
  fn resolves_paths_in_order() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let (system, user) = (dir.join("etc"), dir.join("config"));
    for tree in ["system/sub", "user"] {
      assert!(fs::create_dir_all(dir.join(tree)).is_ok());
    }
    let path = |tree: &str| dir.join(tree).display().to_string();
    write(
      &system.join("registry.json"),
      &format!(
        r#"[
          {{"from": {{"type": "indirect", "id": "nixpkgs"}}, "to": {{"type": "path", "path": "{system}"}}}},
          {{"from": {{"type": "indirect", "id": "sub"}}, "to": {{"type": "path", "path": "{system}", "dir": "sub"}}, "exact": true}},
          {{"from": {{"type": "indirect", "id": "alias"}}, "to": {{"type": "indirect", "id": "nixpkgs"}}}},
          {{"from": {{"type": "indirect", "id": "loop"}}, "to": {{"type": "indirect", "id": "loop"}}}},
          {{"from": {{"type": "indirect", "id": "branch"}}, "to": {{"type": "indirect", "id": "nixpkgs", "ref": "b"}}}},
          {{"from": {{"type": "indirect", "id": "github"}}, "to": {{"type": "github", "owner": "o", "repo": "r"}}}},
          {{"from": {{"type": "indirect", "id": "missing"}}, "to": {{"type": "path", "path": "/nonexistent/nib"}}}},
          {{"from": {{"type": "indirect", "id": "relative"}}, "to": {{"type": "path", "path": "user"}}}},
          {{"from": {{"type": "indirect", "id": "user", "ref": "x"}}, "to": {{"type": "path", "path": "{system}"}}}}
        ]"#,
        system = path("system")
      ),
    );
    let store_dir = dir.join("store");
    let only_system = read(&[("NIX_CONF_DIR", &system)], &store_dir);
    assert_eq!(only_system.resolve("nixpkgs"), Some(dir.join("system")));
    assert_eq!(only_system.resolve("sub"), Some(dir.join("system/sub")));
    assert_eq!(only_system.resolve("alias"), Some(dir.join("system")));
    for id in [
      "loop", "branch", "github", "missing", "relative", "user", "absent",
    ] {
      assert_eq!(only_system.resolve(id), None, "{id}");
    }
    write(
      &user.join("nix/registry.json"),
      &format!(
        r#"[{{"from": {{"type": "indirect", "id": "nixpkgs"}}, "to": {{"type": "path", "path": "{}"}}}}]"#,
        path("user")
      ),
    );
    let both = read(
      &[("NIX_CONF_DIR", &system), ("XDG_CONFIG_HOME", &user)],
      &store_dir,
    );
    assert_eq!(both.resolve("nixpkgs"), Some(dir.join("user")));
    assert_eq!(both.resolve("alias"), Some(dir.join("user")));
    // CppNix would read `$NIX_CONFIG_HOME/registry.json` and Lix the XDG
    // one; they disagree on `nixpkgs` but not on `sub`.
    let ambiguous = read(
      &[
        ("NIX_CONF_DIR", &system),
        ("XDG_CONFIG_HOME", &user),
        ("NIX_CONFIG_HOME", &dir.join("cppnix")),
      ],
      &store_dir,
    );
    assert_eq!(ambiguous.resolve("nixpkgs"), None);
    assert_eq!(ambiguous.resolve("sub"), Some(dir.join("system/sub")));
  }

  #[test]
  fn resolves_locked_trees_in_the_store() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let store_dir = dir.join("store");
    let hash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
    let digest = store::parse_sha256(hash).unwrap_or_default();
    let tree = store::source_path(&store_dir.display().to_string(), &digest, "source")
      .unwrap_or_else(|| unreachable!());
    write(
      &dir.join("registry.json"),
      &format!(
        r#"[{{"from": {{"type": "indirect", "id": "nixpkgs"}}, "to": {{"type": "github", "owner": "NixOS", "repo": "nixpkgs", "rev": "0123456789abcdef0123456789abcdef01234567", "narHash": "{hash}"}}}}]"#
      ),
    );
    let registries = read(&[("NIX_CONF_DIR", dir)], &store_dir);
    assert_eq!(registries.resolve("nixpkgs"), None);
    assert!(fs::create_dir_all(&tree).is_ok());
    assert_eq!(registries.resolve("nixpkgs"), Some(tree));
  }

  #[test]
  fn recognises_ids() {
    assert_eq!(indirect_id("nixpkgs"), Some("nixpkgs"));
    assert_eq!(indirect_id("home-manager_2"), Some("home-manager_2"));
    for reference in ["", "2nix", "nixpkgs/nixos-unstable", "github:o/r"] {
      assert_eq!(indirect_id(reference), None, "{reference}");
    }
  }
}
