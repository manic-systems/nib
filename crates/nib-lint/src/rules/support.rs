pub(crate) use nib_analysis::syntax::{first_name, function_name};
use nib_analysis::{
  Parsed,
  ScopeMap,
  nixon::{Document, ElementId},
  resolve::unparenthesise,
  scope::{Definition, DefinitionKind, WithId},
};

use super::prelude::*;
use crate::{
  edit::{line_start, span},
  suppress::is_deadnix_skip,
};

pub(crate) fn node<'doc, 'src>(
  document: &'doc Document<'src>,
  id: ElementId,
) -> Option<Node<'doc, 'src>> {
  document.element(id)?.as_node()
}

pub(crate) fn tokens_in(
  parsed: &Parsed,
  range: TextRange,
) -> impl Iterator<Item = TokenNode<'_, '_>> {
  let first = if range.is_empty() {
    None
  } else {
    parsed.token_at_offset(range.start()).right_biased()
  };
  std::iter::successors(first, |token| token.next_token())
    .take_while(move |token| token.range().start() < range.end())
}

pub(crate) fn comment_in(parsed: &Parsed, range: TextRange) -> bool {
  tokens_in(parsed, range)
    .any(|token| is_comment(token.kind()) && range.contains(token.range().start()))
}

pub(crate) fn next_significant<'doc, 'src>(
  token: TokenNode<'doc, 'src>,
) -> Option<TokenNode<'doc, 'src>> {
  std::iter::successors(token.next_token(), |token| token.next_token())
    .find(|token| !token.kind().is_trivia())
}

/// Checks for a top-level function, ignoring parentheses. Its arguments
/// may be supplied by name through `callPackage` or the module system.
pub(crate) fn is_root_lambda(context: &Context<'_>, lambda: Node<'_, '_>) -> bool {
  context
    .root()
    .child_nodes()
    .find(|child| child.kind() != SyntaxKind::ErrorNode)
    .is_some_and(|node| unparenthesise(node).id() == lambda.id())
}

pub(crate) fn unused_in_lambdas<'a>(
  context: &Context<'a>,
  kind: DefinitionKind,
) -> Vec<(&'a Definition, Lambda<'a, 'a>)> {
  let scopes = context.scopes();
  scopes
    .definitions()
    .iter()
    .filter(|definition| {
      definition.kind == kind && scopes.references_to(definition.id).next().is_none()
    })
    .filter_map(|definition| {
      let lambda =
        node(context.document(), scopes.scope(definition.scope).node).and_then(Lambda::cast)?;
      Some((definition, lambda))
    })
    .filter(|(_, lambda)| !deadnix_skipped(context, lambda.syntax()))
    .collect()
}

// The engine suppresses only the next line. A skipped function can
// have unused parameters farther down a multiline pattern.
pub(crate) fn deadnix_skipped(context: &Context<'_>, node: Node<'_, '_>) -> bool {
  let source = context.text();
  let Some(first) = first_significant_token(node) else {
    return false;
  };
  let start = line_start(source, first.range().start().as_usize());
  if start == 0 {
    return false;
  }
  let previous = line_start(source, start - 1);
  tokens_in(context.parsed(), span(previous, start - 1))
    .any(|token| token.kind() == SyntaxKind::LineComment && is_deadnix_skip(token.text()))
}

pub(crate) fn entry_names<'doc, 'src: 'doc>(
  entries: impl Iterator<Item = AttributeEntry<'doc, 'src>>,
) -> Option<Vec<String>> {
  let mut names = Vec::new();
  for entry in entries {
    match entry {
      AttributeEntry::Binding(binding) => names.push(first_name(binding)?.into_owned()),
      AttributeEntry::Inherit(inherit) => {
        for component in inherit.attributes() {
          names.push(component.static_name()?.into_owned());
        }
      },
    }
  }
  Some(names)
}

fn namespace(document: &Document<'_>, scopes: &ScopeMap, with: WithId) -> Option<Vec<String>> {
  let expression = node(document, scopes.with_scope(with).node)?
    .child_nodes()
    .find(|child| Expression::cast(*child).is_some())?;
  entry_names(AttributeSet::cast(unparenthesise(expression))?.entries())
}

// Search from the inside out. A known key hides every outer provider,
// while a dynamic namespace leaves them in play.
pub(crate) fn providers(
  document: &Document<'_>,
  scopes: &ScopeMap,
  withs: &[WithId],
  name: &str,
) -> Vec<WithId> {
  let mut found = Vec::new();
  for with in withs {
    match namespace(document, scopes, *with) {
      Some(keys) => {
        if keys.iter().any(|key| key == name) {
          found.push(*with);
          break;
        }
      },
      None => found.push(*with),
    }
  }
  found
}

// Preserve precedence around both the retained expression and the
// prefixed result. Refuse edits that would discard a comment.
pub(crate) fn keep_part(
  node: Node<'_, '_>,
  keep: Node<'_, '_>,
  prefix: &str,
  wrap_keep: bool,
  wrap_outer: bool,
) -> Option<Vec<TextEdit>> {
  let outer = trimmed_range(node);
  let kept = trimmed_range(keep);
  if has_comment_outside(node, &[kept]) {
    return None;
  }
  let mut opening = String::new();
  let mut closing = String::new();
  if wrap_outer {
    opening.push('(');
    closing.push(')');
  }
  opening.push_str(prefix);
  if wrap_keep {
    opening.push('(');
    closing.insert(0, ')');
  }
  Some(vec![
    TextEdit::replace(TextRange::new(outer.start(), kept.start()), opening),
    TextEdit::replace(TextRange::new(kept.end(), outer.end()), closing),
  ])
}

// Require a lexical `lib` or `pkgs`. A bare name under `with lib;`
// can resolve to an unrelated binding.
pub(crate) fn lib_function(
  context: &Context<'_>,
  node: Node<'_, '_>,
  function: &str,
) -> Option<String> {
  use nib_analysis::origin::Origin;
  let scopes = context.scopes();
  let scope = scopes.scope_at(trimmed_range(node).start());
  let lookup = |name| nib_analysis::origin::lookup(scopes, context.document(), scope, name);
  let lib = match lookup("lib") {
    Some(Origin::Package(path) | Origin::Parameter(path)) => path == ["lib"],
    Some(Origin::Local(id)) => {
      context
        .document()
        .element(id)
        .and_then(nib_analysis::nixon::Element::as_node)
        .and_then(|node| nib_analysis::resolve::import_call(scopes, context.parsed(), node))
        .is_some_and(|(kind, _)| kind == nib_analysis::ImportKind::Import)
    },
    _ => false,
  };
  if lib {
    Some(format!("lib.{function}"))
  } else if matches!(lookup("pkgs"), Some(Origin::Package(path)) if path.is_empty())
    || matches!(lookup("pkgs"), Some(Origin::Parameter(path)) if path == ["pkgs"])
  {
    Some(format!("pkgs.lib.{function}"))
  } else {
    None
  }
}

pub(crate) fn is_atomic(node: Node<'_, '_>) -> bool {
  match Expression::cast(node) {
    Some(Expression::Select(select)) => select.or_token().is_none(),
    Some(
      Expression::Literal(_)
      | Expression::String(_)
      | Expression::Path(_)
      | Expression::Parenthesized(_)
      | Expression::List(_)
      | Expression::AttributeSet(_),
    ) => true,
    _ => false,
  }
}
