use nib_analysis::{
  callee::global_name,
  nixon::Document,
  scope::{Definition, DefinitionKind, DefinitionSite, SiteKind},
};

use super::{prelude::*, support::node};

define_rule! {
  SHADOWED_BUILTIN {
    name: "shadowed-builtin",
    summary: "Shadowed builtin",
    category: Correctness,
    check: file(shadowed_builtin),
  }
}

define_rule! {
  SHADOWED_BINDING {
    name: "shadowed-binding",
    summary: "Shadowed outer binding",
    category: Correctness,
    default: On(Hint),
    check: file(shadowed_binding),
  }
}

fn shadowed_builtin(context: &mut Context<'_>) {
  let db = context.db();
  let globals = db.settings().globals(db);
  let scopes = context.scopes();
  let document = context.document();
  for definition in scopes.definitions() {
    if !binds_name(definition) || !globals.iter().any(|global| *global == *definition.name) {
      continue;
    }
    let Some(site) = definition
      .sites
      .iter()
      .find(|site| !rebinds_global(document, context, site))
    else {
      continue;
    };
    let name = &definition.name;
    context.report(site.name_range, format!("`{name}` shadows a builtin"));
  }
}

const fn binds_name(definition: &Definition) -> bool {
  matches!(
    definition.kind,
    DefinitionKind::Let
      | DefinitionKind::LegacyLet
      | DefinitionKind::Rec
      | DefinitionKind::LambdaParameter
      | DefinitionKind::LambdaAlias
      | DefinitionKind::NamedParameter
  )
}

// Inheriting the builtin itself preserves the global value.
fn rebinds_global(document: &Document<'_>, context: &Context<'_>, site: &DefinitionSite) -> bool {
  let SiteKind::Inherit { source } = site.kind else {
    return false;
  };
  let Some(source) = source else {
    return true;
  };
  node(document, source)
    .is_some_and(|source| global_name(context.scopes(), source) == Some("builtins"))
}

fn shadowed_binding(context: &mut Context<'_>) {
  let scopes = context.scopes();
  for definition in scopes.definitions() {
    let name = &definition.name;
    if name.starts_with('_') {
      continue;
    }
    // `inherit a;` copies the outer `a` in, which is the point.
    let Some(site) = definition
      .sites
      .iter()
      .find(|site| site.kind != (SiteKind::Inherit { source: None }))
    else {
      continue;
    };
    let Some(parent) = scopes.scope(definition.scope).parent else {
      continue;
    };
    let Some(outer) = scopes.lookup(parent, name) else {
      continue;
    };
    let outer = scopes.definition(outer).name_range();
    context
      .report(
        site.name_range,
        format!("`{name}` shadows an outer binding"),
      )
      .note_at(outer, format!("outer binding of `{name}`"));
  }
}
