//! Create the missing import target. For an existing directory this is
//! `default.nix`. Only clients supporting `CreateFile` can apply the edit.

use gen_lsp_types as lsp;
use nib_analysis::{Db as _, FileStatus, index::summary};

use crate::{
  convert,
  ide::{cursor::best_token, paths},
};

#[must_use]
pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  if !cursor.snapshot.client.create_files {
    return Vec::new();
  }
  let Some(path) = missing(cursor) else {
    return Vec::new();
  };
  let shown = cursor.snapshot.display(&path);
  vec![lsp::CodeAction {
    title: format!("Create `{shown}`"),
    kind: Some(lsp::CodeActionKind::QuickFix),
    edit: Some(lsp::WorkspaceEdit {
      changes:            None,
      document_changes:   Some(vec![lsp::DocumentChange::CreateFile(lsp::CreateFile {
        uri:           convert::path_to_uri(&path),
        options:       Some(lsp::CreateFileOptions {
          overwrite:        Some(false),
          ignore_if_exists: Some(true),
        }),
        annotation_id: None,
      })]),
      change_annotations: None,
    }),
    ..lsp::CodeAction::default()
  }]
}

fn missing(cursor: &super::Cursor<'_>) -> Option<std::path::PathBuf> {
  let (snapshot, document) = (cursor.snapshot, cursor.document);
  let range = cursor.range;
  let db = &snapshot.db;
  let status = |path: &std::path::Path| db.load(path).status(db);
  // An import around the cursor: what it would read.
  let import = summary(db, document.file)
    .imports
    .iter()
    .find(|import| import.range.contains_range(range))
    .cloned();
  if let Some(import) = import {
    return match status(&import.path) {
      FileStatus::Missing => Some(import.path),
      FileStatus::Directory => {
        let default = import.path.join("default.nix");
        (status(&default) == FileStatus::Missing).then_some(default)
      },
      FileStatus::Text | FileStatus::TooLarge | FileStatus::Unreadable => None,
    };
  }
  let path = paths::literal_path(
    document,
    best_token(&cursor.analysis.parsed, range.start())?,
  )?;
  (status(&path) == FileStatus::Missing).then_some(path)
}
