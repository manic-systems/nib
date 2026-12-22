use std::{fmt::Write as _, sync::Arc};

use nib_analysis::{
  Db,
  module,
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
  let missing = package
    .known(context.db())
    .find_map(|(root, known)| (known == Some(Name::Missing)).then_some(root));
  let Some(root) = missing else {
    return;
  };
  let mut message = format!("unknown package `pkgs.{}`", package.name);
  let suggestion = eval::names(context.db(), root, Arc::default())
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
  let mut aliases = package.known(context.db()).map(|(_, known)| {
    match known {
      Some(Name::Package {
        alias: true,
        alias_of,
      }) => Some(alias_of),
      _ => None,
    }
  });
  // Every package set has to agree.
  let Some(Some(alias_of)) = aliases.next() else {
    return;
  };
  if aliases.any(|other| other.as_ref() != Some(&alias_of)) {
    return;
  }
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
  /// The package sets `pkgs` can be.
  roots:     Vec<Root>,
  name:      String,
  range:     TextRange,
  selection: TextRange,
}

impl Package {
  fn known(&self, db: &dyn Db) -> impl Iterator<Item = (Root, Option<Name>)> {
    self
      .roots
      .iter()
      .map(move |root| (*root, eval::name(db, *root, Arc::from([self.name.clone()]))))
  }
}

// Only trust the module parameter. An `or` fallback allows missing packages.
fn selected_package(context: &Context<'_>, node: Node<'_, '_>) -> Option<Package> {
  let select = Select::cast(node)?;
  if select.or_token().is_some() {
    return None;
  }
  let subject = select.value()?.syntax();
  if identifier_reference(subject)?.text() != "pkgs" {
    return None;
  }
  let roots = package_sets(context, subject)?;
  let component = select.path()?.components().next()?;
  let name = component.static_name()?.into_owned();
  let range = component.range();
  Some(Package {
    roots,
    name,
    range,
    selection: TextRange::new(trimmed_range(subject).start(), range.end()),
  })
}

fn package_sets(context: &Context<'_>, subject: Node<'_, '_>) -> Option<Vec<Root>> {
  let (db, file) = (context.db(), context.file());
  let scopes = context.scopes();
  let Resolution::Definition(id) = scopes.reference_by_element(subject.id())?.resolution else {
    return None;
  };
  let definition = scopes.definition(id);
  if definition.kind != DefinitionKind::NamedParameter
    || eval::file_scopes(db, file).modules.is_empty()
  {
    return None;
  }
  let lambda = scopes.scope(definition.scope).node;
  let mut roots = module::arguments(db, file, lambda, "pkgs")
    .into_iter()
    .map(|(root, _)| root)
    .collect::<Vec<_>>();
  roots.sort_unstable();
  roots.dedup();
  Some(roots)
}
