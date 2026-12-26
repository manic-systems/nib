//! Syntax queries over nixon trees.
//!
//! Node ranges include leading trivia. Use [`trimmed_range`] for edits
//! and diagnostics, or [`trim_range`] for ranges without a node.

use nixon::{
  Element,
  Node,
  SyntaxKind,
  TextRange,
  TextSize,
  TokenNode,
  ast::{
    AstNode as _,
    AttributeComponent,
    AttributePath,
    AttributeSet,
    Binding,
    Expression,
    Inherit,
    Literal,
    StringExpression,
  },
};

use crate::{Parsed, resolve::unparenthesise};

/// Checks for `rec` before the opening brace of `set`.
#[must_use]
pub fn is_recursive_set(set: AttributeSet<'_, '_>) -> bool {
  set
    .syntax()
    .children()
    .filter_map(Element::as_token)
    .take_while(|token| token.kind() != SyntaxKind::LeftBrace)
    .any(|token| token.kind() == SyntaxKind::RecKeyword)
}

/// Returns the first non-trivia token below `node`.
#[must_use]
pub fn first_significant_token<'doc, 'src>(
  node: Node<'doc, 'src>,
) -> Option<TokenNode<'doc, 'src>> {
  node
    .descendants()
    .filter_map(Element::as_token)
    .find(|token| !token.kind().is_trivia())
}

/// Returns the last non-trivia token below `node`.
#[must_use]
pub fn last_significant_token<'doc, 'src>(node: Node<'doc, 'src>) -> Option<TokenNode<'doc, 'src>> {
  node
    .descendants()
    .rev()
    .filter_map(Element::as_token)
    .find(|token| !token.kind().is_trivia())
}

/// Returns `node`'s range from its first to its last non-trivia token.
///
/// A node without significant tokens yields an empty range at its end.
#[must_use]
pub fn trimmed_range(node: Node<'_, '_>) -> TextRange {
  match (first_significant_token(node), last_significant_token(node)) {
    (Some(first), Some(last)) => TextRange::new(first.range().start(), last.range().end()),
    _ => TextRange::new(node.range().end(), node.range().end()),
  }
}

/// Returns the trimmed range of a node, or a token's own range.
#[must_use]
pub fn element_trimmed_range(element: Element<'_, '_>) -> TextRange {
  match element {
    Element::Node(node) => trimmed_range(node),
    Element::Token(token) => token.range(),
  }
}

/// Returns the token or node of an attribute path component.
#[must_use]
pub fn component_element<'doc, 'src>(
  component: AttributeComponent<'doc, 'src>,
) -> Element<'doc, 'src> {
  match component {
    AttributeComponent::Identifier(token) => Element::Token(token),
    AttributeComponent::String(string) => Element::Node(string.syntax()),
    AttributeComponent::Interpolation(interpolation) => Element::Node(interpolation.syntax()),
  }
}

/// Returns the trimmed range of an attribute path component.
#[must_use]
pub fn component_range(component: AttributeComponent<'_, '_>) -> TextRange {
  element_trimmed_range(component_element(component))
}

/// Returns an attribute path component as written in Nix, or its trimmed
/// source text (which may span lines) when dynamic.
#[must_use]
pub fn component_name(component: AttributeComponent<'_, '_>) -> String {
  component.static_name().map_or_else(
    || {
      match component_element(component) {
        Element::Token(token) => token.text().to_owned(),
        Element::Node(node) => node.text().trim().to_owned(),
      }
    },
    |name| attribute_text(&name),
  )
}

/// Returns whether `kind` is a comment.
#[must_use]
pub const fn is_comment(kind: SyntaxKind) -> bool {
  matches!(
    kind,
    SyntaxKind::LineComment | SyntaxKind::BlockComment | SyntaxKind::DocComment
  )
}

/// Checks for comments inside the trimmed node but outside all `keeps`.
/// Leading trivia belongs to the preceding syntax.
#[must_use]
pub fn has_comment_outside(node: Node<'_, '_>, keeps: &[TextRange]) -> bool {
  let outer = trimmed_range(node);
  node
    .descendants()
    .filter_map(Element::as_token)
    .filter(|token| is_comment(token.kind()) && outer.contains_range(token.range()))
    .any(|token| !keeps.iter().any(|keep| keep.contains_range(token.range())))
}

/// Returns whether a comment lies inside the trimmed range of `node`.
#[must_use]
pub fn has_comment(node: Node<'_, '_>) -> bool {
  has_comment_outside(node, &[])
}

/// Returns the nearest non-trivia token before `token`.
#[must_use]
pub fn previous_significant<'doc, 'src>(
  token: TokenNode<'doc, 'src>,
) -> Option<TokenNode<'doc, 'src>> {
  std::iter::successors(token.prev_token(), |token| token.prev_token())
    .find(|token| !token.kind().is_trivia())
}

/// Comments contained in the given source range.
pub fn comments_in<'doc, 'src>(
  node: Node<'doc, 'src>,
  range: TextRange,
) -> impl Iterator<Item = TokenNode<'doc, 'src>> {
  node
    .descendants()
    .filter_map(Element::as_token)
    .filter(move |token| is_comment(token.kind()) && range.contains_range(token.range()))
}

/// Trims `range` to its significant tokens. Leaves it unchanged if none
/// are present.
#[must_use]
pub fn trim_range(parsed: &Parsed, range: TextRange) -> TextRange {
  if range.is_empty() {
    return range;
  }
  let mut token = parsed.token_at_offset(range.start()).right_biased();
  let mut significant: Option<(TextSize, TextSize)> = None;
  while let Some(current) = token {
    if current.range().start() >= range.end() {
      break;
    }
    if current.range().end() > range.start() && !current.kind().is_trivia() {
      let end = current.range().end();
      significant =
        Some(significant.map_or_else(|| (current.range().start(), end), |(start, _)| (start, end)));
    }
    token = current.next_token();
  }
  significant.map_or(range, |(start, end)| {
    TextRange::new(start.max(range.start()), end.min(range.end()))
  })
}

/// Returns the identifier token of a variable reference. Excludes bare
/// identifiers in attribute paths and `inherit` lists.
#[must_use]
pub fn identifier_reference<'doc, 'src>(node: Node<'doc, 'src>) -> Option<TokenNode<'doc, 'src>> {
  Literal::cast(node)?.identifier()
}

/// Returns the name `node` ends in: `x` for the identifier `x` and for
/// `a.b.x`.
#[must_use]
pub fn last_name(node: Node<'_, '_>) -> Option<String> {
  let expr = Expression::cast(node)?;
  if matches!(expr, Expression::Select(s) if s.default().is_some()) {
    return None;
  }
  function_name(expr)
}

/// Static last component, even when the selection has an `or` default.
#[must_use]
pub fn function_name(expr: Expression<'_, '_>) -> Option<String> {
  match expr {
    Expression::Literal(literal) => Some(literal.identifier()?.text().to_owned()),
    Expression::Select(select) => {
      Some(
        select
          .path()?
          .components()
          .last()?
          .static_name()?
          .into_owned(),
      )
    },
    _ => None,
  }
}

/// First component of a binding's attribute path.
#[must_use]
pub fn first_name<'src>(binding: Binding<'_, 'src>) -> Option<std::borrow::Cow<'src, str>> {
  binding.path()?.components().next()?.static_name()
}

/// Returns the static name and the component of an attribute path with
/// exactly one component, as in `name = value;`.
#[must_use]
pub fn single_name<'doc, 'src>(
  path: AttributePath<'doc, 'src>,
) -> Option<(std::borrow::Cow<'src, str>, AttributeComponent<'doc, 'src>)> {
  let mut components = path.components();
  let first = components.next()?;
  if components.next().is_some() {
    return None;
  }
  Some((first.static_name()?, first))
}

/// Iterates from `node` down to the value a module-shaped expression
/// yields: `node` and the bodies of the functions, `let`, `with` and
/// `assert` around that value, each without parentheses. The last item is
/// the value, or the last wrapper when its body is missing.
pub fn body_chain<'doc, 'src>(node: Node<'doc, 'src>) -> impl Iterator<Item = Node<'doc, 'src>> {
  std::iter::successors(Some(unparenthesise(node)), |node| {
    let body = match Expression::cast(*node)? {
      Expression::Lambda(lambda) => lambda.body(),
      Expression::LetIn(let_in) => let_in.body(),
      Expression::With(with) => with.body(),
      Expression::Assert(assert) => assert.body(),
      _ => None,
    };
    Some(unparenthesise(body?.syntax()))
  })
}

/// Returns the source expression of `inherit (source) ...;`.
///
/// `Inherit::source` mistakes a quoted first name for a source, so the
/// parenthesis decides here.
#[must_use]
pub fn inherit_source<'doc, 'src>(inherit: Inherit<'doc, 'src>) -> Option<Node<'doc, 'src>> {
  let mut children = inherit.syntax().children();
  children
    .by_ref()
    .find(|element| element.kind() == SyntaxKind::LeftParen)?;
  children.find_map(Element::as_node)
}

/// Returns how a token kind is named in messages, such as `` `;` `` or
/// `an identifier`.
#[must_use]
pub const fn describe_kind(kind: SyntaxKind) -> &'static str {
  match kind {
    SyntaxKind::Error => "an invalid token",
    SyntaxKind::Eof => "the end of the file",
    SyntaxKind::Whitespace => "whitespace",
    SyntaxKind::LineComment | SyntaxKind::BlockComment | SyntaxKind::DocComment => "a comment",
    SyntaxKind::Identifier => "an identifier",
    SyntaxKind::Integer => "an integer",
    SyntaxKind::Float => "a float",
    SyntaxKind::StringFragment => "string text",
    SyntaxKind::PathFragment => "path text",
    SyntaxKind::Path => "a path",
    SyntaxKind::SearchPath => "a search path",
    SyntaxKind::Uri => "a URL",
    SyntaxKind::IfKeyword => "`if`",
    SyntaxKind::ThenKeyword => "`then`",
    SyntaxKind::ElseKeyword => "`else`",
    SyntaxKind::AssertKeyword => "`assert`",
    SyntaxKind::WithKeyword => "`with`",
    SyntaxKind::LetKeyword => "`let`",
    SyntaxKind::InKeyword => "`in`",
    SyntaxKind::RecKeyword => "`rec`",
    SyntaxKind::InheritKeyword => "`inherit`",
    SyntaxKind::OrKeyword => "`or`",
    SyntaxKind::LeftParen => "`(`",
    SyntaxKind::RightParen => "`)`",
    SyntaxKind::LeftBrace => "`{`",
    SyntaxKind::RightBrace => "`}`",
    SyntaxKind::LeftBracket => "`[`",
    SyntaxKind::RightBracket => "`]`",
    SyntaxKind::Quote => "`\"`",
    SyntaxKind::IndentedQuote => "`''`",
    SyntaxKind::InterpolationStart => "`${`",
    SyntaxKind::Comma => "`,`",
    SyntaxKind::Semicolon => "`;`",
    SyntaxKind::Colon => "`:`",
    SyntaxKind::At => "`@`",
    SyntaxKind::Dot => "`.`",
    SyntaxKind::Ellipsis => "`...`",
    SyntaxKind::Assign => "`=`",
    SyntaxKind::Equal => "`==`",
    SyntaxKind::NotEqual => "`!=`",
    SyntaxKind::Less => "`<`",
    SyntaxKind::Greater => "`>`",
    SyntaxKind::LessEqual => "`<=`",
    SyntaxKind::GreaterEqual => "`>=`",
    SyntaxKind::Plus => "`+`",
    SyntaxKind::Minus => "`-`",
    SyntaxKind::Star => "`*`",
    SyntaxKind::Slash => "`/`",
    SyntaxKind::Bang => "`!`",
    SyntaxKind::And => "`&&`",
    SyntaxKind::Or => "`||`",
    SyntaxKind::Implication => "`->`",
    SyntaxKind::Update => "`//`",
    SyntaxKind::Concatenate => "`++`",
    SyntaxKind::Question => "`?`",
    SyntaxKind::PipeFrom => "`<|`",
    SyntaxKind::PipeInto => "`|>`",
    SyntaxKind::Root => "a file",
    SyntaxKind::ErrorNode => "invalid syntax",
    SyntaxKind::Literal
    | SyntaxKind::String
    | SyntaxKind::Interpolation
    | SyntaxKind::PathExpression
    | SyntaxKind::Parenthesized
    | SyntaxKind::List
    | SyntaxKind::AttributeSet
    | SyntaxKind::LetIn
    | SyntaxKind::LegacyLet
    | SyntaxKind::IfThenElse
    | SyntaxKind::Assert
    | SyntaxKind::With
    | SyntaxKind::Lambda
    | SyntaxKind::Apply
    | SyntaxKind::Select
    | SyntaxKind::HasAttribute
    | SyntaxKind::UnaryOperation
    | SyntaxKind::BinaryOperation => "an expression",
    SyntaxKind::Binding => "a binding",
    SyntaxKind::AttributePath => "an attribute path",
    SyntaxKind::Inherit => "an inherit clause",
    SyntaxKind::ParameterPattern => "a parameter pattern",
    SyntaxKind::Parameter => "a named parameter",
  }
}

/// Returns the comment directly before the definition starting at `node`,
/// with only whitespace in between: a `/** */` doc comment, or for
/// `legacy`, also a `/* */` block comment.
#[must_use]
pub fn leading_comment<'doc, 'src>(
  node: Node<'doc, 'src>,
  legacy: bool,
) -> Option<TokenNode<'doc, 'src>> {
  let mut token = first_significant_token(node)?.prev_token();
  while let Some(current) = token {
    match current.kind() {
      SyntaxKind::Whitespace => token = current.prev_token(),
      SyntaxKind::DocComment => return Some(current),
      SyntaxKind::BlockComment if legacy => return Some(current),
      _ => return None,
    }
  }
  None
}

/// Renders the nearest RFC 145 doc comment before `node`. Any intervening
/// non-whitespace, including a line comment, breaks the association.
#[must_use]
pub fn doc_comment(node: Node<'_, '_>) -> Option<String> {
  leading_comment(node, false).map(|comment| render_comment(comment.text()))
}

/// Strips `/**` or `/*`, `*/` and the common indentation of a comment.
#[must_use]
pub fn render_comment(comment: &str) -> String {
  let body = comment
    .strip_prefix("/**")
    .or_else(|| comment.strip_prefix("/*"))
    .unwrap_or(comment);
  let body = body.strip_suffix("*/").unwrap_or(body);
  let lines = body.lines().collect::<Vec<_>>();
  // The first line follows the opening and counts only when it has text.
  let indent = lines
    .iter()
    .skip(1)
    .filter(|line| !line.trim().is_empty())
    .map(|line| line.len() - line.trim_start().len())
    .min()
    .unwrap_or(0);
  let mut output = String::new();
  for (index, line) in lines.iter().enumerate() {
    let line = if index == 0 {
      line.trim()
    } else {
      line.get(indent..).unwrap_or_else(|| line.trim_start())
    };
    if index > 0 {
      output.push('\n');
    }
    output.push_str(line.trim_end());
  }
  output.trim().to_owned()
}

/// The kind of a single token, using the same lexical rules as the parser.
#[must_use]
pub fn single_token(text: &str) -> Option<SyntaxKind> {
  let token = nixon::tokenize(text).next()?;
  (token.range().end().as_usize() == text.len()).then_some(token.kind())
}

/// Returns whether `name` can be written without quotes.
#[must_use]
pub fn is_identifier(name: &str) -> bool {
  single_token(name) == Some(SyntaxKind::Identifier)
}

/// Returns `name` as written in an attribute path: bare when it can be,
/// quoted otherwise.
#[must_use]
pub fn attribute_text(name: &str) -> String {
  if is_identifier(name) {
    name.to_owned()
  } else {
    quote(name)
  }
}

/// Returns `name` as a double-quoted Nix string.
#[must_use]
pub fn quote(name: &str) -> String {
  let mut quoted = String::from("\"");
  push_quoted(&mut quoted, name, false);
  quoted.push('"');
  quoted
}

/// Append literal text inside double quotes. Escape a final dollar before
/// interpolation so the lexer doesn't consume both dollars together.
pub fn push_quoted(quoted: &mut String, name: &str, before_interpolation: bool) {
  let mut characters = name.chars().peekable();
  while let Some(character) = characters.next() {
    match character {
      '"' => quoted.push_str("\\\""),
      '\\' => quoted.push_str("\\\\"),
      '\n' => quoted.push_str("\\n"),
      '\r' => quoted.push_str("\\r"),
      '\t' => quoted.push_str("\\t"),
      '$'
        if characters.peek() == Some(&'{')
          || (characters.peek().is_none() && before_interpolation) =>
      {
        quoted.push_str("\\$");
      },
      other => quoted.push(other),
    }
  }
}

/// Returns the value of `node` when it is a plain string literal
/// ([`plain_string`]), possibly in parentheses.
#[must_use]
pub fn literal_string(node: Node<'_, '_>) -> Option<String> {
  let Some(Expression::String(string)) = Expression::cast(unparenthesise(node)) else {
    return None;
  };
  plain_string(string)
}

/// Reads a string literal without interpolation, escapes, `$` or carriage
/// returns. Indented strings must also fit on one line, contain no
/// apostrophes and start without spaces or tabs.
#[must_use]
pub fn plain_string(string: StringExpression<'_, '_>) -> Option<String> {
  let mut children = string
    .syntax()
    .children()
    .filter(|element| !element.kind().is_trivia());
  let open = children.next()?.kind();
  if !matches!(open, SyntaxKind::Quote | SyntaxKind::IndentedQuote) {
    return None;
  }
  let mut text = String::new();
  loop {
    let element = children.next()?;
    match element.kind() {
      SyntaxKind::StringFragment => {
        let fragment = element.text();
        if fragment.contains(['\\', '\r', '$'])
          || (open == SyntaxKind::IndentedQuote && fragment.contains('\''))
        {
          return None;
        }
        text.push_str(fragment);
      },
      kind if kind == open => break,
      _ => return None,
    }
  }
  // An indented string strips indentation and a leading newline.
  let indented =
    open == SyntaxKind::IndentedQuote && (text.contains('\n') || text.starts_with([' ', '\t']));
  (children.next().is_none() && !indented).then_some(text)
}
