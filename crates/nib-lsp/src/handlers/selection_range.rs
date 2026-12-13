//! Start at the token, even on trivia. Trim enclosing nodes and omit
//! duplicate ranges so every selection grows.

use gen_lsp_types as lsp;
use nib_analysis::{nixon::TextRange, syntax::trimmed_range};

use crate::{Client, Error, Handler, Snapshot, ide::cursor::Analysis};

pub(crate) struct SelectionRanges;

impl Handler for SelectionRanges {
  type Request = lsp::SelectionRangeRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.selection_range_provider = Some(lsp::SelectionRangeProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::SelectionRangeParams,
  ) -> Result<Option<Vec<lsp::SelectionRange>>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(&snapshot, document) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let mut result = Vec::with_capacity(params.positions.len());
    for position in params.positions {
      let offset = lines.offset(position)?;
      let chain = chain(&analysis, offset);
      // The protocol wants one answer per position, so an empty file
      // answers with the empty range at the position.
      let mut selection = None;
      for range in chain.into_iter().rev() {
        selection = Some(Box::new(lsp::SelectionRange {
          range:  lines.range(range),
          parent: selection,
        }));
      }
      result.push(selection.map_or(
        lsp::SelectionRange {
          range:  lsp::Range {
            start: position,
            end:   position,
          },
          parent: None,
        },
        |selection| *selection,
      ));
    }
    Ok(Some(result))
  }
}

/// Returns the ranges around `offset`, innermost first, without repeats.
fn chain(analysis: &Analysis, offset: nib_analysis::nixon::TextSize) -> Vec<TextRange> {
  let parsed = &analysis.parsed;
  let token = crate::ide::cursor::best_token(parsed, offset)
    .or_else(|| parsed.token_at_offset(offset).right_biased());
  let Some(token) = token else {
    return Vec::new();
  };
  let mut ranges = vec![token.range()];
  for node in token.ancestors() {
    let range = trimmed_range(node);
    // A node often has the same range as its only child, and the trimmed
    // range of the node a trivia token leads does not contain the token.
    let grows = ranges
      .last()
      .is_none_or(|last| *last != range && range.contains_range(*last));
    if grows {
      ranges.push(range);
    }
  }
  ranges
}
