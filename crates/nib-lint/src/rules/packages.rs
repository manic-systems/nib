use std::{fmt::Write as _, sync::Arc};

use nib_analysis::{
  module::is_module,
  resolve::unparenthesise,
  scope::{DefinitionKind, Resolution},
  types::{Name, Root, eval},
};

use super::{prelude::*, similar::closest};

define_rule! {
  UNKNOWN_PACKAGE {
    name: "unknown-package",
    summary: "Unknown package",
    category: Correctness,
    check: nodes(Select => unknown_package),
  }
}

define_rule! {
  PACKAGE_ALIAS {
    name: "package-alias",
    summary: "Package alias",
    category: Deprecated,
    default: On(Hint),
    check: nodes(Select => package_alias),
  }
}

fn unknown_package<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(package) = selected_package(context, node) else {
    return;
  };
  if eval::name(
    context.db(),
    Root::Packages,
    Arc::from([package.name.clone()]),
  ) != Some(Name::Missing)
  {
    return;
  }
  let mut message = format!("unknown package `pkgs.{}`", package.name);
  let suggestion = eval::names(context.db(), Root::Packages, Arc::default())
    .and_then(|names| closest(&package.name, names.iter().map(String::as_str)).map(str::to_owned));
  if let Some(suggestion) = suggestion {
    let _ = write!(message, ". Did you mean `pkgs.{suggestion}`?");
  }
  context.report(package.selection, message);
}

fn package_alias<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(package) = selected_package(context, node) else {
    return;
  };
  let Some(Name::Package {
    alias: true,
    alias_of,
  }) = eval::name(
    context.db(),
    Root::Packages,
    Arc::from([package.name.clone()]),
  )
  else {
    return;
  };
  let alias_of = alias_of
    .as_deref()
    .map(nib_analysis::syntax::attribute_text);
  let message = alias_of.as_ref().map_or_else(
    || format!("`pkgs.{}` is an alias", package.name),
    |of| format!("`pkgs.{}` aliases `pkgs.{of}`", package.name),
  );
  context
    .report(package.selection, message)
    .maybe_fix(alias_of.map(|of| {
      Fix::unsafe_(format!("Use `pkgs.{of}`"), vec![TextEdit::replace(
        package.range,
        of,
      )])
    }));
}

struct Package {
  name:      String,
  range:     TextRange,
  selection: TextRange,
}

// Only trust the module parameter. An `or` fallback allows missing packages.
fn selected_package(context: &Context<'_>, node: Node<'_, '_>) -> Option<Package> {
  let select = Select::cast(node)?;
  if select.or_token().is_some() {
    return None;
  }
  let subject = select.value()?.syntax();
  if identifier_reference(subject)?.text() != "pkgs" || !is_module_pkgs(context, subject) {
    return None;
  }
  let component = select.path()?.components().next()?;
  let name = component.static_name()?.into_owned();
  let range = component.range();
  Some(Package {
    name,
    range,
    selection: TextRange::new(trimmed_range(subject).start(), range.end()),
  })
}

fn is_module_pkgs(context: &Context<'_>, subject: Node<'_, '_>) -> bool {
  let scopes = context.scopes();
  let Some(Resolution::Definition(id)) = scopes
    .reference_by_element(subject.id())
    .map(|reference| reference.resolution.clone())
  else {
    return false;
  };
  let definition = scopes.definition(id);
  if definition.kind != DefinitionKind::NamedParameter {
    return false;
  }
  let root = context
    .root()
    .child_nodes()
    .next()
    .map(unparenthesise)
    .filter(|root| matches!(Expression::cast(*root), Some(Expression::Lambda(_))));
  root.is_some_and(|root| scopes.scope(definition.scope).node == root.id())
    && is_module(context.db(), context.file())
}
