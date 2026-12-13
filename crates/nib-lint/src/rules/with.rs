use nib_analysis::{Parsed, scope::Resolution};

use super::{
  prelude::*,
  support::{comment_in, node, providers},
};
use crate::edit::{
  line_end,
  skip_horizontal,
  skip_horizontal_back,
  span,
  starts_line,
  whole_lines,
};

define_rule! {
  AMBIGUOUS_WITH {
    name: "ambiguous-with",
    summary: "Ambiguous name in nested `with` scopes",
    category: Correctness,
    default: On(Hint),
    check: file(ambiguous_with),
  }
}

define_rule! {
  UNUSED_WITH {
    name: "unused-with",
    summary: "Unused `with`",
    category: DeadCode,
    check: file(unused_with),
  }
}

fn ambiguous_with(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let document = context.document();
  for reference in scopes.references() {
    let Resolution::With(withs) = &reference.resolution else {
      continue;
    };
    let candidates = providers(document, scopes, withs, &reference.name);
    if candidates.len() < 2 {
      continue;
    }
    let name = &reference.name;
    let diagnostic = context.report(
      reference.range,
      format!("`{name}` has {} possible `with` sources", candidates.len()),
    );
    for (index, with) in candidates.iter().enumerate() {
      let namespace = scopes.with_scope(*with).namespace;
      diagnostic.note_at(namespace, format!("`with` lookup #{}", index + 1));
    }
  }
}

fn unused_with(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let document = context.document();
  let source = context.text();
  let mut used = vec![false; scopes.withs().len()];
  for reference in scopes.references() {
    if let Resolution::With(withs) = &reference.resolution {
      for with in providers(document, scopes, withs, &reference.name) {
        used[with.index()] = true;
      }
    }
  }
  for with in scopes.withs() {
    if used[with.id.index()] {
      continue;
    }
    let Some(with_node) = node(document, with.node).and_then(With::cast) else {
      continue;
    };
    let (Some(keyword), Some(semicolon)) = (with_node.with_token(), with_node.semicolon_token())
    else {
      continue;
    };
    let range = keyword.range().cover(semicolon.range());
    let fix =
      removal(context.parsed(), source, range).map(|edit| Fix::safe("Remove `with`", vec![edit]));
    context
      .report(range, "unused `with`")
      .tag(Tag::Unnecessary)
      .maybe_fix(fix);
  }
}

// Removing the namespace must preserve comments and body indentation.
fn removal(parsed: &Parsed, source: &str, range: TextRange) -> Option<TextEdit> {
  if comment_in(parsed, range) {
    return None;
  }
  let (start, end) = (range.start().as_usize(), range.end().as_usize());
  if !source[end..line_end(source, end)].trim().is_empty() {
    // The body or a comment follows on the same line.
    return Some(TextEdit::delete(span(start, skip_horizontal(source, end))));
  }
  if starts_line(source, start) {
    return Some(TextEdit::delete(whole_lines(source, start, end)));
  }
  Some(TextEdit::delete(span(
    skip_horizontal_back(source, start),
    end,
  )))
}
