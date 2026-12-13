use super::prelude::*;
use crate::edit::line_start;

define_rule! {
  USELESS_PARENS {
    name: "useless-parens",
    summary: "Unnecessary parentheses",
    category: Style,
    origin: "statix W08",
    check: nodes(Parenthesized => check),
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some((open, close)) = useless(node) else {
    return;
  };
  let source = context.text();
  let fix = keeps_comments(source, open)
    .then(|| Fix::safe("Remove parentheses", removal(source, open, close)));
  context
    .report(trimmed_range(node), "unnecessary parentheses")
    .maybe_fix(fix);
}

fn useless<'doc, 'src>(
  node: Node<'doc, 'src>,
) -> Option<(TokenNode<'doc, 'src>, TokenNode<'doc, 'src>)> {
  let inner = Parenthesized::cast(node)?.expression()?.syntax();
  let open = node.token(SyntaxKind::LeftParen)?;
  let close = node.token(SyntaxKind::RightParen)?;
  let parent = node.parent()?;
  (takes_any_expression(parent, node) || is_removable_atom(inner, parent, node))
    .then_some((open, close))
}

fn removed(source: &str, node: Node<'_, '_>) -> bool {
  useless(node).is_some_and(|(open, _)| keeps_comments(source, open))
}

fn takes_any_expression(parent: Node<'_, '_>, slot: Node<'_, '_>) -> bool {
  match parent.kind() {
    // Each of these positions is parsed by the parser's top-level
    // expression rule, which accepts functions, `let`, `with`, `if` and
    // every operator; `assert` conditions and `with` namespaces too.
    SyntaxKind::Root
    | SyntaxKind::Parenthesized
    | SyntaxKind::Interpolation
    | SyntaxKind::IfThenElse
    | SyntaxKind::Inherit
    | SyntaxKind::Parameter
    | SyntaxKind::Assert
    | SyntaxKind::With => true,
    // A binding's value, not a dynamic key, and the bodies of `let` and
    // functions, which come last.
    SyntaxKind::Binding | SyntaxKind::LetIn | SyntaxKind::Lambda => {
      last_child(parent) == Some(slot)
    },
    _ => false,
  }
}

fn last_child<'doc, 'src>(node: Node<'doc, 'src>) -> Option<Node<'doc, 'src>> {
  node.child_nodes().last()
}

fn is_removable_atom(inner: Node<'_, '_>, parent: Node<'_, '_>, slot: Node<'_, '_>) -> bool {
  let Some(expression) = Expression::cast(inner) else {
    return false;
  };
  // Doubled parentheses are not an atom here: the inner pair is reported as
  // sitting inside parentheses, and removing both pairs at once could leave
  // `f (g x)` as `f g x`.
  let atom = match expression {
    Expression::Literal(_)
    | Expression::String(_)
    | Expression::Path(_)
    | Expression::List(_)
    | Expression::AttributeSet(_) => true,
    // `f (s.a or d)` would parse the same without parentheses, but reads as
    // if `d` were a second argument.
    Expression::Select(select) => select.or_token().is_none(),
    _ => false,
  };
  if !atom {
    return false;
  }
  let is_subject = parent.child_nodes().next() == Some(slot);
  match parent.kind() {
    SyntaxKind::Select if is_subject => {
      // `(1).a` and `(./p).a` would lex as a float and a longer path, and
      // `a.b.c or d` falls back to `d` when `a.b` is missing while
      // `(a.b).c or d` fails.
      let lexes_apart = match expression {
        Expression::Literal(literal) => {
          !matches!(
            literal.kind(),
            Some(SyntaxKind::Integer | SyntaxKind::Float | SyntaxKind::Path | SyntaxKind::Uri)
          )
        },
        Expression::Path(_) => false,
        _ => true,
      };
      let outer_has_default =
        Select::cast(parent).is_some_and(|select| select.or_token().is_some());
      let inner_is_select = matches!(expression, Expression::Select(_));
      lexes_apart && !(inner_is_select && outer_has_default)
    },
    // An attribute path component, such as `${(x)}`, is an interpolation;
    // other children of these are operands, list elements and arguments,
    // where atoms bind tightest anyway.
    SyntaxKind::Select
    | SyntaxKind::HasAttribute
    | SyntaxKind::Apply
    | SyntaxKind::List
    | SyntaxKind::UnaryOperation
    | SyntaxKind::BinaryOperation => true,
    _ => false,
  }
}

// Removing the opening parenthesis in `f ( # about x` would attach
// the comment to `f`.
fn keeps_comments(source: &str, open: TokenNode<'_, '_>) -> bool {
  let start = open.range().start().as_usize();
  let code_before = !source[line_start(source, start)..start].trim().is_empty();
  let comment_follows = open.next_token().is_some_and(|token| {
    let token = if token.kind() == SyntaxKind::Whitespace && !token.text().contains('\n') {
      token.next_token()
    } else {
      Some(token)
    };
    token.is_some_and(|token| token.kind() == SyntaxKind::LineComment)
  });
  !(code_before && comment_follows)
}

fn removal(source: &str, open: TokenNode<'_, '_>, close: TokenNode<'_, '_>) -> Vec<TextEdit> {
  vec![
    TextEdit::replace(open.range(), separator(source, open)),
    TextEdit::replace(close.range(), separator(source, close)),
  ]
}

// Keep a separator where tokens would run together, as in `f(x)` or `x:(y)`.
fn separator(source: &str, token: TokenNode<'_, '_>) -> &'static str {
  let open_side = token.kind() == SyntaxKind::LeftParen;
  // Outward, look past adjacent parentheses this rule removes in the same
  // round; one that stays separates anyway.
  let mut outer = token;
  loop {
    let neighbour = if open_side {
      outer.prev_token()
    } else {
      outer.next_token()
    };
    let Some(neighbour) = neighbour
      .filter(|neighbour| neighbour.kind() == outer.kind() && removed(source, neighbour.parent()))
    else {
      break;
    };
    outer = neighbour;
  }
  let neighbour_stays = if open_side {
    outer.prev_token()
  } else {
    outer.next_token()
  }
  .is_some_and(|neighbour| neighbour.kind() == token.kind());
  if neighbour_stays {
    return "";
  }
  let before = if open_side {
    source[..outer.range().start().as_usize()]
      .chars()
      .next_back()
  } else {
    source[..token.range().start().as_usize()]
      .chars()
      .next_back()
  };
  let after = if open_side {
    source[token.range().end().as_usize()..].chars().next()
  } else {
    source[outer.range().end().as_usize()..].chars().next()
  };
  let unary_minus = open_side
    && before == Some('-')
    && outer
      .parent()
      .parent()
      .is_some_and(|parent| parent.kind() == SyntaxKind::UnaryOperation);
  let joins = if open_side {
    before.is_none_or(char::is_whitespace)
      || matches!(before, Some('[' | '{' | ';' | '=' | ',' | '!'))
      || unary_minus
      || after.is_none_or(char::is_whitespace)
  } else {
    after.is_none_or(char::is_whitespace)
      || matches!(after, Some(']' | '}' | ';' | ',' | '.'))
      || before.is_none_or(char::is_whitespace)
  };
  if joins { "" } else { " " }
}
