use std::collections::HashSet;

use nib_analysis::{
  resolve::unparenthesise,
  scope::{DefinitionId, DefinitionKind},
};

use super::{prelude::*, support::keep_part};
use crate::edit::needs_parentheses;

define_rule! {
  ETA_REDUCTION {
    name: "eta-reduction",
    summary: "Redundant function wrapper",
    category: Style,
    default: Off(Warning),
    origin: "statix W07",
    check: ast(Lambda => check),
  }
}

fn check<'a>(context: &mut Context<'a>, lambda: Lambda<'a, 'a>) {
  let node = lambda.syntax();
  // `x: y: f x y` is one reduction, so follow the chain of lambdas.
  let mut parameters = Vec::new();
  let mut current = lambda;
  let body = loop {
    let Some(definition) = parameter_definition(context, current) else {
      return;
    };
    parameters.push(definition);
    let Some(body) = current.body() else {
      return;
    };
    match Expression::cast(unparenthesise(body.syntax())) {
      Some(Expression::Lambda(inner)) if inner.simple_parameter().is_some() => {
        current = inner;
      },
      _ => break unparenthesise(body.syntax()),
    }
  };
  let Some((function, arguments)) = application(body) else {
    return;
  };
  if arguments.len() != parameters.len() || !is_path(function) {
    return;
  }
  let definitions: HashSet<DefinitionId> = parameters.iter().copied().collect();
  let passes_through = arguments
    .iter()
    .zip(&parameters)
    .all(|(argument, definition)| refers_to(context, *argument) == Some(*definition));
  if !passes_through || mentions(context, function, &definitions) {
    return;
  }
  let function_text = trimmed_text(context.text(), function);
  let wrap = node
    .parent()
    .is_some_and(|parent| needs_parentheses(function, parent, node));
  let fix = keep_part(node, function, "", false, wrap)
    .map(|edits| Fix::unsafe_(format!("Replace with `{function_text}`"), edits));
  context
    .report(
      trimmed_range(node),
      format!("use `{function_text}` directly"),
    )
    .maybe_fix(fix);
}

fn parameter_definition(context: &Context<'_>, lambda: Lambda<'_, '_>) -> Option<DefinitionId> {
  let name = lambda.simple_parameter()?.text();
  let id = lambda.syntax().id();
  let scopes = context.scopes();
  let definition = scopes.definition(scopes.scope(scopes.scope_of_node(id)?).get(name)?);
  (definition.kind == DefinitionKind::LambdaParameter && definition.first_site().node == id)
    .then_some(definition.id)
}

// Split `f a b` into `f` and arguments in source order.
fn application<'a>(node: Node<'a, 'a>) -> Option<(Node<'a, 'a>, Vec<Node<'a, 'a>>)> {
  let mut arguments = Vec::new();
  let mut current = node;
  while let Some(Expression::Apply(apply)) = Expression::cast(current) {
    arguments.push(unparenthesise(apply.argument()?.syntax()));
    current = unparenthesise(apply.function()?.syntax());
  }
  if arguments.is_empty() {
    return None;
  }
  arguments.reverse();
  Some((current, arguments))
}

fn is_path(node: Node<'_, '_>) -> bool {
  match Expression::cast(node) {
    Some(Expression::Literal(_)) => identifier_reference(node).is_some(),
    Some(Expression::Select(select)) => {
      select.or_token().is_none()
        && select
          .value()
          .is_some_and(|value| is_path(unparenthesise(value.syntax())))
    },
    _ => false,
  }
}

fn refers_to(context: &Context<'_>, node: Node<'_, '_>) -> Option<DefinitionId> {
  context
    .scopes()
    .reference_by_element(node.id())?
    .definition()
}

fn mentions(
  context: &Context<'_>,
  node: Node<'_, '_>,
  definitions: &HashSet<DefinitionId>,
) -> bool {
  node
    .descendants()
    .filter_map(Element::as_node)
    .filter(|inner| identifier_reference(*inner).is_some())
    .any(|inner| refers_to(context, inner).is_some_and(|id| definitions.contains(&id)))
}
