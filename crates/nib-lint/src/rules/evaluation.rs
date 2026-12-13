use nib_analysis::{
  nixon::{TextRange, TextSize, TokenAtOffset},
  syntax::first_significant_token,
  types::{Severity as Level, reflect, source_hash},
};

use crate::Context;

define_rule! {
  EVALUATION_ERROR {
    name: "evaluation-error",
    summary: "Configuration error",
    category: Correctness,
    default: On(Error),
    check: file(|context| report(context, Level::Error)),
  }
}

define_rule! {
  EVALUATION_WARNING {
    name: "evaluation-warning",
    summary: "Configuration warning",
    category: Correctness,
    check: file(|context| report(context, Level::Warning)),
  }
}

fn report(context: &mut Context<'_>, level: Level) {
  let problems = reflect::problems(context.db(), context.path());
  let mut current = None;
  for mut problem in problems
    .into_iter()
    .filter(|problem| problem.severity == level)
  {
    let edited = problem.source.is_some_and(|source| {
      source != *current.get_or_insert_with(|| source_hash(context.text().as_bytes()))
    });
    if edited {
      problem.position = None;
      problem
        .message
        .push_str("\n\n(evaluated before the last edit)");
    }
    let range = range(context, problem.position);
    context.report(range, problem.message);
  }
}

// Evaluation reports one-based lines and byte columns. Fall back to
// the first token if the location is unavailable.
fn range(context: &Context<'_>, position: Option<(u32, u32)>) -> TextRange {
  let parsed = context.parsed();
  let at = position.and_then(|(line, column)| {
    let line_range = context.line_index().line_range(line.checked_sub(1)?)?;
    let offset = line_range.start() + TextSize::from(column.saturating_sub(1));
    let offset = offset.min(line_range.end());
    match parsed.token_at_offset(offset) {
      TokenAtOffset::Single(token) | TokenAtOffset::Between(_, token) => {
        (!token.kind().is_trivia()).then(|| token.range())
      },
      TokenAtOffset::None => None,
    }
    .or_else(|| Some(TextRange::new(offset, offset)))
  });
  at.or_else(|| first_significant_token(context.root()).map(nib_analysis::nixon::TokenNode::range))
    .unwrap_or_default()
}
