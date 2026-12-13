use nib_analysis::callee::global_name;

use super::{prelude::*, similar::closest};

define_rule! {
  UNKNOWN_BUILTIN {
    name: "unknown-builtin",
    summary: "Unknown builtin",
    category: Correctness,
    check: ast(Select => check),
  }
}

fn check<'a>(context: &mut Context<'a>, select: Select<'a, 'a>) {
  let node = select.syntax();
  if select.or_token().is_some() {
    return;
  }
  let Some(subject) = select.value().map(AstNode::syntax) else {
    return;
  };
  if global_name(context.scopes(), subject) != Some("builtins") {
    return;
  }
  let Some(component) = select.path().and_then(|path| path.components().next()) else {
    return;
  };
  let Some(name) = component.static_name() else {
    return;
  };
  let db = context.db();
  let known = db.settings().builtins(db);
  if known.iter().any(|known| *known == name) || is_guarded(node, &name) {
    return;
  }
  let range = TextRange::new(
    trimmed_range(subject).start(),
    component_range(component).end(),
  );
  let suggestion = closest(&name, known.iter().map(String::as_str));
  let message = suggestion.map_or_else(
    || format!("unknown builtin `{name}`"),
    |suggestion| format!("unknown builtin `{name}`. Did you mean `{suggestion}`?"),
  );
  context.report(range, message);
}

// A feature check can guard version-specific builtins in a branch
// or on the right of a short-circuit operator.
fn is_guarded(node: Node<'_, '_>, name: &str) -> bool {
  let mut child = node;
  for ancestor in node.ancestors() {
    let guard = IfThenElse::cast(ancestor).map_or_else(
      || logical_guard(ancestor, child),
      |if_then_else| {
        if_then_else
          .condition()
          .filter(|condition| condition.syntax() != child)
      },
    );
    if guard.is_some_and(|guard| tests_for(guard.syntax(), name)) {
      return true;
    }
    child = ancestor;
  }
  false
}

fn logical_guard<'doc, 'src>(
  node: Node<'doc, 'src>,
  child: Node<'doc, 'src>,
) -> Option<Expression<'doc, 'src>> {
  let binary = BinaryOperation::cast(node)?;
  let logical = matches!(
    binary.operator(),
    Some(BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Implication)
  );
  binary
    .left()
    .filter(|left| logical && left.syntax() != child)
}

fn tests_for(node: Node<'_, '_>, name: &str) -> bool {
  std::iter::once(node)
    .chain(node.descendants().filter_map(Element::as_node))
    .filter_map(HasAttribute::cast)
    .any(|test| {
      test
        .value()
        .and_then(|value| identifier_reference(value.syntax()))
        .is_some_and(|token| token.text() == "builtins")
        && test
          .path()
          .and_then(|path| path.components().next())
          .and_then(AttributeComponent::static_name)
          .is_some_and(|tested| tested == name)
    })
}
