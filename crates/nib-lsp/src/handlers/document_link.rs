//! Link existing literal targets, including a directory's `default.nix`.

use gen_lsp_types as lsp;
use nib_analysis::nixon::{Element, SyntaxKind};

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  convert,
  ide::{cursor::Analysis, paths},
};

pub(crate) struct DocumentLinks;

impl Handler for DocumentLinks {
  type Request = lsp::DocumentLinkRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.document_link_provider = Some(lsp::DocumentLinkOptions {
      resolve_provider:           Some(false),
      work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
    });
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DocumentLinkParams,
  ) -> Result<Option<Vec<lsp::DocumentLink>>, Error> {
    let document = snapshot.document(&params.text_document.uri)?.clone();
    let Some(analysis) = Analysis::of(&snapshot, &document) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let links = analysis
      .parsed
      .root()
      .descendants()
      .filter_map(Element::as_token)
      .filter(|token| token.kind() == SyntaxKind::Path)
      .filter_map(|token| {
        let file = paths::resolve_token(&snapshot.db, &document, token)?;
        Some(lsp::DocumentLink {
          range:   lines.range(token.range()),
          target:  Some(convert::path_to_uri(&file)),
          tooltip: None,
          data:    None,
        })
      })
      .collect();
    Ok(Some(links))
  }
}
