//! Resolve literals relative to the containing file through the database.
//! As with `import`, directories stand for `default.nix`. Leave search
//! paths and interpolations to input resolution or evaluation.

use std::path::{Path, PathBuf};

use nib_analysis::{
  Db,
  nixon::{SyntaxKind, TokenNode},
  resolve::{resolve_import, resolve_literal},
};

use crate::{Document, convert};

/// Returns the path the path literal `token` names, if it is a plain
/// `Path` token in a `Literal`, whether it exists or not.
#[must_use]
pub(crate) fn literal_path(document: &Document, token: TokenNode<'_, '_>) -> Option<PathBuf> {
  if token.kind() != SyntaxKind::Path || token.parent().kind() != SyntaxKind::Literal {
    return None;
  }
  let literal = token.text();
  // Only documents with a file behind them have a directory to resolve
  // relative literals against; `untitled:` ones do not.
  if literal.starts_with('/') || literal.starts_with("~/") {
    resolve_literal(literal, Path::new("/"))
  } else {
    let file = convert::uri_to_path(&document.uri)?;
    resolve_literal(literal, file.parent()?)
  }
}

/// Returns the file the path literal `token` names, if it is a plain
/// `Path` token in a `Literal` and the file exists.
#[must_use]
pub(crate) fn resolve_token(
  db: &dyn Db,
  document: &Document,
  token: TokenNode<'_, '_>,
) -> Option<PathBuf> {
  let path = literal_path(document, token)?;
  resolve_import(db, &path).map(|file| file.path(db).clone())
}

#[must_use]
pub(crate) const fn is_path_char(character: char) -> bool {
  character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '+' | '-' | '/' | '~')
}
