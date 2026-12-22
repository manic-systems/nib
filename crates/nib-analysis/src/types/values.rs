//! Resolving syntax that reads a `context.nix` value back to its root and
//! path, including arguments evaluation supplies to a file.

use std::{collections::BTreeSet, sync::Arc};

use nixon::{
  Element,
  ElementId,
  Node,
  SyntaxKind,
  ast::{AstNode as _, Inherit, Select},
};

use super::{
  Root,
  bounds::MAX_PATH_HOPS,
  doc::declared_type,
  eval,
  infer::root_expr,
  model::{Expr, Type},
};
use crate::{
  Db,
  SourceFile,
  parse,
  resolve::unparenthesise,
  scope::{Definition, DefinitionId, DefinitionKind, SiteKind},
  scopes,
  syntax::{body_chain, inherit_source},
};

/// Resolves `node` (an expression or `inherit` attribute) to a `(Root, path)`
/// pair when it traces back to a `context.nix` argument via static attribute
/// selections, even before that value has been probed.
#[must_use]
pub fn value_of(db: &dyn Db, file: SourceFile, node: ElementId) -> Option<(Root, Arc<[String]>)> {
  value_within(db, file, node, MAX_PATH_HOPS)
}

/// Returns the value of a definition, as [`value_of`] does of an expression.
#[must_use]
pub fn value_of_definition(
  db: &dyn Db,
  file: SourceFile,
  id: DefinitionId,
) -> Option<(Root, Arc<[String]>)> {
  value_of_name(db, file, id, MAX_PATH_HOPS)
}

/// Returns all `context.nix` value paths in `file` whose attributes are
/// accessed, so probing them provides types for downstream expressions.
#[must_use]
pub fn values_in(db: &dyn Db, file: SourceFile) -> BTreeSet<(Root, Arc<[String]>)> {
  let Some(arguments) = eval::arguments(db, file) else {
    return BTreeSet::new();
  };
  let parsed = parse(db, file);
  let read = parsed
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .filter_map(|node| {
      if let Some(inherit) = Inherit::cast(node) {
        return value_of(db, file, inherit_source(inherit)?.id());
      }
      let (root, path) = value_of(db, file, Select::cast(node)?.syntax().id())?;
      let (_, holder) = path.split_last()?;
      Some((root, holder.into()))
    });
  arguments
    .values
    .iter()
    .map(|root| (*root, Arc::default()))
    .chain(read)
    .collect()
}

fn value_within(
  db: &dyn Db,
  file: SourceFile,
  node: ElementId,
  hops: u32,
) -> Option<(Root, Arc<[String]>)> {
  // Most files have none.
  eval::arguments(db, file)?;
  let hops = hops.checked_sub(1)?;
  let parsed = parse(db, file);
  let element = parsed.document().element(node)?;
  let node = element.as_node().map(unparenthesise);
  let map = scopes(db, file);
  let id = node.map_or_else(|| element.id(), Node::id);
  if let Some(reference) = map.reference_by_element(id) {
    return value_of_name(db, file, reference.definition()?, hops);
  }
  let select = Select::cast(node?)?;
  let base = value_within(db, file, select.value()?.syntax().id(), hops)?;
  select
    .path()?
    .components()
    .try_fold(base, |base, component| {
      Some(below(base, &component.static_name()?))
    })
}

fn value_of_name(
  db: &dyn Db,
  file: SourceFile,
  id: DefinitionId,
  hops: u32,
) -> Option<(Root, Arc<[String]>)> {
  let map = scopes(db, file);
  let definition = map.definition(id);
  if let Some(value) = definition.bound_value() {
    return value_within(db, file, value, hops);
  }
  let site = definition.first_site();
  match site.kind {
    SiteKind::Inherit {
      source: Some(source),
    } => {
      let base = value_within(db, file, source, hops)?;
      Some(below(base, &definition.name))
    },
    SiteKind::Inherit { source: None } => {
      let outer = map
        .reference_at(site.name_range.start())
        .filter(|reference| reference.range == site.name_range)?;
      value_within(db, file, outer.element, hops)
    },
    SiteKind::Parameter | SiteKind::NamedParameter { .. } => {
      let node = if matches!(site.kind, SiteKind::Parameter) {
        site.node
      } else {
        let parsed = parse(db, file);
        let parameter = parsed.document().element(site.node)?.as_node()?;
        parameter.parent()?.parent()?.id()
      };
      given(db, Expr { file, node }, definition)
    },
    SiteKind::Binding { .. } => None,
  }
}

fn below((root, path): (Root, Arc<[String]>), name: &str) -> (Root, Arc<[String]>) {
  (
    root,
    path
      .iter()
      .cloned()
      .chain(std::iter::once(name.to_owned()))
      .collect(),
  )
}

/// Returns the evaluated argument root for `lambda` when it is the file's root
/// function or a curried function returned by it ([`eval::arguments`]).
#[must_use]
pub fn value_of_argument(db: &dyn Db, lambda: Expr) -> Option<(Root, Arc<[String]>)> {
  let arguments = eval::arguments(db, lambda.file)?;
  let index = root_position(db, lambda)?;
  if arguments.directory && declared_argument(db, lambda, index).is_some() {
    return None;
  }
  arguments
    .values
    .get(index)
    .map(|root| (*root, Arc::default()))
}

// Curried parameter index of `lambda` in the file's top-level function chain.
fn root_position(db: &dyn Db, lambda: Expr) -> Option<usize> {
  let parsed = parse(db, lambda.file);
  let root = parsed.root().child_nodes().next()?;
  body_chain(root)
    .filter(|node| node.kind() == SyntaxKind::Lambda)
    .position(|node| node.id() == lambda.node)
}

// The declared type of the argument at `index` of the file's root function.
fn declared_argument(db: &dyn Db, lambda: Expr, index: usize) -> Option<Type> {
  let root = root_expr(db, lambda.file)?;
  let declared = declared_type(db, lambda.file, root.node)?;
  let signature = declared.as_function()?.signature.as_ref()?;
  let argument = signature.parameters.get(index)?.clone();
  (!matches!(argument, Type::Unknown | Type::Var(_))).then_some(argument)
}

// The type of a parameter by the doc comment of the file.
pub(super) fn declared_parameter(
  db: &dyn Db,
  lambda: Expr,
  definition: &Definition,
) -> Option<Type> {
  let index = root_position(db, lambda)?;
  let argument = declared_argument(db, lambda, index)?;
  let ty = if definition.kind == DefinitionKind::NamedParameter {
    argument.attribute(db, &definition.name)
  } else {
    argument
  };
  (!matches!(ty, Type::Unknown | Type::Var(_))).then_some(ty)
}

// Falls back to static inference when the evaluated argument set lacks this
// parameter, or when a type comment takes precedence over a directory entry.
pub(super) fn given(
  db: &dyn Db,
  lambda: Expr,
  definition: &Definition,
) -> Option<(Root, Arc<[String]>)> {
  let arguments = eval::arguments(db, lambda.file)?;
  if arguments.directory && declared_parameter(db, lambda, definition).is_some() {
    return None;
  }
  let root = *arguments.values.get(root_position(db, lambda)?)?;
  let path = Arc::default();
  if definition.kind != DefinitionKind::NamedParameter {
    return Some((root, path));
  }
  let names = eval::names(db, root, Arc::clone(&path));
  let lacks = names.is_some_and(|names| !names.iter().any(|name| **name == *definition.name));
  (!lacks).then(|| below((root, path), &definition.name))
}
