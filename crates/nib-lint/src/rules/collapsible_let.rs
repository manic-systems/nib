use std::collections::BTreeSet;

use nib_analysis::{Parsed, ScopeMap, scope::Resolution};

use super::{
  prelude::*,
  support::{comment_in, entry_names},
};
use crate::edit::entry_node;

define_rule! {
  COLLAPSIBLE_LET {
    name: "collapsible-let",
    summary: "Mergeable nested `let` blocks",
    category: Style,
    origin: "statix W06",
    check: ast(LetIn => check),
  }
}

fn check<'a>(context: &mut Context<'a>, outer: LetIn<'a, 'a>) {
  let node = outer.syntax();
  let Some(Expression::LetIn(inner)) = outer.body() else {
    return;
  };
  let Some(merge) = merge(context.parsed(), context.scopes(), outer, inner) else {
    return;
  };
  let Some(inner_let) = inner.let_token() else {
    return;
  };
  // When the enclosing pair is merged in the same round, merging this pair
  // too could bind a name twice, so its fix waits for the next round.
  let parent_merges = node.parent().and_then(LetIn::cast).is_some_and(|parent| {
    parent.body().map(Expression::syntax) == Some(node)
      && merge_edit(context.parsed(), context.scopes(), parent, outer).is_some()
  });
  let fix = match merge {
    Merge::Edit(edit) if !parent_merges => Some(Fix::safe("Merge `let` blocks", vec![edit])),
    _ => None,
  };
  context
    .report(inner_let.range(), "merge the nested `let` blocks")
    .note_at(
      outer
        .let_token()
        .map_or_else(|| trimmed_range(node), TokenNode::range),
      "outer `let`",
    )
    .maybe_fix(fix);
}

fn merge_edit(
  parsed: &Parsed,
  scopes: &ScopeMap,
  outer: LetIn<'_, '_>,
  inner: LetIn<'_, '_>,
) -> Option<TextEdit> {
  match merge(parsed, scopes, outer, inner)? {
    Merge::Edit(edit) => Some(edit),
    Merge::KeepsComment => None,
  }
}

enum Merge {
  Edit(TextEdit),
  // A comment between the two lets rules out automatic removal.
  KeepsComment,
}

fn merge(
  parsed: &Parsed,
  scopes: &ScopeMap,
  outer: LetIn<'_, '_>,
  inner: LetIn<'_, '_>,
) -> Option<Merge> {
  let outer_names = bound_names(outer)?;
  let inner_names = bound_names(inner)?;
  if !outer_names.is_disjoint(&inner_names) {
    return None;
  }
  let outer_range = trimmed_range(outer.syntax());
  let body_range = trimmed_range(inner.syntax());
  let outer_id = outer.syntax().id();
  let outer_scope = scopes.scope_of_node(outer_id)?;
  // Identifier ranges never straddle the body's bounds, so the references
  // outside the body lie before or after it.
  let outside = [
    TextRange::new(outer_range.start(), body_range.start()),
    TextRange::new(body_range.end(), outer_range.end()),
  ];
  let mut candidates = inner_names.iter().flat_map(|name| {
    outside
      .into_iter()
      .flat_map(move |range| scopes.references_named_in(name, range))
  });
  // A reference in the outer bindings to an inner name would be captured,
  // unless it is bound by something inside the binding itself.
  let captured = candidates.any(|reference| {
    outer_range.contains_range(reference.range)
      && !body_range.contains_range(reference.range)
      && inner_names.contains(&*reference.name)
      && match &reference.resolution {
        Resolution::Definition(definition) => {
          // Only a definition nested inside an outer binding, such as a
          // function parameter there, keeps the reference out of reach.
          let scope = scopes.definition(*definition).scope;
          !scopes
            .ancestors(scope)
            .skip(1)
            .any(|ancestor| ancestor.id == outer_scope)
        },
        Resolution::Global | Resolution::With(_) | Resolution::Unresolved => true,
      }
  });
  if captured {
    return None;
  }
  Some(deletion(parsed, outer, inner).map_or(Merge::KeepsComment, Merge::Edit))
}

fn bound_names(let_in: LetIn<'_, '_>) -> Option<BTreeSet<String>> {
  Some(entry_names(let_in.entries())?.into_iter().collect())
}

// Start after the last outer binding so the inner bindings take its layout.
fn deletion(parsed: &Parsed, outer: LetIn<'_, '_>, inner: LetIn<'_, '_>) -> Option<TextEdit> {
  let start = outer.entries().last().map_or_else(
    || outer.let_token().map(|token| token.range().end()),
    |entry| Some(trimmed_range(entry_node(entry)).end()),
  )?;
  let end = inner.let_token()?.range().end();
  let range = TextRange::new(start, end);
  (!comment_in(parsed, range)).then(|| TextEdit::delete(range))
}
