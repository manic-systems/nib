//! Prefer the nearest `let` that preserves every free variable. Otherwise
//! wrap the smallest delimited expression in a new `let`. Check for capture
//! both at the replacement and throughout the new binding's scope.

use nib_analysis::{
  ScopeMap,
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextRange,
    ast::{AstNode as _, AttributeComponent, Binding, Expression, Inherit, LetIn, Select},
  },
  scope::ScopeId,
  syntax::{inherit_source, is_identifier, trim_range, trimmed_range},
};
use nib_lint::{TextEdit, edit::entry_node};

use super::{Refactoring, Request, free_references, line_indent, same_from, starts_line};
use crate::ide::cursor::{best_token, slice};

pub(super) fn offer(request: &Request<'_>) -> Option<Refactoring> {
  let expression = selected(request)?;
  let map = request.map();
  let text = request.text();
  let range = trimmed_range(expression);
  let free = free_references(map, range).collect::<Vec<_>>();
  let base = base_name(expression);
  let inner = scope_outside(map, expression);

  for ancestor in expression.ancestors() {
    let Some(let_in) = LetIn::cast(ancestor) else {
      continue;
    };
    let Some(scope) = map.scope_of_node(ancestor.id()) else {
      continue;
    };
    if !same_from(map, scope, free.iter().copied()) {
      // Scopes further out see fewer names still.
      break;
    }
    let Some(name) = fresh(map, &base, inner, scope, trimmed_range(ancestor)) else {
      continue;
    };
    let last = let_in.entries().last()?;
    let last = trimmed_range(entry_node(last));
    let binding = format!("{name} = {};", slice(text, range));
    let insertion = if starts_line(text, last.start()) {
      format!("\n{}{binding}", line_indent(text, last.start()))
    } else {
      format!(" {binding}")
    };
    return Some(refactoring(&name, vec![
      TextEdit::insert(last.end(), insertion),
      TextEdit::replace(range, name.clone()),
    ]));
  }

  let wrapped = wrap_target(expression)?;
  let outside = scope_outside(map, wrapped);
  if !same_from(map, outside, free.iter().copied()) {
    return None;
  }
  let wrapped_range = trimmed_range(wrapped);
  let name = fresh_until(map, &base, inner, outside, wrapped_range)?;
  let before = slice(text, TextRange::new(wrapped_range.start(), range.start()));
  let after = slice(text, TextRange::new(range.end(), wrapped_range.end()));
  let body = format!("{before}{name}{after}");
  let value = slice(text, range);
  let replacement = if body.contains('\n') || value.contains('\n') {
    let indent = line_indent(text, wrapped_range.start());
    format!("let\n{indent}  {name} = {value};\n{indent}in\n{indent}{body}")
  } else {
    format!("let {name} = {value}; in {body}")
  };
  Some(refactoring(&name, vec![TextEdit::replace(
    wrapped_range,
    replacement,
  )]))
}

fn refactoring(name: &str, edits: Vec<TextEdit>) -> Refactoring {
  Refactoring::new(
    format!("Extract `{name}` to `let`"),
    gen_lsp_types::CodeActionKind::RefactorExtract,
    edits,
  )
}

/// Returns the expression the request selects.
fn selected<'a>(request: &Request<'a>) -> Option<Node<'a, 'a>> {
  let parsed = &request.analysis.parsed;
  let expression = if request.range.is_empty() {
    let token = best_token(parsed, request.range.start())?;
    // The token must belong to the expression itself, not to a binding
    // name, lambda parameter, or attribute path inside it.
    let smallest = Some(token.parent()).filter(|node| Expression::cast(*node).is_some())?;
    if smallest.kind() == SyntaxKind::Lambda && token.kind() == SyntaxKind::Identifier {
      return None;
    }
    smallest
  } else {
    let range = trim_range(parsed, request.range);
    let covering = match parsed.document().covering_element(range) {
      Element::Node(node) => node,
      Element::Token(token) => token.parent(),
    };
    std::iter::once(covering)
      .chain(covering.ancestors())
      .take_while(|node| trimmed_range(*node) == range)
      .filter(|node| Expression::cast(*node).is_some())
      .last()?
  };
  // A lone identifier is trivial: extracting it only renames it.
  if expression.kind() == SyntaxKind::Literal
    && expression.token(SyntaxKind::Identifier).is_some()
  {
    return None;
  }
  if already_named(expression) {
    return None;
  }
  let parent = expression.parent()?;
  let movable = match parent.kind() {
    SyntaxKind::Root | SyntaxKind::AttributePath => false,
    // The source of `inherit (x)` is an expression; its names are not.
    SyntaxKind::Inherit => Inherit::cast(parent).and_then(inherit_source) == Some(expression),
    _ => true,
  };
  movable.then_some(expression)
}

/// Returns whether `expression` is the whole value of an undotted `let` binding.
fn already_named(expression: Node<'_, '_>) -> bool {
  let Some(binding) = expression
    .ancestors()
    .find(|node| node.kind() != SyntaxKind::Parenthesized)
    .and_then(Binding::cast)
  else {
    return false;
  };
  binding
    .syntax()
    .parent()
    .is_some_and(|parent| matches!(parent.kind(), SyntaxKind::LetIn | SyntaxKind::LegacyLet))
    && binding
      .path()
      .is_some_and(|path| path.components().nth(1).is_none())
}

fn scope_outside(map: &ScopeMap, node: Node<'_, '_>) -> ScopeId {
  let range = trimmed_range(node);
  node
    .ancestors()
    .skip(1)
    .filter_map(|ancestor| map.scope_of_node(ancestor.id()))
    .find(|scope| map.scope(*scope).range.contains_range(range))
    .unwrap_or_else(|| map.scope_at(range.start()))
}

/// Returns the smallest proper ancestor of `expression` that a `let` can
/// wrap without parentheses.
fn wrap_target<'a>(expression: Node<'a, 'a>) -> Option<Node<'a, 'a>> {
  expression.ancestors().find(|node| {
    Expression::cast(*node).is_some()
      && node.parent().is_some_and(|parent| {
        match parent.kind() {
          SyntaxKind::Root
          | SyntaxKind::Binding
          | SyntaxKind::Parenthesized
          | SyntaxKind::Interpolation
          | SyntaxKind::Parameter
          | SyntaxKind::IfThenElse => true,
          SyntaxKind::LetIn | SyntaxKind::Lambda | SyntaxKind::With | SyntaxKind::Assert => {
            parent
              .child_nodes()
              .filter(|child| Expression::cast(*child).is_some())
              .last()
              == Some(*node)
          },
          _ => false,
        }
      })
  })
}

fn base_name(expression: Node<'_, '_>) -> String {
  Select::cast(expression)
    .filter(|select| select.or_token().is_none())
    .and_then(Select::path)
    .and_then(|path| path.components().last())
    .and_then(|component| {
      match component {
        AttributeComponent::Identifier(token) => Some(token.text().to_owned()),
        _ => None,
      }
    })
    .filter(|name| is_identifier(name))
    .unwrap_or_else(|| "value".to_owned())
}

/// Returns a name for a binding in the `let` with scope `target` covering
/// `region`, used from `inner`.
fn fresh(
  map: &ScopeMap,
  base: &str,
  inner: ScopeId,
  target: ScopeId,
  region: TextRange,
) -> Option<String> {
  candidates(base).find(|name| {
    map.scope(target).get(name).is_none()
      && unbound_between(map, inner, target, name)
      && map.references_named_in(name, region).next().is_none()
  })
}

/// Returns a name for a new `let` around `region`, evaluated in `outside`
/// and used from `inner`.
fn fresh_until(
  map: &ScopeMap,
  base: &str,
  inner: ScopeId,
  outside: ScopeId,
  region: TextRange,
) -> Option<String> {
  candidates(base).find(|name| {
    unbound_between(map, inner, outside, name)
      && map.references_named_in(name, region).next().is_none()
  })
}

/// Returns whether no scope from `inner` up to, not including, `outer`
/// binds `name`.
fn unbound_between(map: &ScopeMap, inner: ScopeId, outer: ScopeId, name: &str) -> bool {
  map
    .ancestors(inner)
    .take_while(|scope| scope.id != outer)
    .all(|scope| scope.get(name).is_none())
}

fn candidates(base: &str) -> impl Iterator<Item = String> + '_ {
  std::iter::once(base.to_owned()).chain((2..100).map(move |number| format!("{base}{number}")))
}
