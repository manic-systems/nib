//! File metadata used to detect stale workspace answers.
//!
//! Changes outside the roots, in untracked file types or preserving both
//! size and modification time can go unnoticed.

use std::{
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
};

use crate::key::{fnv1a, size_and_time};

/// The most files a fingerprint looks at.
pub const MAX_FILES: usize = 20_000;

// Hidden directories at a root that hold pinned inputs.
const PINS: &[&str] = &[".nib", ".tack"];

const SKIPPED: &[&str] = &["node_modules", "target"];

/// File extensions tracked by the fingerprint and editor watchers.
pub const INPUT_EXTENSIONS: &[&str] = &["nix", "json", "toml", "lock", "sh", "patch"];

/// Whether `path` has a tracked extension.
#[must_use]
pub fn is_input(path: &Path) -> bool {
  path
    .extension()
    .and_then(|ext| ext.to_str())
    .is_some_and(|ext| INPUT_EXTENSIONS.contains(&ext))
}

/// Hashes paths, sizes and modification times under `roots`.
///
/// Skips symlinks, unreadable entries, `target`, `node_modules` and hidden
/// directories except each root's `.nib` and `.tack`. Marks the result
/// `truncated` when more than [`MAX_FILES`] matching files are found.
#[must_use]
pub fn fingerprint(roots: &[PathBuf]) -> String {
  let mut entries = Vec::new();
  for root in roots {
    walk(root, root, &mut entries);
  }
  entries.sort();
  let truncated = entries.len() > MAX_FILES;
  entries.truncate(MAX_FILES);
  let mut text = String::new();
  for entry in &entries {
    text.push_str(entry);
    text.push('\n');
  }
  let mut fingerprint = format!("{:016x} {}", fnv1a(text.as_bytes()), entries.len());
  if truncated {
    let _ = write!(fingerprint, " truncated");
  }
  fingerprint
}

fn walk(root: &Path, dir: &Path, entries: &mut Vec<String>) {
  if entries.len() > MAX_FILES {
    return;
  }
  let Ok(read) = fs::read_dir(dir) else {
    return;
  };
  for entry in read.filter_map(Result::ok) {
    if entries.len() > MAX_FILES {
      break;
    }
    let Ok(kind) = entry.file_type() else {
      continue;
    };
    let name = entry.file_name();
    let name = name.to_string_lossy();
    let path = entry.path();
    if kind.is_dir() {
      let pins = dir == root && PINS.contains(&name.as_ref());
      if pins || (!name.starts_with('.') && !SKIPPED.contains(&name.as_ref())) {
        walk(root, &path, entries);
      }
    } else if kind.is_file()
      && is_input(&path)
      && let Ok(metadata) = entry.metadata()
    {
      let relative = path.strip_prefix(root).unwrap_or(&path);
      entries.push(format!(
        "{} {} {}",
        root.display(),
        relative.display(),
        size_and_time(&metadata)
      ));
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn follows_nix_files() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    assert!(fs::create_dir_all(dir.join("modules")).is_ok());
    assert!(fs::create_dir_all(dir.join(".git")).is_ok());
    assert!(fs::write(dir.join("modules/a.nix"), "{ }").is_ok());
    let roots = [dir.to_owned()];
    let before = fingerprint(&roots);
    assert!(before.ends_with(" 1"), "{before}");
    assert!(fs::write(dir.join("README.md"), "x").is_ok());
    assert!(fs::write(dir.join(".git/b.nix"), "x").is_ok());
    assert_eq!(fingerprint(&roots), before);
    assert!(fs::write(dir.join("sources.json"), "[]").is_ok());
    let with_data = fingerprint(&roots);
    assert_ne!(with_data, before);
    assert!(fs::remove_file(dir.join("sources.json")).is_ok());
    assert_eq!(fingerprint(&roots), before);
    assert!(fs::write(dir.join("modules/a.nix"), "{ a = 1; }").is_ok());
    assert_ne!(fingerprint(&roots), before);
  }
}
