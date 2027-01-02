use nib_analysis::{
  Parsed,
  callee::{call_of_argument, calls_final_attrs_builder, has_entry},
  origin,
  resolve::{outermost_parentheses, unparenthesise},
  scope::DefinitionKind,
  syntax::last_name,
};

use super::{
  prelude::*,
  support::{comment_in, next_significant, node, unused_in_lambdas},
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
  for (definition, lambda) in unused_in_lambdas(context, DefinitionKind::LambdaParameter) {
    let name = &definition.name;
    if name.starts_with('_') {
      continue;
    }
    let removal = parameter_removal(context, lambda);
    let renamed = format!("_{name}");
    let captures = scopes.lookup(definition.scope, &renamed).is_some()
      || scopes
        .references_named_in(&renamed, scopes.scope(definition.scope).range)
        .next()
        .is_some();
    let diagnostic = context.report(
      definition.name_range(),
      format!("unused parameter `{name}`"),
    );
    diagnostic.tag(Tag::Unnecessary);
    if let Some(edit) = removal {
      diagnostic.fix(Fix::safe(format!("Remove `{name}`"), vec![edit]));
    } else if captures {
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

// Dropping a parameter turns `x: body` into `body`, which only callers
// that also accept a plain value tolerate.
fn parameter_removal(context: &Context<'_>, lambda: Lambda<'_, '_>) -> Option<TextEdit> {
  if !is_optional(context, lambda) {
    return None;
  }
  let range = TextRange::new(
    trimmed_range(lambda.syntax()).start(),
    trimmed_range(lambda.body()?.syntax()).start(),
  );
  (!comment_in(context.parsed(), range)).then(|| TextEdit::delete(range))
}

/// Whether the function's consumer accepts its body in its place.
///
/// Nixpkgs takes `attrs` or `final: attrs` in `mkDerivation`, `attrs` or
/// `old: attrs` in `override`, and `attrs`, `prev: attrs` or
/// `final: prev: attrs` in `overrideAttrs` and `overridePythonAttrs`.
/// Overlays and `overrideScope` always need a function.
///
/// Yes, this just hardcodes the names. We can't know what `hello` in
/// `{ hello }: hello.override (old: { })` actually is without evaluating.
/// So we assume file arguments come from Nixpkgs, which is wrong if someone
/// passes in their own weird `override`. We also miss `override` on
/// `prev.hello` in overlays and on a local `import nixpkgs { }`.
// TODO: this is the worse version, do it properly once nev is in. If we have
// an entrypoint, we can just evaluate by calling the actual function with and
// without the parameter and checking that the drv is the same. Then this works
// for all functions, and the names are only the fallback without eval.
fn is_optional(context: &Context<'_>, lambda: Lambda<'_, '_>) -> bool {
  let curried = lambda
    .body()
    .is_some_and(|body| Lambda::cast(unparenthesise(body.syntax())).is_some());
  if let Some(call) = call_of_argument(lambda.syntax()) {
    return takes_extension(call)
      || !curried
        && (overrides_package(context, call)
          || calls_final_attrs_builder(context.db(), context.file, call));
  }
  // Without `prev`, `final: attrs` would bind `final` to the old attributes.
  !curried
    && outermost_parentheses(lambda.syntax())
      .parent()
      .and_then(Lambda::cast)
      .filter(|outer| is_unreferenced(context, *outer))
      .and_then(|outer| call_of_argument(outer.syntax()))
      .is_some_and(takes_extension)
}

// The method name in `package.method argument`.
fn method(call: Apply<'_, '_>) -> Option<String> {
  let function = unparenthesise(call.function()?.syntax());
  Select::cast(function)?;
  last_name(function)
}

// Unlike the names in `takes_extension`, `override` is not specific to
// Nixpkgs, so its receiver must come from there.
fn overrides_package(context: &Context<'_>, call: Apply<'_, '_>) -> bool {
  let Some(function) = call
    .function()
    .map(|function| unparenthesise(function.syntax()))
  else {
    return false;
  };
  let origin = origin::of(context.db(), context.file, function.id());
  if matches!(origin.package(), Some([_, .., name]) if name == "override") {
    return true;
  }
  // An overridden package, as in `(hello.override { }).override`.
  Select::cast(function)
    .filter(|select| {
      select
        .path()
        .and_then(single_name)
        .is_some_and(|(name, _)| name == "override")
    })
    .and_then(|select| Apply::cast(unparenthesise(select.value()?.syntax())))
    .is_some_and(|inner| takes_extension(inner) || overrides_package(context, inner))
}

fn takes_extension(call: Apply<'_, '_>) -> bool {
  matches!(
    method(call).as_deref(),
    Some("overrideAttrs" | "overridePythonAttrs")
  )
}

fn is_unreferenced(context: &Context<'_>, lambda: Lambda<'_, '_>) -> bool {
  let scopes = context.scopes();
  scopes
    .scope_of_node(lambda.syntax().id())
    .is_some_and(|scope| {
      scopes
        .scope(scope)
        .definitions()
        .all(|definition| scopes.references_to(definition).next().is_none())
    })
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
