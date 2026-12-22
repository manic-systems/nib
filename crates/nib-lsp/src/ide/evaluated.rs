//! Resolve selections such as `config.services.web.enable` through evaluated
//! types. Recognise bare option keys only in module definitions.

use std::{fmt::Write as _, sync::Arc};

use nib_analysis::{
  Database,
  SourceFile,
  module::{Segment, definitions, is_module},
  nixon::{
    Element,
    ElementId,
    TextRange,
    TokenNode,
    ast::{AstNode as _, AttributePath, HasAttribute, Inherit, Select},
  },
  scope::{Reference, Resolution, ScopeMap},
  syntax::{component_range, inherit_source},
  types::{Field, Name, Root, ScopeId, ScopeRoot, eval, type_of, value_of, value_of_definition},
};
use nib_eval::query::{
  options::{OptionDetail, OptionInfo, is_placeholder},
  packages::PackageDetail,
  values::ValueDetail,
};

use crate::{
  Snapshot,
  ide::{cursor::Analysis, with_namespace},
};

const MAX_DEFINITIONS: usize = 8;

/// The package set and path of an evaluated package.
type Package = (Root, Arc<[String]>);

/// Returns the field `token` names, after `.` in a selection or `?`, or in
/// `inherit (source) ...;`, when the type of the value it is selected from
/// or inherited from has it.
#[must_use]
pub(crate) fn selected_field(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<Field> {
  if let Some(path) = AttributePath::cast(token.parent()) {
    let found = super::path_attribute(db, file, path, token.range())?;
    return (!found.key).then(|| found.field().cloned())?;
  }
  let inherit =
    Inherit::cast(token.parent()).or_else(|| token.parent().parent().and_then(Inherit::cast))?;
  let source = inherit_source(inherit)?;
  let component = inherit
    .attributes()
    .find(|component| component_range(*component).contains_range(token.range()))?;
  let name = component.static_name()?;
  type_of(db, file, source.id()).field(&name).cloned()
}

#[must_use]
pub(crate) fn packages_in(
  db: &Database,
  file: SourceFile,
  analysis: &Analysis,
  range: TextRange,
) -> Vec<(TextRange, Package)> {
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

fn with_package(
  db: &Database,
  file: SourceFile,
  analysis: &Analysis,
  reference: &Reference,
) -> Option<(TextRange, Package)> {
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
      return Some((reference.range, field.package_path(db)?));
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
) -> Option<(TextRange, Package)> {
  let path = select.path()?;
  let target = path.components().last()?.range();
  if !range.contains_range(target) {
    return None;
  }
  let found = super::path_attribute(db, file, path, target)?;
  Some((target, found.field()?.package_path(db)?))
}

fn inherit_packages(
  db: &Database,
  file: SourceFile,
  inherit: Inherit<'_, '_>,
  range: TextRange,
  out: &mut Vec<(TextRange, Package)>,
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
    Some((target, namespace.field(&name)?.package_path(db)?))
  }));
}

/// Returns the option a key of a module's definitions names, with the
/// key's range, in the first scope where it names one.
#[must_use]
pub(crate) fn option_key(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<(TextRange, Root, Arc<[String]>)> {
  if !is_module(db, file) {
    return None;
  }
  let found = definitions(db, file);
  // Ranges of names never overlap.
  found
    .keys
    .iter()
    .filter(|key| key.range.contains_range(token.range()))
    .filter_map(|key| {
      let path = eval::resolve(db, key.scope, Arc::clone(&key.path))?;
      Some((key.range, Root::Options(key.scope), path))
    })
    .find(|(_, root, path)| {
      matches!(
        eval::name(db, *root, Arc::clone(path)),
        Some(Name::Option { .. } | Name::Namespace)
      )
    })
}

/// Returns the scope and option path the bindings of the set `node` in a
/// module start at.
#[must_use]
pub(crate) fn option_set(
  db: &Database,
  file: SourceFile,
  node: ElementId,
) -> Option<(ScopeId, Arc<[Segment]>)> {
  if !is_module(db, file) {
    return None;
  }
  let found = definitions(db, file);
  let place = found.set(node)?;
  Some((place.scope, Arc::clone(&place.path)))
}

/// Returns the key that defines the option at `path` below `root` in `file`.
///
/// Placeholders of the option match any name, as names with interpolations
/// do.
#[must_use]
pub(crate) fn definition_key(
  db: &Database,
  file: SourceFile,
  root: Root,
  path: &[String],
) -> Option<TextRange> {
  let same = |defined: &[Segment]| {
    defined.len() == path.len()
      && defined.iter().zip(path).all(|(defined, option)| {
        is_placeholder(option)
          || matches!(defined, Segment::Dynamic(_))
          || defined.name() == Some(option)
      })
  };
  let found = definitions(db, file);
  found
    .keys
    .iter()
    .find(|key| (!found.known || Root::Options(key.scope) == root) && same(&key.path))
    .map(|key| key.range)
}

#[must_use]
pub(crate) fn subject_at(
  db: &Database,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<(Root, Arc<[String]>)> {
  selected_field(db, file, token)
    .and_then(|field| field.eval_path(db))
    .or_else(|| option_key(db, file, token).map(|(_, root, path)| (root, path)))
}

/// Returns the `context.nix` value `token` refers to in a selection, `inherit`,
/// reference or definition.
#[must_use]
pub(crate) fn value_at(
  db: &Database,
  file: SourceFile,
  map: &ScopeMap,
  token: TokenNode<'_, '_>,
) -> Option<(Root, Arc<[String]>)> {
  let range = token.range();
  if let Some(path) = AttributePath::cast(token.parent()) {
    let holder = path.syntax().parent()?;
    let base = Select::cast(holder)
      .and_then(Select::value)
      .or_else(|| HasAttribute::cast(holder).and_then(HasAttribute::value))?;
    let (root, start) = value_of(db, file, base.syntax().id())?;
    let mut names = start.to_vec();
    for component in path.components() {
      names.push(component.static_name()?.into_owned());
      if component.range().contains_range(range) {
        return Some((root, names.into()));
      }
    }
    return None;
  }
  let inherit =
    Inherit::cast(token.parent()).or_else(|| token.parent().parent().and_then(Inherit::cast));
  if let Some((inherit, source)) =
    inherit.and_then(|inherit| Some((inherit, inherit_source(inherit)?)))
    && let Some(name) = inherit
      .attributes()
      .find(|component| component_range(*component).contains_range(range))
      .and_then(|component| Some(component.static_name()?.into_owned()))
  {
    let (root, start) = value_of(db, file, source.id())?;
    return Some((root, start.iter().cloned().chain([name]).collect()));
  }
  if let Some(reference) = map
    .reference_at(range.start())
    .filter(|reference| reference.range == range)
  {
    return value_of(db, file, reference.element);
  }
  let definition = map
    .definition_at(range.start())
    .filter(|definition| definition.sites.iter().any(|site| site.name_range == range))?;
  value_of_definition(db, file, definition.id)
}

/// Formats hover lines for a probed value from [`value_at`], or empty if the
/// path does not exist or is a function.
#[must_use]
pub(crate) fn value_lines(detail: Option<&ValueDetail>) -> Vec<String> {
  match detail {
    None => pending(),
    // Its type and documentation say more.
    Some(Ok(info)) if info.kind == "lambda" => Vec::new(),
    Some(Ok(info)) => {
      info
        .text
        .iter()
        .map(|text| format!("value: `{text}`"))
        .collect()
    },
    Some(Err(failure)) => vec![format!("value unavailable: {failure}")],
  }
}

#[must_use]
pub(crate) fn hover_lines(
  snapshot: &Snapshot,
  file: SourceFile,
  root: ScopeRoot,
  path: &[String],
) -> Vec<String> {
  let db = &snapshot.db;
  match root {
    ScopeRoot::Options(_) => {
      let Some(view) = snapshot.evaluated(root) else {
        return Vec::new();
      };
      if view.option(root, path).is_none() {
        return Vec::new();
      }
      view
        .option_detail(root, path)
        .map_or_else(pending, |detail| option_lines(&detail.value))
    },
    ScopeRoot::Packages(_) => {
      let mut lines = Vec::new();
      if let Some(Name::Package {
        alias: true,
        alias_of,
      }) = eval::name(db, root.into(), path.into())
      {
        lines.push(alias_of.map_or_else(
          || "**alias**".to_owned(),
          |of| format!("**alias** of `{of}`"),
        ));
      }
      if let Some(view) = snapshot.evaluated(root) {
        lines.extend(
          view
            .package_detail(root, path)
            .map_or_else(pending, |detail| package_lines(&detail.value)),
        );
      }
      let _ = file;
      lines
    },
  }
}

fn pending() -> Vec<String> {
  vec!["*being evaluated*".to_owned()]
}

fn option_lines(detail: &OptionDetail) -> Vec<String> {
  let mut lines = Vec::new();
  if let Some(default) = &detail.default {
    lines.push(format!("default: `{default}`"));
  }
  if let Some(example) = &detail.example {
    lines.push(format!("example: `{example}`"));
  }
  match &detail.value {
    Some(Ok(value)) => lines.push(format!("value: `{value}`")),
    Some(Err(failure)) => lines.push(format!("value unavailable: {failure}")),
    None => {},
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
