use nib_analysis::{callee::global_name, types::Type};

use super::{prelude::*, support::keep_part};
use crate::edit::{needs_negation_parentheses, needs_parentheses};

define_rule! {
  BOOL_COMPARISON {
    name: "bool-comparison",
    summary: "Redundant boolean comparison",
    category: Style,
    default: Off(Warning),
    origin: "statix W01",
    check: ast(BinaryOperation => bool_comparison),
  }
}

define_rule! {
  BOOL_SIMPLIFICATION {
    name: "bool-simplification",
    summary: "Negated comparison",
    category: Style,
    origin: "statix W18",
    check: ast(UnaryOperation => bool_simplification),
  }
}

fn bool_comparison<'a>(context: &mut Context<'a>, binary: BinaryOperation<'a, 'a>) {
  let equal = match binary.operator() {
    Some(BinaryOperator::Equal) => true,
    Some(BinaryOperator::NotEqual) => false,
    _ => return,
  };
  let (Some(left), Some(right)) = (binary.left(), binary.right()) else {
    return;
  };
  let node = binary.syntax();
  let (left, right) = (left.syntax(), right.syntax());
  let (literal, other) = if let Some(value) = bool_literal(context, right) {
    (value, left)
  } else if let Some(value) = bool_literal(context, left) {
    (value, right)
  } else {
    return;
  };
  // The comparison also accepts other values, such as `null`, so it is only
  // redundant for a known boolean.
  if context.type_of(other) != Type::Bool {
    return;
  }
  // `x == true` and `x != false` are `x`; the other two are `!x`.
  let positive = equal == literal;
  let (message, title, prefix) = if positive {
    ("redundant boolean comparison", "Remove comparison", "")
  } else {
    ("use `!` for negation", "Use `!`", "!")
  };
  let wrap_keep = !positive && needs_negation_parentheses(other);
  let wrap_outer = positive
    && node
      .parent()
      .is_some_and(|parent| needs_parentheses(other, parent, node));
  let fix =
    keep_part(node, other, prefix, wrap_keep, wrap_outer).map(|edits| Fix::safe(title, edits));
  context.report(trimmed_range(node), message).maybe_fix(fix);
}

// A local binding can shadow either boolean.
fn bool_literal<'a>(context: &Context<'a>, node: Node<'a, 'a>) -> Option<bool> {
  match global_name(context.scopes(), node)? {
    "true" => Some(true),
    "false" => Some(false),
    _ => None,
  }
}

fn bool_simplification<'a>(context: &mut Context<'a>, unary: UnaryOperation<'a, 'a>) {
  if unary.operator() != Some(UnaryOperator::Not) {
    return;
  }
  let Some(Expression::Parenthesized(parenthesized)) = unary.operand() else {
    return;
  };
  let Some(Expression::Binary(inner)) = parenthesized.expression() else {
    return;
  };
  let (from, to) = match inner.operator() {
    Some(BinaryOperator::Equal) => ("==", "!="),
    Some(BinaryOperator::NotEqual) => ("!=", "=="),
    _ => return,
  };
  let node = unary.syntax();
  let fix = negation_edits(node, inner, to).map(|edits| Fix::safe(format!("Use `{to}`"), edits));
  context
    .report(
      trimmed_range(node),
      format!("use `{to}` instead of negating `{from}`"),
    )
    .maybe_fix(fix);
}

fn negation_edits(
  unary: Node<'_, '_>,
  inner: BinaryOperation<'_, '_>,
  operator: &str,
) -> Option<Vec<TextEdit>> {
  let inner_node = inner.syntax();
  let inner_range = trimmed_range(inner_node);
  let operator_token = inner_node
    .children()
    .filter_map(Element::as_token)
    .find(|token| matches!(token.kind(), SyntaxKind::Equal | SyntaxKind::NotEqual))?;
  // Comments around the comparison would go with the `!` and parentheses;
  // the ones inside the comparison stay.
  if has_comment_outside(unary, &[inner_range]) {
    return None;
  }
  let outer = trimmed_range(unary);
  let mut edits = vec![TextEdit::replace(operator_token.range(), operator)];
  // `a != b == c` does not parse, so the parentheses stay where the
  // surroundings bind tighter than the comparison.
  if needs_parentheses(inner_node, unary.parent()?, unary) {
    let parenthesized = trimmed_range(unary.child_nodes().next()?);
    edits.push(TextEdit::delete(TextRange::new(
      outer.start(),
      parenthesized.start(),
    )));
  } else {
    edits.push(TextEdit::delete(TextRange::new(
      outer.start(),
      inner_range.start(),
    )));
    edits.push(TextEdit::delete(TextRange::new(
      inner_range.end(),
      outer.end(),
    )));
  }
  Some(edits)
}
