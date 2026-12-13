use std::sync::{Arc, OnceLock};

use nixon::{
  Document,
  Element,
  ElementId,
  InputError,
  Node,
  ParseOptions,
  TextSize,
  TokenAtOffset,
  TokenNode,
  UrlLiteralPolicy,
};

use crate::{Db, LineIndex, SourceFile};

mod cell {
  use std::sync::Arc;

  use nixon::Document;

  self_cell::self_cell!(
    pub(super) struct ParsedCell {
      owner:     Arc<str>,
      #[covariant]
      dependent: Document,
    }
  );
}

struct Inner {
  cell:           cell::ParsedCell,
  input_error:    Option<InputError>,
  pipe_operators: bool,
  // `(start, end, token)` of every non-empty token in source order, built
  // on first use.
  tokens:         OnceLock<Vec<(TextSize, TextSize, ElementId)>>,
}

/// Source text and lossless syntax tree shared across clones.
#[derive(Clone)]
pub struct Parsed(Arc<Inner>);

impl Parsed {
  /// Parses `text`, leaving name resolution and deprecated URI diagnostics
  /// to analysis. Unsupported input yields an empty tree and
  /// [`Self::input_error`].
  #[must_use]
  pub fn new(text: Arc<str>, pipe_operators: bool) -> Self {
    let options = ParseOptions {
      pipe_operators,
      uri_literals: UrlLiteralPolicy::Allow,
      additional_globals: &[],
      validate_identifiers: false,
    };
    let mut input_error = None;
    let cell = cell::ParsedCell::try_new(text, |source| nixon::parse_with_options(source, options))
      .unwrap_or_else(|error| {
        // Sources nixon cannot represent at all get an empty tree, so every
        // query still has something to walk; `syntax-error` reports the cause.
        input_error = Some(error);
        cell::ParsedCell::new(Arc::from(""), |source| {
          nixon::parse_syntax(source)
            .unwrap_or_else(|_| unreachable!("the empty source is always representable"))
        })
      });
    Self(Arc::new(Inner {
      cell,
      input_error,
      pipe_operators,
      tokens: OnceLock::new(),
    }))
  }

  /// Returns the syntax tree.
  #[must_use]
  pub fn document(&self) -> &Document<'_> {
    self.0.cell.borrow_dependent()
  }

  /// Returns the parsed source text, empty after an input error.
  #[must_use]
  pub fn text(&self) -> &str {
    self.0.cell.borrow_owner()
  }

  #[must_use]
  pub fn root(&self) -> Node<'_, '_> {
    self.document().root()
  }

  /// Returns both adjacent tokens at a boundary, otherwise the token
  /// containing `offset` or none. Builds the token index on first use.
  #[must_use]
  pub fn token_at_offset(&self, offset: TextSize) -> TokenAtOffset<'_, '_> {
    let right = self.token_containing(offset);
    let left = offset
      .get()
      .checked_sub(1)
      .and_then(|before| self.token_containing(TextSize::new(before)));
    match (left, right) {
      (Some(left), Some(right)) if left == right => TokenAtOffset::Single(left),
      (Some(left), Some(right)) => TokenAtOffset::Between(left, right),
      (Some(token), None) | (None, Some(token)) => TokenAtOffset::Single(token),
      (None, None) => TokenAtOffset::None,
    }
  }

  fn token_containing(&self, offset: TextSize) -> Option<TokenNode<'_, '_>> {
    let tokens = self.0.tokens.get_or_init(|| {
      self
        .root()
        .descendants()
        .filter_map(Element::as_token)
        .filter(|token| !token.range().is_empty())
        .map(|token| (token.range().start(), token.range().end(), token.id()))
        .collect()
    });
    let index = tokens
      .partition_point(|(start, ..)| *start <= offset)
      .checked_sub(1)?;
    let (_, end, id) = tokens[index];
    if offset < end {
      self.document().element(id)?.as_token()
    } else {
      None
    }
  }

  /// Returns the input error that forced an empty tree, if any.
  #[must_use]
  pub fn input_error(&self) -> Option<InputError> {
    self.0.input_error
  }
}

impl PartialEq for Parsed {
  fn eq(&self, other: &Self) -> bool {
    // Equal text under equal options parses to an equal tree, which lets
    // salsa skip dependents when an edit is undone.
    Arc::ptr_eq(&self.0, &other.0)
      || (self.0.pipe_operators == other.0.pipe_operators
        && self.0.input_error == other.0.input_error
        && self.text() == other.text())
  }
}

impl Eq for Parsed {}

impl std::fmt::Debug for Parsed {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("Parsed")
      .field("document", self.document())
      .finish_non_exhaustive()
  }
}

/// Parses `file`. Salsa may evict and reparse rarely used trees.
#[salsa::tracked(returns(clone), lru = 256)]
pub fn parse(db: &dyn Db, file: SourceFile) -> Parsed {
  let pipe_operators = db.settings().pipe_operators(db);
  Parsed::new(file.text(db), pipe_operators)
}

/// Returns the line table of `file`.
#[salsa::tracked(returns(clone))]
pub fn line_index(db: &dyn Db, file: SourceFile) -> Arc<LineIndex> {
  Arc::new(LineIndex::new(&file.text(db)))
}
