use super::{prelude::*, support::comment_in};

define_rule! {
  REDUNDANT_PATTERN_BIND {
    name: "redundant-pattern-bind",
    summary: "Redundant parameter pattern",
    category: Style,
    default: Off(Warning),
    origin: "statix W11",
    check: ast(Lambda => check),
  }
}

fn check<'a>(context: &mut Context<'a>, lambda: Lambda<'a, 'a>) {
  let node = lambda.syntax();
  let (Some(pattern), Some(alias), Some(colon)) = (
    lambda.parameter_pattern(),
    lambda.alias(),
    node.token(SyntaxKind::Colon),
  ) else {
    return;
  };
  if pattern.parameters().next().is_some() || !pattern.has_ellipsis() {
    return;
  }
  let header = TextRange::new(
    trimmed_range(node).start(),
    previous_significant(colon).map_or_else(|| colon.range().start(), |token| token.range().end()),
  );
  let name = alias.text();
  let fix = (!comment_in(context.parsed(), header)).then(|| {
    Fix::unsafe_(format!("Replace with `{name}`"), vec![TextEdit::replace(
      header, name,
    )])
  });
  context
    .report(header, format!("use `{name}` without the empty pattern"))
    .maybe_fix(fix);
}
