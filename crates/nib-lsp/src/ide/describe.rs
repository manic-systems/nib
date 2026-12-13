use nib_analysis::{
  nixon::{ElementId, Node, SyntaxKind, TokenNode, ast::AstNode as _},
  scope::{Definition, DefinitionKind},
  syntax::{first_significant_token, trimmed_range},
};

const EXCERPT_LINES: usize = 6;

#[must_use]
pub(crate) fn kind_label(definition: &Definition) -> &'static str {
  let inherited = definition.is_inherited();
  match definition.kind {
    DefinitionKind::Let | DefinitionKind::LegacyLet if inherited => "inherited let binding",
    DefinitionKind::Let => "let binding",
    DefinitionKind::LegacyLet => "legacy let binding",
    DefinitionKind::Rec if inherited => "inherited rec attribute",
    DefinitionKind::Rec => "rec attribute",
    DefinitionKind::LambdaParameter => "parameter",
    DefinitionKind::LambdaAlias => "`@` alias",
    DefinitionKind::NamedParameter => "named parameter",
  }
}

/// Returns the source excerpt to show for a definition site: the binding,
/// inherit clause or parameter, or a function's head up to its `:`, cut to a
/// few lines.
#[must_use]
pub(crate) fn excerpt(node: Node<'_, '_>) -> String {
  let text = node.text();
  let start = node.range().start();
  let range = trimmed_range(node);
  let end = if node.kind() == SyntaxKind::Lambda {
    node
      .token(SyntaxKind::Colon)
      .map_or_else(|| range.end(), |colon| colon.range().end())
  } else {
    range.end()
  };
  let from = (range.start() - start).as_usize();
  let to = (end - start).as_usize();
  let source = text.get(from..to).unwrap_or_default();
  cut_lines(&dedent_tail(source, column_of(node)))
}

/// Returns the column, in bytes, at which `node`'s first significant token
/// starts.
fn column_of(node: Node<'_, '_>) -> usize {
  // The tree only holds the node's own text, so the column is found from
  // the tokens before it.
  let mut column = 0;
  let mut token = first_significant_token(node).and_then(TokenNode::prev_token);
  while let Some(current) = token {
    let text = current.text();
    if let Some(newline) = text.rfind('\n') {
      column += text.len() - newline - 1;
      return column;
    }
    column += text.len();
    token = current.prev_token();
  }
  column
}

/// Removes up to `indent` columns of leading whitespace from every line
/// but the first, which starts at that column in the file.
fn dedent_tail(source: &str, indent: usize) -> String {
  let mut lines = source.lines();
  let mut output = lines.next().unwrap_or_default().to_owned();
  for line in lines {
    output.push('\n');
    let strip = line
      .bytes()
      .take(indent)
      .take_while(u8::is_ascii_whitespace)
      .count();
    output.push_str(&line[strip..]);
  }
  output
}

/// Keeps the first [`EXCERPT_LINES`] lines, marking the cut.
fn cut_lines(source: &str) -> String {
  let lines = source.lines().collect::<Vec<_>>();
  if lines.len() <= EXCERPT_LINES {
    return source.to_owned();
  }
  let mut output = lines[..EXCERPT_LINES].join("\n");
  output.push_str("\n…");
  output
}

pub(crate) use nib_analysis::syntax::doc_comment;

/// RFC 145 documentation must be the nearest `/** ... */` before the
/// definition. Even a single intervening `#` comment hides it.
#[must_use]
pub(crate) fn definition_doc<'doc>(
  definition: &Definition,
  element: &dyn Fn(ElementId) -> Option<Node<'doc, 'doc>>,
) -> Option<String> {
  definition
    .sites
    .iter()
    .filter_map(|site| element(site.node))
    .find_map(doc_comment)
}

/// Returns the default expression as written in the parameter pattern.
#[must_use]
pub(crate) fn parameter_default(node: Node<'_, '_>) -> Option<String> {
  let parameter = nib_analysis::nixon::ast::Parameter::cast(node)?;
  parameter
    .default()
    .map(|default| default.syntax().text().trim().to_owned())
}
