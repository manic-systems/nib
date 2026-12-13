use nib_analysis::{callee::global_name, scope::Resolution};

use super::prelude::*;

define_rule! {
  DEPRECATED_URL_LITERAL {
    name: "deprecated-url-literal",
    summary: "Unquoted URL",
    category: Deprecated,
    check: ast(Literal => deprecated_url_literal),
  }
}

define_rule! {
  DEPRECATED_TO_PATH {
    name: "deprecated-to-path",
    summary: "Deprecated `builtins.toPath`",
    category: Deprecated,
    origin: "statix W17",
    check: nodes(Literal, Select => deprecated_to_path),
  }
}

define_rule! {
  LEGACY_LET {
    name: "legacy-let",
    summary: "Legacy `let { ... }` syntax",
    category: Deprecated,
    origin: "statix W05",
    check: ast(LegacyLet => legacy_let),
  }
}

define_rule! {
  OR_AS_IDENTIFIER {
    name: "or-as-identifier",
    summary: "Unquoted `or` attribute",
    category: Deprecated,
    origin: "nixd",
    check: ast(AttributePath => or_as_identifier),
  }
}

fn deprecated_url_literal<'a>(context: &mut Context<'a>, literal: Literal<'a, 'a>) {
  let Some(token) = literal.token() else {
    return;
  };
  if token.kind() != SyntaxKind::Uri {
    return;
  }
  // URL literals cannot contain `"`, `\` or `${`, so quoting needs no
  // escapes.
  let quoted = format!("\"{}\"", token.text());
  context
    .report(token.range(), "URL literals are deprecated")
    .tag(Tag::Deprecated)
    .fix(Fix::safe("Quote URL", vec![TextEdit::replace(
      token.range(),
      quoted,
    )]));
}

fn deprecated_to_path<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let range = match Expression::cast(node) {
    Some(Expression::Literal(_)) => bare_to_path(context, node),
    Some(Expression::Select(select)) => builtins_to_path(context, select),
    _ => None,
  };
  if let Some(range) = range {
    context
      .report(range, "`toPath` is deprecated")
      .tag(Tag::Deprecated);
  }
}

fn bare_to_path<'a>(context: &Context<'a>, node: Node<'a, 'a>) -> Option<TextRange> {
  let token = identifier_reference(node)?;
  if token.text() != "toPath" {
    return None;
  }
  let reference = context.scopes().reference_by_element(node.id())?;
  let is_builtin = match &reference.resolution {
    Resolution::Global => true,
    Resolution::With(withs) => {
      // Any other namespace may define its own `toPath`.
      withs.iter().all(|with| {
        let namespace = context.scopes().with_scope(*with).namespace;
        &context.text()[namespace.start().as_usize()..namespace.end().as_usize()] == "builtins"
      })
    },
    Resolution::Definition(_) | Resolution::Unresolved => false,
  };
  is_builtin.then(|| token.range())
}

fn builtins_to_path<'a>(context: &Context<'a>, select: Select<'a, 'a>) -> Option<TextRange> {
  let value = select.value()?.syntax();
  if Literal::cast(value).is_none() || global_name(context.scopes(), value)? != "builtins" {
    return None;
  }
  let first = select.path()?.components().next()?;
  if first.static_name()? != "toPath" || matches!(first, AttributeComponent::Interpolation(_)) {
    return None;
  }
  Some(TextRange::new(
    trimmed_range(value).start(),
    component_range(first).end(),
  ))
}

fn legacy_let<'a>(context: &mut Context<'a>, legacy: LegacyLet<'a, 'a>) {
  let node = legacy.syntax();
  let Some(let_token) = node.token(SyntaxKind::LetKeyword) else {
    return;
  };
  let has_body = legacy.entries().any(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return false;
    };
    binding
      .path()
      .and_then(single_name)
      .is_some_and(|(name, _)| name == "body")
  });
  let fix = has_body
    .then(|| legacy_let_edits(node))
    .flatten()
    .map(|edits| Fix::safe("Use `let ... in body`", edits));
  context
    .report(let_token.range(), "replace legacy `let` with `let ... in`")
    .tag(Tag::Deprecated)
    .maybe_fix(fix);
}

fn legacy_let_edits(node: Node<'_, '_>) -> Option<Vec<TextEdit>> {
  let let_token = node.token(SyntaxKind::LetKeyword)?;
  let open = node.token(SyntaxKind::LeftBrace)?;
  let close = node.token(SyntaxKind::RightBrace)?;
  // Anything but whitespace between `let` and `{` is a comment to keep.
  let mut between = let_token.next_token();
  while let Some(token) = between
    && token != open
  {
    if token.kind() != SyntaxKind::Whitespace {
      return None;
    }
    between = token.next_token();
  }
  // `let { .. }` is an atom while `let .. in ..` extends as far as it can,
  // so it needs parentheses wherever something may follow or precede it.
  let wrap = node.parent().is_some_and(|parent| {
    matches!(
      parent.kind(),
      SyntaxKind::Apply
        | SyntaxKind::Select
        | SyntaxKind::List
        | SyntaxKind::BinaryOperation
        | SyntaxKind::UnaryOperation
        | SyntaxKind::HasAttribute
    )
  });
  let mut edits = vec![
    TextEdit::delete(TextRange::new(let_token.range().end(), open.range().end())),
    TextEdit::replace(close.range(), if wrap { "in body)" } else { "in body" }),
  ];
  if wrap {
    edits.push(TextEdit::insert(let_token.range().start(), "("));
  }
  Some(edits)
}

fn or_as_identifier<'a>(context: &mut Context<'a>, path: AttributePath<'a, 'a>) {
  for component in path.components() {
    let AttributeComponent::Identifier(token) = component else {
      continue;
    };
    if token.kind() != SyntaxKind::OrKeyword {
      continue;
    }
    context
      .report(token.range(), "quote `or` as an attribute name")
      .tag(Tag::Deprecated)
      .fix(Fix::safe("Quote `or`", vec![TextEdit::replace(
        token.range(),
        "\"or\"",
      )]));
  }
}
