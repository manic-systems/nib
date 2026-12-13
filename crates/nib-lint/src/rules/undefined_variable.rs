use nib_analysis::scope::Resolution;

use super::prelude::*;
use crate::edit::{line_end, line_start, size};

define_rule! {
  UNDEFINED_VARIABLE {
    name: "undefined-variable",
    summary: "Undefined variable",
    category: Correctness,
    default: On(Error),
    check: file(check),
  }
}

fn check(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let source = context.text();
  let pattern = context
    .root()
    .child_nodes()
    .find_map(Expression::cast)
    .and_then(|expression| {
      match expression {
        Expression::Lambda(lambda) => Lambda::parameter_pattern(lambda),
        _ => None,
      }
    });
  for reference in scopes.references() {
    if reference.resolution != Resolution::Unresolved {
      continue;
    }
    let name = &reference.name;
    let fix = pattern
      .and_then(|pattern| add_parameter(source, pattern, name))
      .map(|edits| Fix::unsafe_(format!("Add parameter `{name}`"), edits));
    context
      .report(reference.range, format!("undefined variable `{name}`"))
      .maybe_fix(fix);
  }
}

// Keep the existing comma placement in multiline patterns.
fn add_parameter(
  source: &str,
  pattern: ParameterPattern<'_, '_>,
  name: &str,
) -> Option<Vec<TextEdit>> {
  let node = pattern.syntax();
  let close = node.token(SyntaxKind::RightBrace)?;
  let open = node.token(SyntaxKind::LeftBrace)?;
  let ellipsis = node.token(SyntaxKind::Ellipsis);
  let last_parameter = pattern.parameters().last();
  let Some(anchor_start) = ellipsis
    .map(|token| token.range().start())
    .or_else(|| last_parameter.map(|parameter| trimmed_range(parameter.syntax()).start()))
  else {
    // `{ }:` becomes `{ name }:`.
    let inside = &source[open.range().end().as_usize()..close.range().start().as_usize()];
    let text = if inside.trim().is_empty() && !inside.is_empty() {
      format!("{name} ")
    } else {
      format!(" {name} ")
    };
    return Some(vec![TextEdit::insert(close.range().start(), text)]);
  };
  let one_per_line =
    source[open.range().end().as_usize()..close.range().start().as_usize()].contains('\n');
  let line_start = line_start(source, anchor_start.as_usize());
  let before_anchor = &source[line_start..anchor_start.as_usize()];
  let indent = &before_anchor[..before_anchor.len() - before_anchor.trim_start().len()];
  let leading_comma = before_anchor.trim() == ",";
  if !one_per_line {
    return Some(vec![match (ellipsis, last_parameter) {
      (Some(ellipsis), _) => TextEdit::insert(ellipsis.range().start(), format!("{name}, ")),
      (None, Some(parameter)) => {
        TextEdit::insert(trimmed_range(parameter.syntax()).end(), format!(", {name}"))
      },
      (None, None) => return None,
    }]);
  }
  if !(before_anchor.trim().is_empty() || leading_comma) {
    return None;
  }
  if let Some(ellipsis) = ellipsis {
    // The new name goes on its own line before `...`.
    return Some(vec![if leading_comma {
      TextEdit::insert(size(line_start), format!("{indent}, {name}\n"))
    } else {
      TextEdit::insert(ellipsis.range().start(), format!("{name},\n{indent}"))
    }]);
  }
  let parameter = last_parameter?;
  let parameter_end = trimmed_range(parameter.syntax()).end();
  // A trailing comma after the last parameter belongs to its line.
  let comma = parameter
    .syntax()
    .next_sibling()
    .and_then(|element| {
      std::iter::successors(Some(element), |element| {
        match element {
          Element::Token(token) => token.next_sibling(),
          Element::Node(node) => node.next_sibling(),
        }
      })
      .find(|element| !element.kind().is_trivia())
    })
    .and_then(Element::as_token)
    .filter(|token| token.kind() == SyntaxKind::Comma);
  let after = comma.map_or(parameter_end, |comma| comma.range().end());
  let line_end = line_end(source, after.as_usize());
  // Insert at the end of the line so a trailing comment stays with its
  // parameter.
  let mut edits = Vec::new();
  if leading_comma {
    edits.push(TextEdit::insert(
      size(line_end),
      format!("\n{indent}, {name}"),
    ));
  } else {
    if comma.is_none() {
      edits.push(TextEdit::insert(parameter_end, ","));
    }
    let separator = if comma.is_some() { "," } else { "" };
    edits.push(TextEdit::insert(
      size(line_end),
      format!("\n{indent}{name}{separator}"),
    ));
  }
  // Two insertions at one offset would conflict, so join them.
  if comma.is_none() && line_end == parameter_end.as_usize() && edits.len() == 2 {
    return Some(vec![TextEdit::insert(
      parameter_end,
      format!(",\n{indent}{name}"),
    )]);
  }
  Some(edits)
}
