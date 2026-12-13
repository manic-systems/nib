use super::{
  prelude::*,
  support::{comment_in, first_name, keep_part, next_significant, tokens_in},
};
use crate::edit::needs_parentheses;

define_rule! {
  EMPTY_LET {
    name: "empty-let",
    summary: "Empty `let`",
    category: Style,
    origin: "statix W02",
    check: ast(LetIn => empty_let),
  }
}

define_rule! {
  EMPTY_INHERIT {
    name: "empty-inherit",
    summary: "Empty `inherit`",
    category: Style,
    origin: "statix W14",
    check: ast(Inherit => empty_inherit),
  }
}

define_rule! {
  EMPTY_LIST_CONCAT {
    name: "empty-list-concat",
    summary: "Concatenation with `[]`",
    category: Style,
    origin: "statix W23",
    check: ast(BinaryOperation => empty_list_concat),
  }
}

define_rule! {
  EMPTY_PATTERN {
    name: "empty-pattern",
    summary: "Empty parameter pattern",
    category: Style,
    default: Off(Warning),
    origin: "statix W10",
    check: ast(Lambda => empty_pattern),
  }
}

// These keys suggest a NixOS module.
const MODULE_KEYS: [&str; 3] = ["imports", "options", "config"];

fn has_error(node: Node<'_, '_>) -> bool {
  node
    .child_nodes()
    .any(|child| child.kind() == SyntaxKind::ErrorNode)
}

fn empty_let<'a>(context: &mut Context<'a>, let_in: LetIn<'a, 'a>) {
  if let_in.entries().next().is_some() || has_error(let_in.syntax()) {
    return;
  }
  let (Some(keyword), Some(in_keyword), Some(body)) =
    (let_in.let_token(), let_in.in_token(), let_in.body())
  else {
    return;
  };
  let range = keyword.range().cover(in_keyword.range());
  let parsed = context.parsed();
  // Whitespace up to the body goes too; a comment after `in` stays.
  let end = tokens_in(
    parsed,
    TextRange::new(in_keyword.range().end(), body.syntax().range().end()),
  )
  .find(|token| token.kind() != SyntaxKind::Whitespace)
  .map_or_else(|| in_keyword.range().end(), |token| token.range().start());
  let fix = (!comment_in(parsed, range) && next_significant(in_keyword).is_some()).then(|| {
    Fix::safe("Remove empty `let`", vec![TextEdit::delete(
      TextRange::new(range.start(), end),
    )])
  });
  context
    .report(range, "empty `let`")
    .tag(Tag::Unnecessary)
    .maybe_fix(fix);
}

fn empty_inherit<'a>(context: &mut Context<'a>, inherit: Inherit<'a, 'a>) {
  let node = inherit.syntax();
  if inherit.attributes().next().is_some() || inherit.semicolon_token().is_none() || has_error(node)
  {
    return;
  }
  let range = trimmed_range(node);
  let fix = (!comment_in(context.parsed(), range)).then(|| {
    Fix::safe("Remove empty `inherit`", vec![remove_entry(
      context.text(),
      Element::Node(node),
    )])
  });
  context
    .report(range, "empty `inherit`")
    .tag(Tag::Unnecessary)
    .maybe_fix(fix);
}

fn empty_list_concat<'a>(context: &mut Context<'a>, binary: BinaryOperation<'a, 'a>) {
  if binary.operator() != Some(BinaryOperator::Concatenate) {
    return;
  }
  let (Some(left), Some(right)) = (binary.left(), binary.right()) else {
    return;
  };
  let node = binary.syntax();
  let (left, right) = (left.syntax(), right.syntax());
  let kept = if is_empty_list(left) {
    right
  } else if is_empty_list(right) {
    left
  } else {
    return;
  };
  let wrap = node
    .parent()
    .is_some_and(|parent| needs_parentheses(kept, parent, node));
  let fix =
    keep_part(node, kept, "", false, wrap).map(|edits| Fix::safe("Remove empty list", edits));
  context
    .report(trimmed_range(node), "redundant concatenation with `[]`")
    .maybe_fix(fix);
}

// Comments inside an empty list prevent the fix only.
fn is_empty_list(node: Node<'_, '_>) -> bool {
  matches!(
    Expression::cast(node),
    Some(Expression::List(list)) if list.items().next().is_none()
  )
}

fn empty_pattern<'a>(context: &mut Context<'a>, lambda: Lambda<'a, 'a>) {
  let Some(pattern) = lambda.parameter_pattern() else {
    return;
  };
  if lambda.at_token().is_some() || pattern.parameters().next().is_some() || !pattern.has_ellipsis()
  {
    return;
  }
  if lambda.body().is_some_and(looks_like_module) {
    return;
  }
  let pattern = pattern.syntax();
  // `_` would shadow any `_` the body uses.
  let uses_underscore = context
    .scopes()
    .references_named_in("_", trimmed_range(lambda.syntax()))
    .next()
    .is_some();
  let fix = (!has_comment(pattern) && !uses_underscore)
    .then(|| Fix::unsafe_("Replace pattern with `_`", vec![replace_node(pattern, "_")]));
  context
    .report(trimmed_range(pattern), "use `_` for an empty pattern")
    .maybe_fix(fix);
}

fn looks_like_module(body: Expression<'_, '_>) -> bool {
  let Expression::AttributeSet(set) = body else {
    return false;
  };
  set.entries().any(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return false;
    };
    first_name(binding).is_some_and(|name| MODULE_KEYS.contains(&&*name))
  })
}
