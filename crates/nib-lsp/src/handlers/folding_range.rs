//! Keep closing delimiters visible for line-only clients. Drop folds that
//! become empty after trimming. Comment folds keep their last line.

use gen_lsp_types as lsp;
use nib_analysis::nixon::{Element, Node, SyntaxKind, TextSize, TokenNode};

use crate::{Client, Error, Handler, Lines, Snapshot, ide::cursor::Analysis};

pub(crate) struct FoldingRanges;

impl Handler for FoldingRanges {
  type Request = lsp::FoldingRangeRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.folding_range_provider = Some(lsp::FoldingRangeProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::FoldingRangeParams,
  ) -> Result<Option<Vec<lsp::FoldingRange>>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(&snapshot, document) else {
      return Ok(None);
    };
    let mut folds = Folds {
      lines:      document.lines(snapshot.encoding()),
      lines_only: snapshot.client.line_folding_only,
      ranges:     Vec::new(),
    };
    folds.collect(analysis.parsed.root());
    // Comment runs are only known once they end, after the folds inside
    // them were found.
    folds
      .ranges
      .sort_by_key(|range| (range.start_line, range.start_character));
    Ok(Some(folds.ranges))
  }
}

struct Folds {
  lines:      Lines,
  lines_only: bool,
  ranges:     Vec<lsp::FoldingRange>,
}

struct Run {
  start:     TextSize,
  end:       TextSize,
  last_line: u32,
  count:     usize,
}

impl Folds {
  fn line(&self, offset: TextSize) -> u32 {
    self.lines.position(offset).line
  }

  fn collect(&mut self, root: Node<'_, '_>) {
    let mut run: Option<Run> = None;
    // The end of the last token that is not whitespace, to tell a comment
    // alone on its line from one after code without a line lookup per
    // token.
    let mut code_end: Option<TextSize> = None;
    for element in root.descendants() {
      match element {
        Element::Node(node) => self.node(node),
        Element::Token(token) => {
          match token.kind() {
            SyntaxKind::Whitespace => {},
            SyntaxKind::LineComment => {
              let line = self.line(token.range().start());
              let alone = code_end.is_none_or(|end| {
                self
                  .lines
                  .text()
                  .get(end.as_usize()..token.range().start().as_usize())
                  .is_some_and(|between| between.contains('\n'))
              });
              match run.as_mut() {
                Some(current) if alone && current.last_line + 1 == line => {
                  current.end = token.range().end();
                  current.last_line = line;
                  current.count += 1;
                },
                _ => {
                  self.flush(run.take());
                  if alone {
                    run = Some(Run {
                      start:     token.range().start(),
                      end:       token.range().end(),
                      last_line: line,
                      count:     1,
                    });
                  }
                },
              }
              code_end = Some(token.range().end());
            },
            _ => {
              self.flush(run.take());
              if matches!(
                token.kind(),
                SyntaxKind::BlockComment | SyntaxKind::DocComment
              ) {
                self.comment(token);
              }
              code_end = Some(token.range().end());
            },
          }
        },
      }
    }
    self.flush(run);
  }

  fn flush(&mut self, run: Option<Run>) {
    let Some(run) = run.filter(|run| run.count > 1) else {
      return;
    };
    self.push_comment(run.start, run.end);
  }

  fn comment(&mut self, token: TokenNode<'_, '_>) {
    self.push_comment(token.range().start(), token.range().end());
  }

  fn push_comment(&mut self, start: TextSize, end: TextSize) {
    let (start, end) = (self.lines.position(start), self.lines.position(end));
    if end.line <= start.line {
      return;
    }
    self.ranges.push(lsp::FoldingRange {
      start_line:      start.line,
      start_character: (!self.lines_only).then_some(start.character),
      end_line:        end.line,
      end_character:   (!self.lines_only).then_some(end.character),
      kind:            Some(lsp::FoldingRangeKind::Comment),
      collapsed_text:  None,
    });
  }

  fn node(&mut self, node: Node<'_, '_>) {
    let delimiters = match node.kind() {
      SyntaxKind::AttributeSet | SyntaxKind::ParameterPattern | SyntaxKind::LegacyLet => {
        (SyntaxKind::LeftBrace, SyntaxKind::RightBrace)
      },
      SyntaxKind::List => (SyntaxKind::LeftBracket, SyntaxKind::RightBracket),
      SyntaxKind::LetIn => (SyntaxKind::LetKeyword, SyntaxKind::InKeyword),
      SyntaxKind::String => {
        let quote = node
          .token(SyntaxKind::IndentedQuote)
          .map_or(SyntaxKind::Quote, |_| SyntaxKind::IndentedQuote);
        (quote, quote)
      },
      _ => return,
    };
    let mut tokens = node.children().filter_map(Element::as_token);
    let open = tokens.find(|token| token.kind() == delimiters.0);
    let close = tokens.filter(|token| token.kind() == delimiters.1).last();
    if let (Some(open), Some(close)) = (open, close) {
      self.push_delimited(open.range().end(), close.range().start());
    }
  }

  fn push_delimited(&mut self, start: TextSize, end: TextSize) {
    let (start, end) = (self.lines.position(start), self.lines.position(end));
    let end_line = if self.lines_only {
      end.line.saturating_sub(1)
    } else {
      end.line
    };
    if end_line <= start.line {
      return;
    }
    self.ranges.push(lsp::FoldingRange {
      start_line: start.line,
      start_character: (!self.lines_only).then_some(start.character),
      end_line,
      end_character: (!self.lines_only).then_some(end.character),
      kind: None,
      collapsed_text: None,
    });
  }
}
