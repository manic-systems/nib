//! Register each handler once in `register` for both dispatch and capability
//! negotiation.

pub(crate) mod code_action;
pub(crate) mod command;
pub(crate) mod completion;
pub(crate) mod definition;
pub(crate) mod diagnostic;
pub(crate) mod document_highlight;
pub(crate) mod document_link;
pub(crate) mod document_symbol;
pub(crate) mod file_rename;
pub(crate) mod folding_range;
pub(crate) mod formatting;
pub(crate) mod hover;
pub(crate) mod inlay_hint;
pub(crate) mod refactor;
pub(crate) mod references;
pub(crate) mod rename;
pub(crate) mod selection_range;
pub(crate) mod semantic_tokens;
pub(crate) mod signature_help;
pub(crate) mod workspace_symbol;

use std::collections::HashMap;

use gen_lsp_types as lsp;
use nib_analysis::SourceFile;
use nib_lint::TextEdit;

use crate::{Error, Registry, Snapshot};

pub(crate) fn register(registry: &mut Registry) {
  registry.add::<diagnostic::PullDiagnostics>();
  registry.add::<code_action::CodeActions>();
  registry.add::<formatting::Formatting>();
  registry.add::<definition::Definition>();
  registry.add::<references::References>();
  registry.add::<document_highlight::DocumentHighlight>();
  registry.add::<rename::PrepareRename>();
  registry.add::<rename::Rename>();
  registry.add::<document_symbol::DocumentSymbols>();
  registry.add::<folding_range::FoldingRanges>();
  registry.add::<selection_range::SelectionRanges>();
  registry.add::<semantic_tokens::SemanticTokensFull>();
  registry.add::<semantic_tokens::SemanticTokensRange>();
  registry.add::<document_link::DocumentLinks>();
  registry.add::<completion::Completion>();
  registry.add::<hover::Hover>();
  registry.add::<workspace_symbol::WorkspaceSymbols>();
  registry.add::<file_rename::WillRenameFiles>();
  registry.add::<inlay_hint::InlayHints>();
  registry.add::<command::Commands>();
  registry.add::<signature_help::SignatureHelp>();
}

#[must_use]
pub(crate) const fn workspace_edit(
  changes: HashMap<lsp::Uri, Vec<lsp::TextEdit>>,
) -> lsp::WorkspaceEdit {
  lsp::WorkspaceEdit {
    changes:            Some(changes),
    document_changes:   None,
    change_annotations: None,
  }
}

/// Skips empty edit lists and rejects the whole edit if any affected buffer
/// changed.
pub(crate) fn file_edits(
  snapshot: &Snapshot,
  edits: impl IntoIterator<Item = (SourceFile, Vec<TextEdit>)>,
) -> Result<lsp::WorkspaceEdit, Error> {
  let mut changes = HashMap::new();
  for (file, edits) in edits {
    if !edits.is_empty() {
      let lines = snapshot.lines_of(file);
      let edits = edits.iter().map(|edit| lines.edit(edit)).collect();
      changes.insert(snapshot.uri_of(file), edits);
    }
  }
  for open in snapshot.documents() {
    if changes.contains_key(&open.uri) {
      open.ensure_current()?;
    }
  }
  Ok(workspace_edit(changes))
}
