//! An explicit build with a zero hash reveals the actual SRI hash. Check
//! the version before and after the build and send a versioned edit so
//! the client can reject changes made in transit.

use std::collections::HashMap;

use gen_lsp_types as lsp;
use nib_eval::{Context, HashOutcome};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, Snapshot, handlers::command::Background, ide::fetcher::hash_fill};

pub(crate) const COMMAND: &str = "nib.fillHash";

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Fill {
  uri:        lsp::Uri,
  version:    i32,
  range:      lsp::Range,
  before:     String,
  after:      String,
  expression: String,
}

#[must_use]
pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  let (snapshot, document) = (cursor.snapshot, cursor.document);
  if !snapshot.eval.enable {
    return Vec::new();
  }
  let nixpkgs = nib_analysis::arguments::nixpkgs(&snapshot.db, document.file);
  let Some(fill) = hash_fill(
    &snapshot.db,
    document.file,
    cursor.analysis,
    cursor.range,
    nixpkgs.as_deref(),
  ) else {
    return Vec::new();
  };
  let lines = document.lines(snapshot.encoding());
  let title = match (fill.update, fill.callee) {
    (true, Some(name)) => format!("Update hash for {name}"),
    (true, None) => "Update hash".to_owned(),
    (false, _) => "Fill hash".to_owned(),
  };
  let argument = Fill {
    uri:        document.uri.clone(),
    version:    document.version,
    range:      lines.range(fill.range),
    before:     fill.before,
    after:      fill.after,
    expression: fill.expression,
  };
  vec![super::quick_fix(super::command(title, COMMAND, vec![
    serde_json::json!(argument),
  ]))]
}

/// Discard the result if the document changed during the build.
pub(crate) fn run(
  snapshot: Snapshot,
  arguments: &[Value],
  token: Option<lsp::ProgressToken>,
) -> Result<Value, Error> {
  let fill = arguments
    .first()
    .and_then(|argument| Fill::deserialize(argument).ok())
    .ok_or_else(|| Error::invalid_params(format!("invalid arguments for `{COMMAND}`")))?;
  let document = snapshot.document(&fill.uri)?.clone();
  if document.version != fill.version {
    return Err(Error::content_modified());
  }
  let context = Context {
    dir:                    document.path.parent().map(ToOwned::to_owned),
    lookup_path:            snapshot
      .discovery_of(&document.path)
      .map_or_else(Vec::new, |discovery| discovery.lookup_path.clone()),
    import_from_derivation: false,
  };
  let eval = (*snapshot.eval).clone();
  let versioned = snapshot.client.versioned_edits;
  let background = Background::begin(&snapshot, token, "Computing hash".to_owned());
  // Building may take minutes and needs no database.
  drop(snapshot);
  let outcome = nib_eval::hash::fill(&eval, &fill.expression, &context, background.cancel())
    .map_err(|error| {
      background.fail(format!(
        "computing the hash: {}",
        nib_eval::error_chain(&error)
      ))
    })?;
  let got = match outcome {
    HashOutcome::Mismatch { got, .. } => got,
    // Only a build with a placeholder would match, which is no hash.
    HashOutcome::Matched => {
      return Err(background.fail("build accepted the placeholder hash".to_owned()));
    },
  };
  if !document.is_current() {
    return Err(background.fail("document changed. Recompute the hash".to_owned()));
  }
  let edit = lsp::TextEdit {
    range:    fill.range,
    new_text: format!("{}\"{got}\"{}", fill.before, fill.after),
  };
  let workspace_edit = if versioned {
    lsp::WorkspaceEdit {
      changes:            None,
      document_changes:   Some(vec![lsp::DocumentChange::TextDocumentEdit(
        lsp::TextDocumentEdit {
          text_document: lsp::OptionalVersionedTextDocumentIdentifier {
            version:                  Some(fill.version),
            text_document_identifier: lsp::TextDocumentIdentifier { uri: fill.uri },
          },
          edits:         vec![edit.into()],
        },
      )]),
      change_annotations: None,
    }
  } else {
    crate::handlers::workspace_edit(HashMap::from([(fill.uri, vec![edit])]))
  };
  background
    .outbox()
    .request::<lsp::ApplyWorkspaceEditRequest>(lsp::ApplyWorkspaceEditParams {
      label:    Some("Fill hash".to_owned()),
      edit:     workspace_edit,
      metadata: None,
    });
  background.end(got.clone());
  Ok(Value::String(got))
}
