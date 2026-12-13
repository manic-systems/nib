use nib_analysis::resolve::unparenthesise;

use super::prelude::*;

define_rule! {
  USELESS_HAS_ATTR {
    name: "useless-has-attr",
    summary: "Attribute test replaceable with `or`",
    category: Style,
    origin: "statix W19",
    check: ast(IfThenElse => check),
  }
}

fn check<'a>(context: &mut Context<'a>, if_then_else: IfThenElse<'a, 'a>) {
  let node = if_then_else.syntax();
  let (Some(condition), Some(then_branch), Some(else_branch)) = (
    if_then_else.condition(),
    if_then_else.then_branch(),
    if_then_else.else_branch(),
  ) else {
    return;
  };
  let Some(Expression::HasAttribute(test)) = Expression::cast(unparenthesise(condition.syntax()))
  else {
    return;
  };
  let Some(Expression::Select(select)) = Expression::cast(unparenthesise(then_branch.syntax()))
  else {
    return;
  };
  let (Some(tested), Some(tested_path)) = (test.value(), test.path()) else {
    return;
  };
  if select.or_token().is_some() || !is_static_chain(tested) || !is_static_path(tested_path) {
    return;
  }
  let mut expected = significant_tokens(tested.syntax());
  expected.push(".");
  expected.extend(significant_tokens(tested_path.syntax()));
  if expected != significant_tokens(select.syntax()) {
    return;
  }
  let source = context.text();
  let selected = trimmed_text(source, select.syntax());
  let default = trimmed_text(source, else_branch.syntax());
  // The default of `or` is parsed as a selection, so `x.a or 1 + 2` would
  // be `(x.a or 1) + 2`.
  let default = if binds_as_selection(else_branch) {
    default.to_owned()
  } else {
    format!("({default})")
  };
  let replacement = format!("{selected} or {default}");
  // `if` only appears where any expression may, but stay correct should a
  // caller ever select from it directly.
  let replacement = if node.parent().is_some_and(|parent| {
    parent.kind() == SyntaxKind::Select && parent.child_nodes().next() == Some(node)
  }) {
    format!("({replacement})")
  } else {
    replacement
  };
  let fix = (!has_comment(node)).then(|| {
    Fix::safe(format!("Replace with `{selected} or ...`"), vec![
      replace_node(node, replacement),
    ])
  });
  context
    .report(trimmed_range(node), format!("use `{selected} or ...`"))
    .maybe_fix(fix);
}

// The rewrite reads the subject once instead of twice. Restrict it
// to variables and plain selections.
fn is_static_chain(expression: Expression<'_, '_>) -> bool {
  match expression {
    Expression::Literal(_) => identifier_reference(expression.syntax()).is_some(),
    Expression::Select(select) => {
      select.or_token().is_none()
        && select.value().is_some_and(is_static_chain)
        && select.path().is_some_and(is_static_path)
    },
    _ => false,
  }
}

fn is_static_path(path: AttributePath<'_, '_>) -> bool {
  path.components().all(|component| {
    match component {
      AttributeComponent::Identifier(token) => token.kind() == SyntaxKind::Identifier,
      AttributeComponent::String(_) => component.static_name().is_some(),
      AttributeComponent::Interpolation(_) => false,
    }
  })
}

fn significant_tokens<'src>(node: Node<'_, 'src>) -> Vec<&'src str> {
  node
    .descendants()
    .filter_map(Element::as_token)
    .filter(|token| !token.kind().is_trivia())
    .map(TokenNode::text)
    .collect()
}

const fn binds_as_selection(expression: Expression<'_, '_>) -> bool {
  matches!(
    expression,
    Expression::Literal(_)
      | Expression::String(_)
      | Expression::Path(_)
      | Expression::Parenthesized(_)
      | Expression::List(_)
      | Expression::AttributeSet(_)
      | Expression::Select(_)
  )
}
