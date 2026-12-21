//! Resolve selections such as `config.services.web.enable` through reflected
//! types. Recognise bare option keys only in module definitions.

use std::fmt::Write as _;

use nib_analysis::{
  Database,
  SourceFile,
  module::{definitions, is_module},
  nixon::{
    Element,
    TextRange,
    TokenNode,
    ast::{AstNode as _, AttributePath, Inherit, Select},
  },
  scope::{Reference, Resolution},
  syntax::{component_range, inherit_source},
  types::{Field, Lazy, Name, Root, reflect, type_of},
};
use nib_eval::query::{
  options::{OptionDetail, OptionInfo},
  packages::PackageDetail,
};

use crate::{
  evaluation::Evaluated,
  ide::{cursor::Analysis, with_namespace},
};

const MAX_DEFINITIONS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Subject {
  Option(Vec<String>),
  Package(Vec<String>),
}

/// Returns the field `token`, an attribute name after `.` in a selection
/// or `?`, selects, when the type of the value it is selected from has it.
#[must_use]
pub(crate) fn selected_field(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<Field> {
  let path = AttributePath::cast(token.parent())?;
  let found = super::path_attribute(db, file, path, token.range())?;
  (!found.key).then(|| found.field().cloned())?
}

#[must_use]
pub(crate) fn field_subject(field: &Field) -> Option<Subject> {
  match &field.value {
    Lazy::Reflect(Root::Config, path) => Some(Subject::Option(path.to_vec())),
    Lazy::Reflect(Root::Packages, path) => Some(Subject::Package(path.to_vec())),
    _ => None,
  }
}

#[must_use]
pub(crate) fn packages_in(
  db: &Database,
  file: SourceFile,
  analysis: &Analysis,
  range: TextRange,
) -> Vec<(TextRange, Vec<String>)> {
  let mut found = analysis
    .map
    .references_in(range)
    .filter_map(|reference| with_package(db, file, analysis, reference))
    .collect::<Vec<_>>();
  for node in analysis
    .parsed
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .filter(|node| node.range().intersect(range).is_some())
  {
    if let Some(select) = Select::cast(node) {
      found.extend(select_package(db, file, select, range));
    } else if let Some(inherit) = Inherit::cast(node) {
      inherit_packages(db, file, inherit, range, &mut found);
    }
  }
  found
}

fn package_path(field: &Field) -> Option<Vec<String>> {
  match &field.value {
    Lazy::Reflect(Root::Packages, path) => Some(path.to_vec()),
    _ => None,
  }
}

fn with_package(
  db: &Database,
  file: SourceFile,
  analysis: &Analysis,
  reference: &Reference,
) -> Option<(TextRange, Vec<String>)> {
  let Resolution::With(withs) = &reference.resolution else {
    return None;
  };
  let is_select_base = analysis.node(reference.element).is_some_and(|node| {
    node
      .parent()
      .and_then(Select::cast)
      .and_then(Select::value)
      .is_some_and(|value| value.syntax().id() == node.id())
  });
  if is_select_base {
    return None;
  }
  for with in withs {
    let namespace = with_namespace(db, file, &analysis.map, *with);
    if let Some(field) = namespace.field(&reference.name) {
      return Some((reference.range, package_path(field)?));
    }
    if !namespace.lacks(&reference.name) {
      return None;
    }
  }
  None
}

fn select_package(
  db: &Database,
  file: SourceFile,
  select: Select<'_, '_>,
  range: TextRange,
) -> Option<(TextRange, Vec<String>)> {
  let mut current = type_of(db, file, select.value()?.syntax().id());
  let mut components = select.path()?.components().peekable();
  while let Some(component) = components.next() {
    let name = component.static_name()?;
    if components.peek().is_none() {
      let target = component.range();
      return range
        .contains_range(target)
        .then(|| package_path(current.field(&name)?))
        .flatten()
        .map(|path| (target, path));
    }
    current = current.attribute(db, &name);
  }
  None
}

fn inherit_packages(
  db: &Database,
  file: SourceFile,
  inherit: Inherit<'_, '_>,
  range: TextRange,
  out: &mut Vec<(TextRange, Vec<String>)>,
) {
  let Some(source) = inherit_source(inherit) else {
    return;
  };
  let namespace = type_of(db, file, source.id());
  out.extend(inherit.attributes().filter_map(|component| {
    let target = component_range(component);
    if !range.contains_range(target) {
      return None;
    }
    let name = component.static_name()?;
    Some((target, package_path(namespace.field(&name)?)?))
  }));
}

/// Returns the option a key of a module's definitions names, with the
/// key's range, when it names an option.
#[must_use]
pub(crate) fn option_key(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<(TextRange, Vec<String>)> {
  let found = definitions(db, file);
  let key = found
    .keys
    .iter()
    .find(|key| key.range.contains_range(token.range()))?;
  if !is_module(db, file) {
    return None;
  }
  let path = key.path.to_vec();
  matches!(
    reflect::name(db, Root::Config, &path),
    Some(Name::Option { .. } | Name::Namespace)
  )
  .then_some((key.range, path))
}

#[must_use]
pub(crate) fn subject_at(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<Subject> {
  selected_field(db, file, token)
    .as_ref()
    .and_then(field_subject)
    .or_else(|| option_key(db, file, token).map(|(_, path)| Subject::Option(path)))
}

#[must_use]
pub(crate) fn hover_lines(db: &Database, view: &Evaluated, subject: &Subject) -> Vec<String> {
  match subject {
    Subject::Option(path) => {
      if view.option(path).is_none() {
        return Vec::new();
      }
      view
        .option_detail(path)
        .map_or_else(pending, |detail| option_lines(&detail.value))
    },
    Subject::Package(path) => {
      let mut lines = Vec::new();
      if let Some(Name::Package {
        alias: true,
        alias_of,
      }) = reflect::name(db, Root::Packages, path)
      {
        lines.push(alias_of.map_or_else(
          || "**alias**".to_owned(),
          |of| format!("**alias** of `{of}`"),
        ));
      }
      lines.extend(
        view
          .package_detail(path)
          .map_or_else(pending, |detail| package_lines(&detail.value)),
      );
      lines
    },
  }
}

fn pending() -> Vec<String> {
  vec!["*being evaluated*".to_owned()]
}

fn option_lines(detail: &OptionDetail) -> Vec<String> {
  let mut lines = Vec::new();
  match &detail.value {
    Ok(Some(value)) => lines.push(format!("value: `{value}`")),
    Ok(None) => lines.push("value: not defined".to_owned()),
    Err(failure) => lines.push(format!("value unavailable: {failure}")),
  }
  if let Ok(definitions) = &detail.definitions
    && !definitions.is_empty()
  {
    let mut text = String::from("defined in:");
    for definition in definitions.iter().take(MAX_DEFINITIONS) {
      let _ = write!(
        text,
        "\n- `{}`: `{}`",
        definition.file.display(),
        definition.value
      );
    }
    if definitions.len() > MAX_DEFINITIONS {
      let _ = write!(text, "\n- and {} more", definitions.len() - MAX_DEFINITIONS);
    }
    lines.push(text);
  }
  lines
}

fn package_lines(detail: &PackageDetail) -> Vec<String> {
  let info = match &detail.value {
    Ok(info) => info,
    Err(failure) => return vec![format!("evaluation failed: {failure}")],
  };
  let mut lines = Vec::new();
  let mut header = info.name.clone().unwrap_or_else(|| detail.path.join("."));
  if let Some(version) = &info.version
    && !header.ends_with(version.as_str())
  {
    let _ = write!(header, " {version}");
  }
  lines.push(format!("package `{header}`"));
  let flags = [
    (info.broken, "broken"),
    (info.insecure, "insecure"),
    (info.unfree, "unfree"),
    (
      info.available == Some(false),
      "not available on this platform",
    ),
  ]
  .into_iter()
  .filter_map(|(set, flag)| set.then_some(flag))
  .collect::<Vec<_>>();
  if !flags.is_empty() {
    lines.push(format!("**{}**", flags.join(", ")));
  }
  for vulnerability in &info.known_vulnerabilities {
    lines.push(format!("vulnerability: {vulnerability}"));
  }
  if let Some(description) = &info.description {
    lines.push(description.clone());
  }
  lines
}

/// Returns the declarations of an option as files and lines from 1.
#[must_use]
pub(crate) fn declarations(info: &OptionInfo) -> Vec<(std::path::PathBuf, u32)> {
  info
    .declarations
    .iter()
    .map(|declaration| (declaration.file.clone(), declaration.line.unwrap_or(1)))
    .collect()
}
