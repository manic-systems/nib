use nib_analysis::{
  Db,
  callee::{self, global_name},
  origin::{self, Origin},
  parse,
  scopes,
  types::Site,
};

use super::{has_syntax_errors, prelude::*, support::comment_in};

define_rule! {
  REDUNDANT_BUILDER_DEFAULT {
    name: "redundant-builder-default",
    summary: "Redundant builder argument",
    category: Style,
    check: derivation(check),
  }
}

fn check<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  let db = context.db();
  let drv = build.drv;
  for entry in drv.attrs.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    let Some((name, key)) = callee::single_name(binding) else {
      continue;
    };
    if !drv.declares(&name) || build.flag(&name) != crate::build::Flag::Explicit(true) {
      continue;
    }
    let Some((site, true)) = build.default(&name) else {
      continue;
    };
    // Matching the default is insufficient. The builder must warn about it.
    if warns_on_default(db, site).is_none() || has_syntax_errors(context.parsed()) {
      continue;
    }
    let edit = remove_entry(context.text(), Element::Node(binding.syntax()));
    let fix = (!drv.attrs.is_recursive() && !comment_in(context.parsed(), edit.range))
      .then(|| Fix::unsafe_(format!("Remove `{name}`"), vec![edit]));
    context
      .report(
        component_range(key),
        format!("`{name}` already defaults to `true`"),
      )
      .maybe_fix(fix);
  }
}

// Match { x ? true, ... }@args: { x = if args.x or false then
// builtins.warn message x else x; }. The alias and both returned values
// must refer to this pattern, even through a let with shadowing bindings.
fn warns_on_default(db: &dyn Db, site: Site) -> Option<()> {
  let parsed = parse(db, site.file);
  let parameter = Parameter::cast(parsed.document().element(site.node)?.as_node()?)?;
  let map = scopes(db, site.file);
  if has_syntax_errors(&parsed) {
    return None;
  }
  let name = parameter.name()?.text();
  let lambda = Lambda::cast(parameter.syntax().parent()?.parent()?)?;
  let mut body = lambda.body()?;
  while let Expression::LetIn(inner) = body {
    body = inner.body()?;
  }
  let Expression::AttributeSet(set) = body else {
    return None;
  };
  let Expression::IfThenElse(branch) = callee::binding(set, name)?.value()? else {
    return None;
  };
  let Expression::Select(test) = branch.condition()? else {
    return None;
  };
  let mut path = test.path()?.components();
  let definition = |expr: Expression<'_, '_>| {
    let id = map.reference_by_element(expr.syntax().id())?.definition()?;
    Some(map.definition(id).first_site().node)
  };
  if definition(test.value()?)? != lambda.syntax().id()
    || path.next()?.static_name()? != name
    || path.next().is_some()
    || global_name(&map, test.default()?.syntax()) != Some("false")
    || definition(branch.else_branch()?)? != site.node
  {
    return None;
  }
  let Expression::Apply(call) = branch.then_branch()? else {
    return None;
  };
  let Expression::Apply(warn) = call.function()? else {
    return None;
  };
  let head = origin::resolve(&map, parsed.document(), warn.function()?.syntax());
  (matches!(head, Origin::Builtin(ref n) if n == "warn")
    && definition(call.argument()?)? == site.node)
    .then_some(())
}
