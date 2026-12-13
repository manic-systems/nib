//! Replacing `with x; body` with `let inherit (x) a b; in body` keeps
//! the source lazy and shared. Reject ambiguous nested lookups and names
//! that would capture a reference in `x` inside the new `let`.

use std::collections::BTreeSet;

use nib_analysis::{
  nixon::{
    SyntaxKind,
    TextRange,
    ast::{AstNode as _, With},
  },
  scope::Resolution,
  syntax::{attribute_text, trimmed_range},
};
use nib_lint::TextEdit;

use super::{Refactoring, Request, has_comment_in};
use crate::ide::cursor::{slice, target_at};

pub(super) fn offer(request: &Request<'_>) -> Option<Refactoring> {
  let analysis = request.analysis;
  let map = request.map();
  let with_id = target_at(analysis, request.range.start()).with?;
  let scope = map.with_scope(with_id);
  let node = analysis.node(scope.node)?;
  let with = With::cast(node)?;
  let keyword = with.with_token()?;
  if !keyword.range().contains_range(request.range) {
    return None;
  }
  let semicolon = with.semicolon_token()?;
  let namespace = with.scope()?.syntax();
  let mut names = BTreeSet::new();
  for reference in map.references_through(with_id) {
    match &reference.resolution {
      Resolution::With(withs) if **withs == [with_id] => {
        names.insert(reference.name.clone());
      },
      _ => return None,
    }
  }
  if names.is_empty() {
    return None;
  }
  let namespace_range = trimmed_range(namespace);
  let captured = names.iter().any(|name| {
    map
      .references_named_in(name, namespace_range)
      .next()
      .is_some()
  });
  if captured {
    return None;
  }
  let header = TextRange::new(keyword.range().start(), semicolon.range().end());
  if has_comment_in(
    node,
    TextRange::new(header.start(), namespace_range.start()),
  ) || has_comment_in(node, TextRange::new(namespace_range.end(), header.end()))
  {
    return None;
  }
  let text = request.text();
  // `with (x);` needs no second pair of parentheses.
  let source = if namespace.kind() == SyntaxKind::Parenthesized {
    namespace
      .child_nodes()
      .next()
      .map_or(namespace_range, trimmed_range)
  } else {
    namespace_range
  };
  let source = if source == namespace_range || has_comment_in(namespace, namespace_range) {
    slice(text, namespace_range)
  } else {
    slice(text, source)
  };
  let names = names
    .iter()
    .map(|name| attribute_text(name))
    .collect::<Vec<_>>()
    .join(" ");
  Some(Refactoring::new(
    "Use `let inherit`",
    gen_lsp_types::CodeActionKind::RefactorRewrite,
    vec![TextEdit::replace(
      header,
      format!("let inherit ({source}) {names}; in"),
    )],
  ))
}
