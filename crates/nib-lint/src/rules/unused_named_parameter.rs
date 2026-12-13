use nib_analysis::{
  Parsed,
  flake::{is_flake, outputs_function},
  scope::DefinitionKind,
};

use super::{
  prelude::*,
  support::{comment_in, is_root_lambda, next_significant, node, unused_in_lambdas},
};
use crate::edit::{skip_horizontal, skip_horizontal_back, span, starts_line, whole_lines};

define_rule! {
  UNUSED_NAMED_PARAMETER {
    name: "unused-named-parameter",
    summary: "Unused named parameter",
    category: DeadCode,
    origin: "deadnix",
    check: file(check),
  }
}

fn check(context: &mut Context<'_>) {
  let document = context.document();
  let source = context.text();
  for (definition, lambda) in unused_in_lambdas(context, DefinitionKind::NamedParameter) {
    // The alias keeps every attribute reachable.
    if lambda.at_token().is_some() || is_root_lambda(context, lambda.syntax()) {
      continue;
    }
    let has_ellipsis = lambda
      .parameter_pattern()
      .is_some_and(ParameterPattern::has_ellipsis);
    let name = definition.name.as_ref();
    // Nix always passes `self`. A closed outputs pattern must accept it.
    if !has_ellipsis
      && name == "self"
      && is_flake(context.path())
      && outputs_function(context.parsed())
        .is_some_and(|outputs| outputs.syntax() == lambda.syntax())
    {
      continue;
    }
    let edit = node(document, definition.node())
      .and_then(|parameter| removal(context.parsed(), source, parameter));
    let diagnostic = context.report(
      definition.name_range(),
      format!("unused parameter `{name}`"),
    );
    diagnostic.tag(Tag::Unnecessary);
    let Some(edit) = edit else {
      continue;
    };
    let title = format!("Remove `{name}`");
    if has_ellipsis {
      diagnostic.fix(Fix::safe(title, vec![edit]));
    } else {
      diagnostic
        .note(format!("removal breaks calls that pass `{name}`"))
        .fix(Fix::unsafe_(title, vec![edit]));
    }
  }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Comma {
  Leading,
  Trailing,
  None,
}

// Keep comments between the parameter and its comma.
fn removal(parsed: &Parsed, source: &str, parameter: Node<'_, '_>) -> Option<TextEdit> {
  let range = trimmed_range(parameter);
  let first = first_significant_token(parameter)?;
  let last = last_significant_token(parameter)?;
  let is_comma = |token: &TokenNode<'_, '_>| token.kind() == SyntaxKind::Comma;
  let before = previous_significant(first).filter(is_comma);
  let after = next_significant(last).filter(is_comma);
  let start = range.start().as_usize();
  // In the `{ a\n, b\n}` layout each line starts with the comma that
  // belongs to its parameter.
  let leading_layout = before.is_some_and(|comma| {
    let offset = comma.range().start().as_usize();
    starts_line(source, offset) && !source[offset..start].contains('\n')
  });
  let (from, to, comma) = match (before, after) {
    (Some(before), _) if leading_layout => (before.range().start(), range.end(), Comma::Leading),
    (_, Some(after)) => (range.start(), after.range().end(), Comma::Trailing),
    (Some(before), None) => (before.range().start(), range.end(), Comma::Leading),
    (None, None) => (range.start(), range.end(), Comma::None),
  };
  let (from, to) = (from.as_usize(), to.as_usize());
  if comment_in(parsed, span(from, to)) {
    return None;
  }
  let rest = source[to..].lines().next().unwrap_or("").trim_start();
  if starts_line(source, from) && (rest.is_empty() || rest.starts_with('#')) {
    return Some(TextEdit::delete(whole_lines(source, from, to)));
  }
  if comma == Comma::Leading {
    return Some(TextEdit::delete(span(from, to)));
  }
  // Take the spaces after, as in `{ a, b }` minus `a`, unless the line
  // ends there; then the spaces before.
  let after_spaces = skip_horizontal(source, to);
  if source[after_spaces..].starts_with('\n') || after_spaces == source.len() {
    return Some(TextEdit::delete(span(
      skip_horizontal_back(source, from),
      to,
    )));
  }
  Some(TextEdit::delete(span(from, after_spaces)))
}
