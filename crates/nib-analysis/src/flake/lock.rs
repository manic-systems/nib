//! `flake.lock` graphs for format versions 5 through 7.
//!
//! Direct edges name a node. A `follows` edge names an input path
//! starting at the root, even when the edge belongs to a nested node.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A parsed `flake.lock`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LockFile {
  #[serde(default)]
  pub version: u32,
  pub root:    String,
  pub nodes:   BTreeMap<String, Node>,
}

/// One node of the lock file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Node {
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  pub inputs: BTreeMap<String, InputRef>,
  /// Absent on the root node.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub locked: Option<BTreeMap<String, Value>>,
  /// Nix omits this field for flake inputs.
  #[serde(default = "yes", skip_serializing_if = "Clone::clone")]
  pub flake:  bool,
  /// Path from the root to the input containing a relative `path` input.
  /// Lix records absolute paths instead.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub parent: Option<Vec<String>>,
}

impl Node {
  /// Returns the locked revision, such as a Git commit, if the source has
  /// one.
  #[must_use]
  pub fn revision(&self) -> Option<&str> {
    self.locked.as_ref()?.get("rev")?.as_str()
  }

  /// Returns when the locked source was last modified, in seconds since
  /// the Unix epoch, as Nix records it.
  #[must_use]
  pub fn last_modified(&self) -> Option<u64> {
    self.locked.as_ref()?.get("lastModified")?.as_u64()
  }

  /// Returns a revision-independent source key, prefixed by input type.
  /// Forge inputs use lowercase host, owner and repository. Git and
  /// Mercurial URLs omit the query. Path inputs retain the path.
  /// Returns `None` for incomplete or unsupported sources.
  #[must_use]
  pub fn source(&self) -> Option<String> {
    let locked = self.locked.as_ref()?;
    let text = |key: &str| locked.get(key).and_then(Value::as_str);
    let kind = text("type")?;
    let identity = match kind {
      "github" | "gitlab" | "sourcehut" => {
        let host = text("host").unwrap_or_default();
        format!("{host}/{}/{}", text("owner")?, text("repo")?).to_lowercase()
      },
      "git" | "hg" => {
        let url = text("url")?;
        url.split_once('?').map_or(url, |(base, _)| base).to_owned()
      },
      "path" => text("path")?.to_owned(),
      _ => return None,
    };
    Some(format!("{kind}:{identity}"))
  }
}

const fn yes() -> bool {
  true
}

/// What an input of a node refers to.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum InputRef {
  /// A node, by name.
  Node(String),
  /// `follows`: an input path walked from the root node.
  Follows(Vec<String>),
}

/// Parses a lock graph and checks that its root exists.
///
/// # Errors
///
/// Returns an error for invalid lock data, versions outside 5 through 7,
/// or a missing root node.
pub fn parse(text: &str) -> Result<LockFile, String> {
  let lock = serde_json::from_str::<LockFile>(text).map_err(|error| error.to_string())?;
  if !(5..=7).contains(&lock.version) {
    return Err(format!("unsupported lock file version {}", lock.version));
  }
  if !lock.nodes.contains_key(&lock.root) {
    return Err(format!("the root node `{}` is missing", lock.root));
  }
  Ok(lock)
}

impl LockFile {
  #[must_use]
  pub fn root_node(&self) -> Option<&Node> {
    self.nodes.get(&self.root)
  }

  /// Resolves an input path to a node name. Missing steps or repeated
  /// `follows` paths yield `None`. The final name may be dangling.
  #[must_use]
  pub fn find(&self, path: &[String]) -> Option<&str> {
    self.find_inner(path, &mut Vec::new())
  }

  fn find_inner<'a>(&'a self, path: &[String], visited: &mut Vec<Vec<String>>) -> Option<&'a str> {
    if visited.iter().any(|seen| seen == path) {
      return None;
    }
    visited.push(path.to_vec());
    let mut node = self.root.as_str();
    for name in path {
      node = match self.nodes.get(node)?.inputs.get(name)? {
        InputRef::Node(target) => target,
        InputRef::Follows(follows) => self.find_inner(follows, visited)?,
      };
    }
    Some(node)
  }

  /// Returns the node an input path written with `/`, such as
  /// `home-manager/nixpkgs`, leads to.
  #[must_use]
  pub fn node_of(&self, input: &str) -> Option<&Node> {
    let path = input.split('/').map(str::to_owned).collect::<Vec<_>>();
    self.nodes.get(self.find(&path)?)
  }

  /// Returns locked attributes for `builtins.fetchTree` if available.
  /// Omits `dir`, which selects a subdirectory after fetching.
  #[must_use]
  pub fn fetch_attributes(&self, input: &str) -> Option<serde_json::Map<String, Value>> {
    let mut locked = self
      .node_of(input)?
      .locked
      .as_ref()?
      .iter()
      .map(|(key, value)| (key.clone(), value.clone()))
      .collect::<serde_json::Map<_, _>>();
    locked.remove("dir");
    Some(locked)
  }

  /// Returns the name of the node `input` refers to.
  #[must_use]
  pub fn target<'a>(&'a self, input: &'a InputRef) -> Option<&'a str> {
    match input {
      InputRef::Node(target) => self.nodes.contains_key(target).then_some(target.as_str()),
      InputRef::Follows(path) => self.find(path),
    }
  }
}
