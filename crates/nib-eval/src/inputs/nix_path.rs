//! Lookup entries for angle-bracket paths.
//!
//! CppNix and Lix differ on whether `NIX_PATH` overrides configured entries.
//! Prefer `builtins.nixPath` when available. Offline discovery uses `NIX_PATH`
//! or the default channels.

use std::path::{Path, PathBuf};

use super::{
  LookupEntry,
  Reason,
  registry::{self, Registries},
};
use crate::key::Environment;

/// Splits `NIX_PATH` on colons, preserving the first colon of recognised
/// URL schemes and `flake:` references.
#[must_use]
pub fn parse(value: &str) -> Vec<String> {
  let bytes = value.as_bytes();
  let mut entries = Vec::new();
  let mut position = 0;
  while position < bytes.len() {
    let start = position;
    let mut value_start = position;
    while position < bytes.len() && bytes[position] != b':' {
      if bytes[position] == b'=' {
        value_start = position + 1;
      }
      position += 1;
    }
    if position == bytes.len() {
      if position != start {
        entries.push(value[start..].to_owned());
      }
      break;
    }
    let rest = &value[value_start..];
    if is_pseudo_url(rest) || rest.starts_with("flake:") {
      position += 1;
      while position < bytes.len() && bytes[position] != b':' {
        position += 1;
      }
    }
    entries.push(value[start..position].to_owned());
    position += 1;
  }
  entries
}

fn is_pseudo_url(value: &str) -> bool {
  if value.starts_with("channel:") {
    return true;
  }
  value.split_once("://").is_some_and(|(scheme, _)| {
    ["http", "https", "file", "channel", "git", "s3", "ssh"].contains(&scheme)
  })
}

/// Lists existing channel paths in search order.
///
/// User channels precede root's `nixpkgs` channel and root's full channel set.
#[must_use]
pub fn default_entries(env: Environment<'_>) -> Vec<String> {
  let state = env("NIX_STATE_DIR")
    .filter(|value| !value.is_empty())
    .map_or_else(|| PathBuf::from("/nix/var/nix"), PathBuf::from);
  let root_channels = state.join("profiles/per-user/root/channels");
  let user = env("HOME").map(|home| PathBuf::from(home).join(".nix-defexpr/channels"));
  [
    user.map(|path| (String::new(), path)),
    Some(("nixpkgs=".to_owned(), root_channels.join("nixpkgs"))),
    Some((String::new(), root_channels)),
  ]
  .into_iter()
  .flatten()
  .filter(|(_, path)| path.exists())
  .map(|(prefix, path)| format!("{prefix}{}", path.display()))
  .collect()
}

/// Parses `NIX_PATH`, falling back to [`default_entries`] only when unset.
#[must_use]
pub fn offline_entries(env: Environment<'_>) -> Vec<String> {
  env("NIX_PATH").map_or_else(
    || default_entries(env),
    |value| parse(&value.to_string_lossy()),
  )
}

/// Splits one entry into its prefix, empty for a bare directory, and path.
#[must_use]
pub fn split(entry: &str) -> (&str, &str) {
  entry.split_once('=').unwrap_or(("", entry))
}

/// Resolves a lookup entry to an existing absolute path without fetching.
///
/// # Errors
///
/// Returns the reason a path is relative, missing or unresolved offline.
pub fn resolve(entry: &str, registries: &Registries) -> Result<LookupEntry, Reason> {
  let (prefix, path) = split(entry);
  let flake = path
    .strip_prefix("flake:")
    .and_then(registry::indirect_id)
    .and_then(|id| registries.resolve(id));
  if let Some(path) = flake {
    return Ok(LookupEntry {
      prefix: prefix.to_owned(),
      path,
    });
  }
  if is_pseudo_url(path) || path.starts_with("flake:") {
    return Err(Reason::Remote {
      entry: entry.to_owned(),
    });
  }
  let path = Path::new(path);
  if !path.is_absolute() {
    return Err(Reason::Relative {
      entry: entry.to_owned(),
    });
  }
  let missing = || {
    Reason::Missing {
      path: path.to_owned(),
    }
  };
  let path = path.canonicalize().map_err(|_| missing())?;
  Ok(LookupEntry {
    prefix: prefix.to_owned(),
    path,
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  fn find_file(entries: &[LookupEntry], target: &str) -> Option<PathBuf> {
    nib_analysis::find_file(entries, target, Path::exists)
  }

  #[test]
  fn splits_like_nix() {
    assert_eq!(
      parse(
        "nixpkgs=https://example.org/a.tar.gz:foo=/x:/bare:nixos=flake:nixpkgs:channel:nixos-25.05"
      ),
      [
        "nixpkgs=https://example.org/a.tar.gz",
        "foo=/x",
        "/bare",
        "nixos=flake:nixpkgs",
        "channel:nixos-25.05",
      ]
    );
    assert_eq!(parse(""), Vec::<String>::new());
    assert_eq!(parse("a=/x::b=/y"), ["a=/x", "", "b=/y"]);
  }

  #[test]
  fn finds_files_like_nix() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let entries = [
      LookupEntry {
        prefix: "nib".to_owned(),
        path:   root.join("src"),
      },
      LookupEntry {
        prefix: String::new(),
        path:   root.to_owned(),
      },
    ];
    assert_eq!(find_file(&entries, "nib"), Some(root.join("src")));
    assert_eq!(
      find_file(&entries, "nib/lib.rs"),
      Some(root.join("src/lib.rs"))
    );
    assert_eq!(find_file(&entries, "nibx"), None);
    assert_eq!(
      find_file(&entries, "src/lib.rs"),
      Some(root.join("src/lib.rs"))
    );
    assert_eq!(find_file(&entries, "nib/missing.rs"), None);
  }
}
