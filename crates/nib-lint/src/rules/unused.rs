use nib_analysis::{Parsed, callee::has_entry, scope::DefinitionKind};

use super::{
  prelude::*,
  support::{comment_in, deadnix_skipped, next_significant, node, unused_in_lambdas},
};
use crate::edit::{line_end, skip_horizontal, skip_horizontal_back, span, starts_line};

define_rule! {
  UNUSED_PARAMETER {
    name: "unused-parameter",
    summary: "Unused function parameter",
    category: DeadCode,
    origin: "deadnix",
    check: file(unused_parameter),
  }
}

define_rule! {
  UNUSED_ALIAS {
    name: "unused-alias",
    summary: "Unused `@` alias",
    category: DeadCode,
    check: file(unused_alias),
  }
}

define_rule! {
  UNUSED_REC {
    name: "unused-rec",
    summary: "Unnecessary `rec`",
    category: DeadCode,
    check: file(unused_rec),
  }
}

fn unused_parameter(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let document = context.document();
  for definition in scopes.definitions() {
    let name = &definition.name;
    if definition.kind != DefinitionKind::LambdaParameter
      || name.starts_with('_')
      || scopes.references_to(definition.id).next().is_some()
    {
      continue;
    }
    let scope = scopes.scope(definition.scope);
    if node(document, scope.node).is_some_and(|lambda| deadnix_skipped(context, lambda)) {
      continue;
    }
    let renamed = format!("_{name}");
    let captures = scopes.lookup(definition.scope, &renamed).is_some()
      || scopes
        .references_named_in(&renamed, scope.range)
        .next()
        .is_some();
    let diagnostic = context.report(
      definition.name_range(),
      format!("unused parameter `{name}`"),
    );
    diagnostic.tag(Tag::Unnecessary);
    if captures {
      diagnostic.note(format!(
        "renaming to `{renamed}` would capture an existing reference"
      ));
    } else {
      diagnostic.fix(Fix::safe(format!("Rename to `{renamed}`"), vec![
        TextEdit::replace(definition.name_range(), renamed),
      ]));
    }
  }
}

fn unused_alias(context: &mut Context<'_>) {
  for (definition, lambda) in unused_in_lambdas(context, DefinitionKind::LambdaAlias) {
    let name = &definition.name;
    let fix = alias_removal(context.parsed(), lambda)
      .map(|edit| Fix::safe(format!("Remove alias `{name}`"), vec![edit]));
    context
      .report(definition.name_range(), format!("unused alias `{name}`"))
      .tag(Tag::Unnecessary)
      .maybe_fix(fix);
  }
}

// Removing the alias and `@` must preserve comments beside the pattern.
fn alias_removal(parsed: &Parsed, lambda: Lambda<'_, '_>) -> Option<TextEdit> {
  let alias = lambda.alias()?.range();
  let at = lambda.at_token()?;
  let range = if alias.start() < at.range().start() {
    // `args @ { ... }`: up to the pattern's brace.
    TextRange::new(alias.start(), next_significant(at)?.range().start())
  } else {
    // `{ ... } @ args`: from the pattern's closing brace.
    let pattern = trimmed_range(lambda.parameter_pattern()?.syntax());
    TextRange::new(pattern.end(), alias.end())
  };
  (!comment_in(parsed, range)).then(|| TextEdit::delete(range))
}

fn unused_rec(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let document = context.document();
  let source = context.text();
  for scope in context.liveness().unnecessary_recs() {
    let Some(set) = node(document, scopes.scope(*scope).node).and_then(AttributeSet::cast) else {
      continue;
    };
    // Nix treats `__overrides` specially only in `rec` sets.
    if has_entry(set, "__overrides") {
      continue;
    }
    let Some(keyword) = set.rec_token() else {
      continue;
    };
    let range = keyword.range();
    let (start, end) = (range.start().as_usize(), range.end().as_usize());
    let after = skip_horizontal(source, end);
    let edit = if after < line_end(source, end) || after == source.len() {
      // Something follows on the line, or the file ends.
      span(start, after)
    } else if starts_line(source, start) {
      // `rec` alone on its line: the set moves up to its place.
      let next = after + 1;
      span(start, skip_horizontal(source, next.min(source.len())))
    } else {
      span(skip_horizontal_back(source, start), end)
    };
    context
      .report(range, "unnecessary `rec`")
      .tag(Tag::Unnecessary)
      .fix(Fix::safe("Remove `rec`", vec![TextEdit::delete(edit)]));
  }
}
