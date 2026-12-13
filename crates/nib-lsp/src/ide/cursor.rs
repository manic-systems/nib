//! Use token and scope range indices for cursor lookups on large files.

use std::sync::Arc;

use nib_analysis::{
  Parsed,
  ScopeMap,
  nixon::{Element, ElementId, Node, SyntaxKind, TextRange, TextSize, TokenNode},
  parse,
  scope::{DefinitionId, Reference, ReferenceId, ReferenceKind, Resolution, ScopeId, WithId},
  scopes,
  syntax::trimmed_range,
};

use crate::{Document, Error, Lines, Snapshot};

pub(crate) struct Analysis {
  pub parsed: Parsed,
  pub map:    Arc<ScopeMap>,
}

impl Analysis {
  /// Parses and resolves `document`, or returns `None` for documents nib
  /// does not analyse.
  #[must_use]
  pub(crate) fn of(snapshot: &Snapshot, document: &Document) -> Option<Self> {
    document
      .analysed
      .then(|| Self::of_file(snapshot, document.file))
  }

  /// Parses and resolves any database file, open or not.
  #[must_use]
  pub(crate) fn of_file(snapshot: &Snapshot, file: nib_analysis::SourceFile) -> Self {
    Self {
      parsed: parse(&snapshot.db, file),
      map:    scopes(&snapshot.db, file),
    }
  }

  #[must_use]
  pub(crate) fn node(&self, id: ElementId) -> Option<Node<'_, '_>> {
    self.parsed.document().element(id)?.as_node()
  }

  #[must_use]
  pub(crate) fn element(&self, id: ElementId) -> Option<Element<'_, '_>> {
    self.parsed.document().element(id)
  }

  #[must_use]
  pub(crate) fn text(&self) -> &str {
    self.parsed.text()
  }

  #[must_use]
  pub(crate) fn slice(&self, range: TextRange) -> &str {
    slice(self.text(), range)
  }

  #[must_use]
  pub(crate) fn whole(&self) -> TextRange {
    TextRange::new(
      TextSize::new(0),
      crate::convert::text_size(self.text().len()),
    )
  }

  /// Returns the scope a reference looks its name up from once its use is
  /// a binding: where it is, except for a plain `inherit x;` in a `let` or
  /// `rec` set, which becomes `x = ...;` and is evaluated inside it.
  #[must_use]
  pub(crate) fn evaluated_in(&self, reference: &Reference) -> ScopeId {
    if reference.kind != ReferenceKind::Inherit {
      return reference.scope;
    }
    self
      .element(reference.element)
      .and_then(Element::parent)
      .and_then(Node::parent)
      .and_then(|container| self.map.scope_of_node(container.id()))
      .unwrap_or(reference.scope)
  }

  /// Whether the only binding for this name assigns a lambda.
  #[must_use]
  pub(crate) fn definition_is_function(&self, definition: DefinitionId) -> bool {
    self
      .map
      .definition(definition)
      .bound_value()
      .and_then(|value| self.node(value))
      .is_some_and(|node| nib_analysis::resolve::unparenthesise(node).kind() == SyntaxKind::Lambda)
  }
}

/// Returns the text of `range` in `text`, or nothing when it is not one.
#[must_use]
pub(crate) fn slice(text: &str, range: TextRange) -> &str {
  text
    .get(range.start().as_usize()..range.end().as_usize())
    .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Target {
  /// The token chosen at the position, if it is not trivia.
  pub token:      Option<ElementId>,
  pub definition: Option<DefinitionId>,
  pub reference:  Option<ReferenceId>,
  pub with:       Option<WithId>,
  /// The range of the name under the position, from the definition site
  /// or the reference.
  pub range:      Option<TextRange>,
}

impl Target {
  /// Returns the definition at the position, or the one the reference
  /// there is bound to.
  #[must_use]
  pub(crate) fn definition_in(&self, map: &ScopeMap) -> Option<DefinitionId> {
    self.definition.or_else(|| {
      self
        .reference
        .and_then(|reference| map.reference(reference).definition())
    })
  }
}

/// Ranks tokens for [`best_token`]: names beat strings, strings beat other
/// code, and trivia never wins.
fn rank(token: TokenNode<'_, '_>) -> u8 {
  match token.kind() {
    SyntaxKind::Identifier | SyntaxKind::OrKeyword => 3,
    SyntaxKind::StringFragment
    | SyntaxKind::Quote
    | SyntaxKind::IndentedQuote
    | SyntaxKind::Path
    | SyntaxKind::PathFragment => 2,
    kind if kind.is_trivia() => 0,
    _ => 1,
  }
}

/// Picks the highest-ranked token touching `offset`, preferring the right
/// token on ties. Ignores trivia.
#[must_use]
pub(crate) fn best_token(parsed: &Parsed, offset: TextSize) -> Option<TokenNode<'_, '_>> {
  let token = match parsed.token_at_offset(offset) {
    nib_analysis::nixon::TokenAtOffset::None => return None,
    nib_analysis::nixon::TokenAtOffset::Single(token) => token,
    nib_analysis::nixon::TokenAtOffset::Between(left, right) => {
      if rank(left) > rank(right) {
        left
      } else {
        right
      }
    },
  };
  (rank(token) > 0).then_some(token)
}

#[must_use]
pub(crate) fn target_at(analysis: &Analysis, offset: TextSize) -> Target {
  let Some(token) = best_token(&analysis.parsed, offset) else {
    return Target::default();
  };
  let mut target = Target {
    token: Some(token.id()),
    ..Target::default()
  };
  if token.kind() == SyntaxKind::WithKeyword {
    target.with = analysis
      .map
      .scope_of_node(token.parent().id())
      .and_then(|scope| {
        match analysis.map.scope(scope).kind {
          nib_analysis::scope::ScopeKind::With(with) => Some(with),
          _ => None,
        }
      });
    return target;
  }
  // Names and their sites only cover names, strings and interpolations,
  // so the token only has to stop a keyword or operator next to a name
  // from counting as the name.
  if rank(token) < 2 && token.kind() != SyntaxKind::InterpolationStart {
    return target;
  }
  let map = &analysis.map;
  let covers = |range: TextRange| range.contains_range(token.range());
  if let Some(definition) = map.definition_at(offset) {
    let site = definition
      .sites
      .iter()
      .find(|site| site.name_range.contains_inclusive(offset));
    if let Some(site) = site.filter(|site| covers(site.name_range)) {
      target.definition = Some(definition.id);
      target.range = Some(site.name_range);
    }
  }
  if let Some(reference) = map.reference_at(offset)
    && covers(reference.range)
  {
    target.reference = Some(reference.id);
    target.range = target.range.or(Some(reference.range));
  }
  target
}

/// Returns the references that stand for the same thing as `reference`
/// when it is not lexically bound: other uses of the name that may come
/// from its innermost `with`, uses of the same global, or of the same
/// unbound name.
#[must_use]
pub(crate) fn unbound_group<'map>(
  map: &'map ScopeMap,
  reference: &'map Reference,
  whole: TextRange,
) -> Vec<&'map Reference> {
  match &reference.resolution {
    Resolution::Definition(_) => Vec::new(),
    Resolution::With(withs) => {
      let Some(innermost) = withs.first() else {
        return Vec::new();
      };
      let range = map.with_scope(*innermost).range;
      // A use under a nested `with` may still come from this one, since
      // which `with` supplies a name is only known at evaluation.
      map
        .references_named_in(&reference.name, range)
        .filter(|other| {
          matches!(
            &other.resolution,
            Resolution::With(found) if found.contains(innermost)
          )
        })
        .collect()
    },
    resolution => {
      map
        .references_named_in(&reference.name, whole)
        .filter(|other| other.resolution == *resolution)
        .collect()
    },
  }
}

/// Returns the range from the `with` keyword to its `;`, and the keyword's
/// range.
#[must_use]
pub(crate) fn with_header(analysis: &Analysis, with: WithId) -> Option<(TextRange, TextRange)> {
  let node = analysis.node(analysis.map.with_scope(with).node)?;
  let keyword = node.token(SyntaxKind::WithKeyword)?;
  let end = node.token(SyntaxKind::Semicolon).map_or_else(
    || trimmed_range(node).end(),
    |semicolon| semicolon.range().end(),
  );
  Some((
    TextRange::new(keyword.range().start(), end),
    keyword.range(),
  ))
}

pub(crate) struct At<'a> {
  pub document: &'a Document,
  pub analysis: Analysis,
  pub lines:    Lines,
  pub offset:   TextSize,
}

impl<'a> At<'a> {
  /// Skips excluded documents. Rejects closed buffers and out-of-range
  /// positions.
  pub(crate) fn of(
    snapshot: &'a Snapshot,
    params: &gen_lsp_types::TextDocumentPositionParams,
  ) -> Result<Option<Self>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(snapshot, document) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let offset = lines.offset(params.position)?;
    Ok(Some(Self {
      document,
      analysis,
      lines,
      offset,
    }))
  }
}
