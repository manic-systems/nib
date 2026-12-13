//! Highlight binding sites as writes, uses as reads and `with` as text.

use gen_lsp_types as lsp;

use super::references::{Role, occurrences};
use crate::{Client, Error, Handler, Snapshot, ide::cursor::At};

pub(crate) struct DocumentHighlight;

impl Handler for DocumentHighlight {
  type Request = lsp::DocumentHighlightRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.document_highlight_provider = Some(lsp::DocumentHighlightProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DocumentHighlightParams,
  ) -> Result<Option<Vec<lsp::DocumentHighlight>>, Error> {
    if snapshot
      .open_document(&params.text_document_position_params.text_document.uri)
      .is_none()
    {
      return Ok(None);
    }
    let Some(at) = At::of(&snapshot, &params.text_document_position_params)? else {
      return Ok(None);
    };
    let found = occurrences(&at.analysis, at.offset, true);
    if found.is_empty() {
      return Ok(None);
    }
    Ok(Some(
      found
        .into_iter()
        .map(|(range, role)| {
          lsp::DocumentHighlight {
            range: at.lines.range(range),
            kind:  Some(match role {
              Role::Write => lsp::DocumentHighlightKind::Write,
              Role::Read => lsp::DocumentHighlightKind::Read,
              Role::Text => lsp::DocumentHighlightKind::Text,
            }),
          }
        })
        .collect(),
    ))
  }
}
