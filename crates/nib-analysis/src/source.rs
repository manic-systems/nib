//! Source directories available without evaluation or a network request.
use std::path::{Component, Path, PathBuf};

use crate::{
  Db,
  SourceFile,
  callee::{self, Derivation},
  nixon::{
    SyntaxKind,
    ast::{AstNode as _, Expression},
  },
  origin,
  resolve::resolve_literal,
  store,
  syntax,
};

/// A directory source or the expected store location of a fixed-output tree.
#[derive(Debug)]
pub struct Source {
  /// Expected directory before applying `sourceRoot`. It may be absent.
  pub path:  PathBuf,
  /// Whether the path was computed from a fetcher's literal hash.
  pub fixed: bool,
}

impl Source {
  /// Resolve the expected directory using only syntax and the Nix store layout.
  #[must_use]
  pub fn of(db: &dyn Db, file: SourceFile, drv: Derivation<'_>) -> Option<Self> {
    let value = callee::binding(drv.attrs, "src")?.value()?;
    match value {
      Expression::Literal(lit) => {
        let token = syntax::first_significant_token(lit.syntax())?;
        if token.kind() != SyntaxKind::Path {
          return None;
        }
        let path = resolve_literal(token.text(), file.path(db).parent()?)?;
        Some(Self { path, fixed: false })
      },
      Expression::Apply(call) => {
        let fetcher = origin::of(db, file, call.function()?.syntax().id());
        fetcher.fetcher()?;
        // A hash alone does not tell us whether the result is a tree.
        // Limit automatic path inference to archive unpackers and repository
        // fetchers. The explicit action verifies the evaluated mode and path.
        let name = fetcher.package()?.last()?.as_str();
        if !name.starts_with("fetchFrom") && !matches!(name, "fetchgit" | "fetchzip") {
          return None;
        }
        let Expression::AttributeSet(args) = call.argument()? else {
          return None;
        };
        let hash = callee::sibling_string(args, "hash")
          .or_else(|| callee::sibling_string(args, "sha256"))?;
        let hash = crate::hash::parse(&hash, crate::HashAlgorithm::Sha256)?;
        if hash.algorithm != crate::HashAlgorithm::Sha256 || hash.is_zero() {
          return None;
        }
        let name = if callee::has_entry(args, "name") {
          callee::sibling_string(args, "name")?
        } else {
          "source".to_owned()
        };
        let dir = store::store_dir(&|key| std::env::var_os(key));
        let path = store::source_path(&dir, &hash.bytes.try_into().ok()?, &name)?;
        Some(Self { path, fixed: true })
      },
      _ => None,
    }
  }

  /// Returns the existing directory stdenv enters after unpacking.
  /// Returns `None` for multiple sources, custom unpacking or a root
  /// that cannot be resolved inside the source tree.
  #[must_use]
  pub fn root(db: &dyn Db, file: SourceFile, drv: Derivation<'_>) -> Option<PathBuf> {
    if [
      "srcs",
      "setSourceRoot",
      "unpackPhase",
      "unpackCmd",
      "postUnpack",
      "dontUnpack",
    ]
    .iter()
    .any(|k| callee::has_entry(drv.attrs, k))
    {
      return None;
    }
    let source = Self::of(db, file, drv)?;
    let dir = source.path.canonicalize().ok().filter(|p| p.is_dir())?;
    if !callee::has_entry(drv.attrs, "sourceRoot") {
      return Some(dir);
    }
    let root = callee::sibling_string(drv.attrs, "sourceRoot")?;
    let name = source.path.file_name()?.to_str()?;
    let name = if source.fixed {
      hallmark::store_path::StorePathRef::from_component(name)
        .ok()?
        .name()
    } else {
      name
    };
    let relative = Path::new(&root).strip_prefix(name).ok()?;
    let subdir = dir.join(relative).canonicalize().ok()?;
    (subdir.starts_with(dir) && subdir.is_dir()).then_some(subdir)
  }
}

fn safe_name(s: &str) -> bool {
  !s.is_empty()
    && s
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
}

/// Joins a relative path to `root`, allowing missing components.
/// Rejects parent traversal, unsafe names, symlinks below `root` and
/// metadata errors other than a missing path.
#[must_use]
pub fn child(root: &Path, relative: &str) -> Option<PathBuf> {
  let mut path = root.to_owned();
  for component in Path::new(relative).components() {
    match component {
      Component::CurDir => continue,
      Component::Normal(name) if safe_name(name.to_str()?) && !name.to_str()?.contains('?') => {
        path.push(name);
      },
      _ => return None,
    }
    match path.symlink_metadata() {
      Ok(meta) if meta.is_symlink() => return None,
      Err(err) if err.kind() != std::io::ErrorKind::NotFound => return None,
      _ => {},
    }
  }
  Some(path)
}
