use std::iter;

use nib_analysis::{Type, resolve::unparenthesise};

use super::prelude::*;

define_rule! {
  // Adjacent list items stay separate even when the first is a function.
  LIST_APPLICATION {
    name: "list-application",
    summary: "Possible unparenthesised call in a list",
    category: Correctness,
    check: ast(List => check),
  }
}

// Each element of these lists is an overlay or module, so in
// `[ a.overlays.default (final: prev: { }) ]` the lambda is its own element.
const FUNCTION_LISTS: &[&str] = &["overlays", "modules", "imports", "sharedModules"];

fn check<'a>(context: &mut Context<'a>, list: List<'a, 'a>) {
  let key = iter::successors(list.syntax().parent(), |node| node.parent())
    .find(|node| {
      node.kind() != SyntaxKind::Parenthesized
        && !BinaryOperation::cast(*node)
          .is_some_and(|binary| binary.operator() == Some(BinaryOperator::Concatenate))
    })
    .and_then(Binding::cast)
    .and_then(|binding| binding.path()?.components().last()?.static_name());
  if key.is_some_and(|name| FUNCTION_LISTS.contains(&&*name)) {
    return;
  }

  let items = list.items().collect::<Vec<_>>();
  let types = items
    .iter()
    .map(|item| context.type_of(item.syntax()))
    .collect::<Vec<_>>();
  if types.iter().all(is_function) {
    return;
  }
  let mut previous_end = None;
  for (index, pair) in items.windows(2).enumerate() {
    let &[function, argument] = pair else {
      continue;
    };
    let (function_type, argument_type) = (&types[index], &types[index + 1]);
    let lambda_argument = is_parenthesized_lambda(argument)
      && !is_parenthesized_lambda(function)
      && may_be_function(function_type);
    let bound_function = identifier_reference(function.syntax()).is_some()
      && is_function(function_type)
      && !is_function(argument_type);
    if lambda_argument == bound_function {
      continue;
    }
    let start = trimmed_range(function.syntax());
    let end = trimmed_range(argument.syntax());
    // A pair sharing an element with the previous one would nest the two
    // fixes into nonsense; it gets its fix in a later round.
    let overlaps = previous_end == Some(start.end());
    let diagnostic = context.report(
      start.cover(end),
      "parenthesize the call to keep it in one list item",
    );
    if !overlaps {
      diagnostic.fix(Fix::unsafe_("Parenthesize call", vec![
        TextEdit::insert(start.start(), "("),
        TextEdit::insert(end.end(), ")"),
      ]));
      previous_end = Some(end.end());
    }
  }
}

const fn is_function(ty: &Type) -> bool {
  matches!(ty, Type::Function(_))
}

fn may_be_function(ty: &Type) -> bool {
  ty.members()
    .iter()
    .any(|member| matches!(member, Type::Unknown | Type::Function(_)))
}

fn is_parenthesized_lambda(expression: Expression<'_, '_>) -> bool {
  matches!(
    Expression::cast(unparenthesise(expression.syntax())),
    Some(Expression::Lambda(_))
  )
}
