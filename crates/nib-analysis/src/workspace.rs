//! Workspace discovery and repository ignore rules.

use std::{
  path::{Path, PathBuf},
  sync::Arc,
};

use ignore::{
  WalkBuilder,
  gitignore::{Gitignore, GitignoreBuilder},
};

use crate::{Db, FileStatus, SourceFile};

/// Files evaluated by convention, including packages discovered by the
/// Nixpkgs by-name overlay when only the package itself is open.
#[must_use]
pub fn is_entry_point(path: &Path) -> bool {
  match path.file_name().and_then(|name| name.to_str()) {
    None
    | Some(
      "flake.nix" | "default.nix" | "shell.nix" | "release.nix" | "configuration.nix" | "home.nix",
    ) => true,
    Some("package.nix") => {
      path
        .ancestors()
        .nth(3)
        .is_some_and(|p| p.ends_with("pkgs/by-name"))
    },
    _ => false,
  }
}

/// Yields `.nix` files and traversal errors under `root`.
/// Skips hidden entries and honours ignore files, including `.ignore`.
pub fn nix_files(root: &Path) -> impl Iterator<Item = Result<PathBuf, ignore::Error>> {
  WalkBuilder::new(root).build().filter_map(|entry| {
    match entry {
      Ok(entry)
        if entry.file_type().is_some_and(|kind| kind.is_file())
          && entry.path().extension().is_some_and(|ext| ext == "nix") =>
      {
        Some(Ok(entry.into_path()))
      },
      Ok(_) => None,
      Err(error) => Some(Err(error)),
    }
  })
}

/// Compiled Git ignore patterns and their base directory.
#[derive(Clone, Debug)]
pub struct IgnoreRules {
  text:    std::sync::Arc<str>,
  matcher: Gitignore,
}

// Equal sources compile to equal matchers, so salsa can compare by text.
impl PartialEq for IgnoreRules {
  fn eq(&self, other: &Self) -> bool {
    self.text == other.text && self.matcher.path() == other.matcher.path()
  }
}

impl Eq for IgnoreRules {}

/// Compiles `.gitignore` relative to its directory or `.git/info/exclude`
/// relative to the repository root. Invalid patterns are skipped.
/// Missing text or a failed compilation yields an empty matcher.
#[salsa::tracked(returns(clone))]
pub fn ignore_rules(db: &dyn Db, file: SourceFile) -> Arc<IgnoreRules> {
  let path = file.path(db);
  let dir = if path.ends_with(".git/info/exclude") {
    path.ancestors().nth(3)
  } else {
    path.parent()
  }
  .unwrap_or(path);
  let text = file.text(db);
  let mut builder = GitignoreBuilder::new(dir);
  if file.status(db) == FileStatus::Text {
    for line in text.lines() {
      // A malformed pattern is skipped, as Git skips it.
      let _ = builder.add_line(Some(path.to_owned()), line);
    }
  }
  let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
  Arc::new(IgnoreRules { text, matcher })
}

/// Checks repository ignore files for `path`, treating it as a directory
/// when `is_dir` is set. Paths outside `root` return `false`.
///
/// Deeper `.gitignore` files take precedence over parent rules and
/// `.git/info/exclude`. Machine-specific global excludes are ignored.
#[must_use]
pub fn is_ignored(db: &dyn Db, root: &Path, path: &Path, is_dir: bool) -> bool {
  let Ok(relative) = path.strip_prefix(root) else {
    return false;
  };
  // Ignore patterns apply to entries inside the tree, never the root itself.
  if relative.as_os_str().is_empty() {
    return false;
  }
  let mut files = vec![root.join(".git/info/exclude")];
  let mut dir = root.to_owned();
  files.push(dir.join(".gitignore"));
  for component in relative.parent().into_iter().flat_map(Path::components) {
    dir.push(component);
    files.push(dir.join(".gitignore"));
  }
  let mut ignored = false;
  for file in files {
    if db.stat(&file).status(db) != FileStatus::Text {
      continue;
    }
    let rules = ignore_rules(db, db.load(&file));
    // The matcher strips a byte prefix, whereas Path also accepts embedded `./`.
    let Ok(candidate) = path.strip_prefix(rules.matcher.path()) else {
      continue;
    };
    let decision = rules.matcher.matched_path_or_any_parents(candidate, is_dir);
    if !decision.is_none() {
      ignored = decision.is_ignore();
    }
  }
  ignored
}
