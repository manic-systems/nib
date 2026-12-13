//! Each rewrite checks its own semantic preconditions. Reparse the result
//! and reject edits that introduce syntax errors or lose comments.

mod attribute_path;
mod extract;
mod final_attrs;
mod inline;
mod quote;
mod string;
mod with_inherit;

use gen_lsp_types as lsp;
use nib_analysis::{
  Parsed,
  ScopeMap,
  nixon::{Node, TextRange, TextSize},
  scope::{Reference, ScopeId},
  syntax::comments_in,
};
use nib_lint::TextEdit;

use crate::ide::cursor::Analysis;

#[derive(Clone, Debug)]
pub(crate) struct Refactoring {
  pub title: String,
  pub kind:  lsp::CodeActionKind,
  pub edits: Vec<TextEdit>,
}

impl Refactoring {
  fn new(title: impl Into<String>, kind: lsp::CodeActionKind, edits: Vec<TextEdit>) -> Self {
    Self {
      title: title.into(),
      kind,
      edits,
    }
  }
}

pub(super) struct Request<'a> {
  pub analysis: &'a Analysis,
  pub range:    TextRange,
}

impl Request<'_> {
  fn text(&self) -> &str {
    self.analysis.text()
  }

  fn map(&self) -> &ScopeMap {
    &self.analysis.map
  }
}

#[must_use]
pub(crate) fn refactorings(
  db: &dyn nib_analysis::Db,
  file: nib_analysis::SourceFile,
  analysis: &Analysis,
  range: TextRange,
  pipe_operators: bool,
) -> Vec<Refactoring> {
  if !analysis.parsed.document().is_valid() || analysis.parsed.input_error().is_some() {
    return Vec::new();
  }
  let request = Request { analysis, range };
  let mut found = Vec::new();
  found.extend(attribute_path::offer(&request));
  found.extend(extract::offer(&request));
  found.extend(inline::offer(&request));
  found.extend(with_inherit::offer(&request));
  found.extend(quote::offer(&request));
  found.extend(string::offer(&request));
  found.extend(final_attrs::offer(db, file, &request));
  found
    .into_iter()
    .filter(|refactoring| checked(&analysis.parsed, &refactoring.edits, pipe_operators))
    .collect()
}

/// Returns whether `edits` apply to the text of `before` and give a text
/// that parses without errors and still holds every comment of it.
fn checked(before: &Parsed, edits: &[TextEdit], pipe_operators: bool) -> bool {
  let text = before.text();
  let Some(parsed) = nib_lint::edit::checked(text, edits, pipe_operators) else {
    return false;
  };
  let mut kept = comments(&parsed);
  comments(before).into_iter().all(|comment| {
    kept
      .iter()
      .position(|candidate| *candidate == comment)
      .map(|index| kept.swap_remove(index))
      .is_some()
  })
}

fn comments(parsed: &Parsed) -> Vec<&str> {
  comments_in(parsed.root(), parsed.root().range())
    .map(nib_analysis::nixon::TokenNode::text)
    .collect()
}

fn has_comment_in(node: Node<'_, '_>, range: TextRange) -> bool {
  comments_in(node, range).next().is_some()
}

fn line_indent(text: &str, offset: TextSize) -> &str {
  let offset = offset.as_usize().min(text.len());
  let start = nib_lint::edit::line_start(text, offset);
  let line = &text[start..];
  let end = line
    .find(|character| character != ' ' && character != '\t')
    .unwrap_or(line.len());
  &line[..end]
}

/// Returns whether only blanks precede `offset` on its line.
fn starts_line(text: &str, offset: TextSize) -> bool {
  nib_lint::edit::starts_line(text, offset.as_usize().min(text.len()))
}

/// Returns whether every reference in `references` resolves the same when
/// looked up from `scope`.
fn same_from<'a>(
  map: &ScopeMap,
  scope: ScopeId,
  mut references: impl Iterator<Item = &'a Reference>,
) -> bool {
  references.all(|reference| map.resolves_same(scope, reference))
}

fn free_references(map: &ScopeMap, range: TextRange) -> impl Iterator<Item = &Reference> + '_ {
  map.references_in(range).filter(move |reference| {
    reference.definition().is_none_or(|definition| {
      let scope = map.definition(definition).scope;
      !range.contains_range(map.scope(scope).range)
    })
  })
}

/// Returns `text` for `value` in place of `slot`, parenthesised when needed.
fn for_slot(text: &str, value: Node<'_, '_>, slot: Node<'_, '_>) -> String {
  if slot
    .parent()
    .is_some_and(|parent| nib_lint::edit::needs_parentheses(value, parent, slot))
  {
    format!("({text})")
  } else {
    text.to_owned()
  }
}
