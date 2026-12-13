use super::{
  prelude::*,
  support::{is_atomic, lib_function},
};

define_rule! {
  MANUAL_OPTIONALS {
    name: "manual-optionals",
    summary: "Conditional list suited to `lib.optionals`",
    category: Style,
    check: ast(IfThenElse => manual_optionals),
  }
}

define_rule! {
  MANUAL_OPTIONAL_ATTRS {
    name: "manual-optional-attrs",
    summary: "Conditional set suited to `lib.optionalAttrs`",
    category: Style,
    check: ast(IfThenElse => manual_optional_attrs),
  }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Shape {
  List,
  Set,
}

fn manual_optionals<'a>(context: &mut Context<'a>, conditional: IfThenElse<'a, 'a>) {
  check(context, conditional, Shape::List);
}

fn manual_optional_attrs<'a>(context: &mut Context<'a>, conditional: IfThenElse<'a, 'a>) {
  check(context, conditional, Shape::Set);
}

fn check<'a>(context: &mut Context<'a>, conditional: IfThenElse<'a, 'a>, shape: Shape) {
  let node = conditional.syntax();
  let (Some(condition), Some(then_branch), Some(else_branch)) = (
    conditional.condition(),
    conditional.then_branch(),
    conditional.else_branch(),
  ) else {
    return;
  };
  let (then_empty, else_empty) = (is_empty(then_branch, shape), is_empty(else_branch, shape));
  let (full, negate) = match (then_empty, else_empty) {
    (false, true) if is_full(then_branch, shape) => (then_branch, false),
    (true, false) if is_full(else_branch, shape) => (else_branch, true),
    _ => return,
  };
  let function = match shape {
    Shape::List => "optionals",
    Shape::Set => "optionalAttrs",
  };
  let Some(callee) = lib_function(context, node, function) else {
    return;
  };
  let message = if negate {
    format!("use `{callee}` with the opposite condition")
  } else {
    format!("use `{callee}`")
  };
  let fix = fix_edits(node, condition.syntax(), full.syntax(), &callee, negate)
    .map(|edits| Fix::unsafe_(format!("Use `{callee}`"), edits));
  context.report(trimmed_range(node), message).maybe_fix(fix);
}

fn is_empty(branch: Expression<'_, '_>, shape: Shape) -> bool {
  match (shape, branch) {
    (Shape::List, Expression::List(list)) => list.items().next().is_none(),
    (Shape::Set, Expression::AttributeSet(set)) => set.entries().next().is_none(),
    _ => false,
  }
}

const fn is_full(branch: Expression<'_, '_>, shape: Shape) -> bool {
  matches!(
    (shape, branch),
    (Shape::List, Expression::List(_)) | (Shape::Set, Expression::AttributeSet(_))
  )
}

// The condition and retained branch keep their comments. A comment
// anywhere else, even in the empty branch, would be lost.
fn fix_edits(
  node: Node<'_, '_>,
  condition: Node<'_, '_>,
  full: Node<'_, '_>,
  callee: &str,
  negate: bool,
) -> Option<Vec<TextEdit>> {
  let outer = trimmed_range(node);
  let full_range = trimmed_range(full);
  // `!(!c)` is `c`: keep only the operand of a negated condition.
  let (kept, double_negation) = match UnaryOperation::cast(condition) {
    Some(unary) if negate && unary.operator() == Some(UnaryOperator::Not) => {
      (unary.operand()?.syntax(), true)
    },
    _ => (condition, false),
  };
  let kept_range = trimmed_range(kept);
  if has_comment_outside(node, &[kept_range, full_range]) {
    return None;
  }
  let (open, close) = match (negate, double_negation) {
    (false, _) | (true, true) => {
      if is_atomic(kept) {
        (String::new(), String::new())
      } else {
        ("(".to_owned(), ")".to_owned())
      }
    },
    (true, false) => {
      // `!` binds tighter than anything but application, selection and
      // atoms, so other conditions need their own parentheses inside.
      if is_atomic(kept) || is_application(kept) {
        ("(!".to_owned(), ")".to_owned())
      } else {
        ("(!(".to_owned(), "))".to_owned())
      }
    },
  };
  let between = |from: TextRange, to: TextRange| TextRange::new(from.end(), to.start());
  Some(vec![
    TextEdit::replace(
      TextRange::new(outer.start(), kept_range.start()),
      format!("{callee} {open}"),
    ),
    TextEdit::replace(between(kept_range, full_range), format!("{close} ")),
    TextEdit::delete(TextRange::new(full_range.end(), outer.end())),
  ])
}

fn is_application(node: Node<'_, '_>) -> bool {
  node.kind() == SyntaxKind::Apply
}
