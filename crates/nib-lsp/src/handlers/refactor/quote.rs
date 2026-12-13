//! Quoted static names still bind variables in `let` and `rec`. Unquote
//! only plain identifiers, excluding contextual keywords such as `or`.

use nib_analysis::{
  nixon::{Element, Node, SyntaxKind, TextRange},
  syntax::{is_identifier, trimmed_range},
};
use nib_lint::TextEdit;

use super::{Refactoring, Request};
use crate::ide::cursor::{best_token, slice};

pub(super) fn offer(request: &Request<'_>) -> Option<Refactoring> {
  let token = best_token(&request.analysis.parsed, request.range.start())?;
  let inside = |range: TextRange| range.contains_range(request.range);
  if matches!(token.kind(), SyntaxKind::Identifier | SyntaxKind::OrKeyword)
    && is_name_position(token.parent())
    && inside(token.range())
  {
    let name = token.text();
    return Some(Refactoring::new(
      format!("Quote attribute `{name}`"),
      gen_lsp_types::CodeActionKind::RefactorRewrite,
      vec![TextEdit::replace(token.range(), format!("\"{name}\""))],
    ));
  }
  let string = token
    .ancestors()
    .find(|node| node.kind() == SyntaxKind::String)?;
  let parent = string.parent()?;
  if !is_name_position(parent) {
    return None;
  }
  let range = trimmed_range(string);
  if !inside(range) {
    return None;
  }
  let name = plain_content(string)?;
  let text = request.text();
  // Only a literal identifier: an escape would mean reading the value.
  (is_identifier(name) && slice(text, range) == format!("\"{name}\"")).then(|| {
    Refactoring::new(
      format!("Unquote attribute `{name}`"),
      gen_lsp_types::CodeActionKind::RefactorRewrite,
      vec![TextEdit::replace(range, name)],
    )
  })
}

/// Returns whether names directly in `node` are attribute names.
fn is_name_position(node: Node<'_, '_>) -> bool {
  matches!(node.kind(), SyntaxKind::AttributePath | SyntaxKind::Inherit)
}

/// Returns the single fragment of a double-quoted string, as written.
fn plain_content<'src>(string: Node<'_, 'src>) -> Option<&'src str> {
  let mut parts = string
    .children()
    .filter(|element| !element.kind().is_trivia());
  if parts.next()?.kind() != SyntaxKind::Quote {
    return None;
  }
  let fragment = match parts.next()? {
    Element::Token(token) if token.kind() == SyntaxKind::StringFragment => token.text(),
    _ => return None,
  };
  (parts.next()?.kind() == SyntaxKind::Quote && parts.next().is_none()).then_some(fragment)
}
