//! Module recognition and static option definitions.

use std::{fmt, sync::Arc};

use nixon::{
  ElementId,
  Node,
  TextRange,
  ast::{Apply, AstNode, AttributeComponent, AttributeEntry, AttributeSet, Expression, Lambda},
};

use crate::{
  Db,
  SourceFile,
  parse,
  resolve::unparenthesise,
  syntax::body_chain,
  types::{Root, eval},
};

/// Yields recorded arguments for an empty module, or none for unknown contexts.
pub fn default_arguments(context: &str) -> impl Iterator<Item = &'static str> {
  include_str!("data/module-arguments.tsv")
    .lines()
    .filter_map(|row| row.split_once('\t'))
    .find(|(key, _)| *key == context)
    .into_iter()
    .flat_map(|(_, names)| names.split_whitespace())
}

/// The attributes of a module the module system reads itself.
pub const RESERVED: &[&str] = &[
  "imports",
  "_file",
  "key",
  "disabledModules",
  "_class",
  "freeformType",
  "_module",
];

/// One step of an option path as written in a module.
///
/// [`eval::resolve`] turns such a path into one of the evaluated options.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Segment {
  Name(String),
  /// A name only evaluation knows, as its source text: `${name}`.
  Dynamic(String),
  /// An element of a list.
  Item,
}

impl Segment {
  /// Returns the name, if the source spells it out.
  #[must_use]
  pub fn name(&self) -> Option<&str> {
    match self {
      Self::Name(name) => Some(name),
      Self::Dynamic(_) | Self::Item => None,
    }
  }
}

impl fmt::Display for Segment {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(match self {
      Self::Name(text) | Self::Dynamic(text) => text,
      Self::Item => "[]",
    })
  }
}

/// Joins `path` by dots, as messages show it.
#[must_use]
pub fn dotted(path: &[Segment]) -> String {
  path
    .iter()
    .map(Segment::to_string)
    .collect::<Vec<_>>()
    .join(".")
}

/// Reads one component of an attribute path.
#[must_use]
pub fn segment(component: AttributeComponent<'_, '_>) -> Segment {
  if let Some(name) = component.static_name() {
    return Segment::Name(name.into_owned());
  }
  let text = match component {
    AttributeComponent::Interpolation(name) => name.syntax().text(),
    _ => "",
  }
  .trim();
  let shown = !text.is_empty() && text.len() <= 32 && !text.contains('\n');
  Segment::Dynamic(if shown { text } else { "${…}" }.to_owned())
}

/// The bindings of one set of definitions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Block {
  /// The set.
  pub set:      ElementId,
  /// The enclosing lambda, if any; its body is always treated as a module.
  pub lambda:   Option<ElementId>,
  /// Whether this block is an element of a list.
  pub item:     bool,
  pub bindings: Vec<Definition>,
}

/// One binding of a [`Block`].
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Definition {
  /// The components of its attribute path, at least one.
  pub path:   Vec<(TextRange, Segment)>,
  /// The sets its value consists of.
  pub values: Vec<Block>,
}

impl Definition {
  fn starts_with(&self, names: &[&str]) -> bool {
    self
      .path
      .first()
      .and_then(|(_, segment)| segment.name())
      .is_some_and(|name| names.contains(&name))
  }
}

impl Block {
  // Such a module defines options below `config` only.
  fn is_full(&self) -> bool {
    self
      .bindings
      .iter()
      .any(|binding| binding.starts_with(&["config", "options"]))
  }
}

/// Collects what `file` defines as written, taking its root as a module.
///
/// Follows nested sets, lists, inline modules and recognised wrappers such as
/// `mkIf`. Without evaluation it is unknown which nested attribute sets are
/// submodules; [`definitions`] resolves that using evaluated option types.
#[salsa::tracked(returns(clone))]
pub fn syntax(db: &dyn Db, file: SourceFile) -> Option<Arc<Block>> {
  let parsed = parse(db, file);
  let root = parsed.root().child_nodes().next()?;
  let (set, lambda) = module_set(root);
  Some(Arc::new(block((db, file), set?, lambda, false)))
}

/// One attribute name of a binding in a module's definitions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OptionKey {
  /// The range of the attribute path component.
  pub range: TextRange,
  /// The option path up to and including this component.
  pub path:  Arc<[Segment]>,
  /// The range of the binding's names that are definitions, from the
  /// first (after `config.` in a full module) to the last.
  pub names: TextRange,
  /// The index in [`OptionKey::path`] of the first of those names.
  pub first: usize,
}

/// Where a module defines options.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Definitions {
  /// Every static attribute name, outer ones before inner ones, in
  /// source order.
  pub keys: Vec<OptionKey>,
  /// The sets whose bindings define options, with the option path their
  /// bindings start at.
  pub sets: Vec<(ElementId, Arc<[Segment]>)>,
}

impl Definitions {
  /// Returns the option path the bindings of the set `node` start at.
  #[must_use]
  pub fn set_path(&self, node: ElementId) -> Option<&Arc<[Segment]>> {
    self
      .sets
      .iter()
      .find_map(|(set, path)| (*set == node).then_some(path))
  }
}

/// Collects option definitions without checking [`is_module`].
///
/// Modules with `config` or `options` define options under `config`.
/// Shorthand modules use top-level bindings except [`RESERVED`] names. The
/// evaluated option types tell which nested sets are modules in turn.
#[salsa::tracked(returns(clone))]
pub fn definitions(db: &dyn Db, file: SourceFile) -> Arc<Definitions> {
  let mut found = Definitions::default();
  if let Some(root) = syntax(db, file) {
    module_definitions(db, &root, &[], &mut found);
  }
  Arc::new(found)
}

fn module_definitions(db: &dyn Db, module: &Block, path: &[Segment], found: &mut Definitions) {
  if module.is_full() {
    for binding in &module.bindings {
      if binding.starts_with(&["config"]) {
        binding_definitions(db, binding, 1, path, found);
      }
    }
  } else {
    found.sets.push((module.set, path.into()));
    for binding in &module.bindings {
      if !binding.starts_with(RESERVED) {
        binding_definitions(db, binding, 0, path, found);
      }
    }
  }
}

fn binding_definitions(
  db: &dyn Db,
  binding: &Definition,
  skip: usize,
  path: &[Segment],
  found: &mut Definitions,
) {
  let components = &binding.path[skip..];
  let first = path.len();
  let mut path = path.to_vec();
  if let (Some((head, _)), Some((last, _))) = (components.first(), components.last()) {
    let names = TextRange::new(head.start(), last.end());
    for (range, segment) in components {
      path.push(segment.clone());
      if segment.name().is_some() {
        found.keys.push(OptionKey {
          range: *range,
          path: path.as_slice().into(),
          names,
          first,
        });
      }
    }
  }
  for value in &binding.values {
    if value.item {
      path.push(Segment::Item);
    }
    value_definitions(db, value, &path, found);
    if value.item {
      path.pop();
    }
  }
}

fn value_definitions(db: &dyn Db, value: &Block, path: &[Segment], found: &mut Definitions) {
  let submodule = eval::resolve(db, Root::Config, path.into())
    .and_then(|resolved| eval::submodule(db, Root::Config, resolved));
  if value.lambda.is_some() {
    // Elsewhere a function is a value like any other.
    if submodule.is_some() {
      module_definitions(db, value, path, found);
    }
  } else if submodule.is_some_and(|submodule| !submodule.shorthand_only) {
    module_definitions(db, value, path, found);
  } else {
    found.sets.push((value.set, path.into()));
    for binding in &value.bindings {
      binding_definitions(db, binding, 0, path, found);
    }
  }
}

/// Checks membership in the evaluated module graph when available.
///
/// Otherwise requires a function with `...` returning a set. It must
/// accept `config`, `options` or `modulesPath`, or return a set with
/// `imports`, `options` or `config`.
#[must_use]
pub fn is_module(db: &dyn Db, file: SourceFile) -> bool {
  if let Some(member) = eval::in_module_graph(db, file) {
    return member;
  }
  let parsed = parse(db, file);
  let Some(root) = parsed.root().child_nodes().next() else {
    return false;
  };
  let (set, lambda) = module_set(root);
  let (Some(set), Some(lambda)) = (set, lambda) else {
    return false;
  };
  let Some(pattern) = lambda.parameter_pattern() else {
    return false;
  };
  if !pattern.has_ellipsis() {
    return false;
  }
  let names_module = pattern.parameters().any(|parameter| {
    parameter
      .name()
      .is_some_and(|name| matches!(name.text(), "config" | "options" | "modulesPath"))
  });
  names_module
    || set.entries().any(|entry| {
      first_name(entry)
        .is_some_and(|name| matches!(name.as_ref(), "imports" | "options" | "config"))
    })
}

/// Returns the set a module-shaped expression yields, looking through
/// functions, `let`, `with`, `assert` and parentheses, and the outermost
/// function around it.
#[must_use]
pub fn module_set<'doc, 'src>(
  node: Node<'doc, 'src>,
) -> (Option<AttributeSet<'doc, 'src>>, Option<Lambda<'doc, 'src>>) {
  let mut lambda = None;
  for node in body_chain(node) {
    match Expression::cast(node) {
      Some(Expression::Lambda(inner)) => {
        lambda.get_or_insert(inner);
      },
      Some(Expression::AttributeSet(set)) => return (Some(set), lambda),
      _ => {},
    }
  }
  (None, lambda)
}

/// Returns the first attribute name of a binding.
#[must_use]
pub fn first_name<'a>(entry: AttributeEntry<'_, 'a>) -> Option<std::borrow::Cow<'a, str>> {
  let AttributeEntry::Binding(binding) = entry else {
    return None;
  };
  crate::syntax::first_name(binding)
}

fn block(
  source: (&dyn Db, SourceFile),
  set: AttributeSet<'_, '_>,
  lambda: Option<Lambda<'_, '_>>,
  item: bool,
) -> Block {
  let bindings = set.entries().filter_map(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return None;
    };
    let path = binding
      .path()?
      .components()
      .map(|component| (component.range(), segment(component)))
      .collect::<Vec<_>>();
    let mut values = Vec::new();
    if let Some(value) = binding.value() {
      collect_value(source, value.syntax(), false, &mut values);
    }
    (!path.is_empty()).then_some(Definition { path, values })
  });
  Block {
    set: set.syntax().id(),
    lambda: lambda.map(|lambda| lambda.syntax().id()),
    item,
    bindings: bindings.collect(),
  }
}

fn collect_value(
  source: (&dyn Db, SourceFile),
  node: Node<'_, '_>,
  item: bool,
  found: &mut Vec<Block>,
) {
  let node = unparenthesise(node);
  let body = match Expression::cast(node) {
    Some(Expression::AttributeSet(set)) => {
      found.push(block(source, set, None, item));
      return;
    },
    Some(Expression::Lambda(_)) => {
      if let (Some(set), lambda) = module_set(node) {
        found.push(block(source, set, lambda, item));
      }
      return;
    },
    Some(Expression::List(list)) if !item => {
      for element in list.items() {
        collect_value(source, element.syntax(), true, found);
      }
      return;
    },
    Some(Expression::LetIn(let_in)) => let_in.body(),
    Some(Expression::With(with)) => with.body(),
    Some(Expression::Assert(assert)) => assert.body(),
    Some(Expression::Apply(apply)) => {
      let Some(argument) = apply.argument() else {
        return;
      };
      match wrapper(source, apply.syntax(), 0, 12) {
        Some(false) => Some(argument),
        Some(true) => {
          if let Some(Expression::List(list)) = Expression::cast(unparenthesise(argument.syntax()))
          {
            for definition in list.items() {
              collect_value(source, definition.syntax(), item, found);
            }
          }
          return;
        },
        None => return,
      }
    },
    _ => None,
  };
  if let Some(body) = body {
    collect_value(source, body.syntax(), item, found);
  }
}

// Follow partial applications and aliases, including user-defined
// priorities such as `prefer = lib.mkOverride 75`. A merge takes a list.
fn wrapper(
  source: (&dyn Db, SourceFile),
  node: Node<'_, '_>,
  arity: usize,
  depth: u8,
) -> Option<bool> {
  let next = depth.checked_sub(1)?;
  let node = unparenthesise(node);
  if let Some(apply) = Apply::cast(node) {
    return wrapper(source, apply.function()?.syntax(), arity + 1, next);
  }
  let (db, file) = source;
  let origin = crate::origin::of(db, file, node.id());
  if let crate::origin::Origin::Local(id) = origin {
    let parsed = parse(db, file);
    let body = parsed.document().element(id)?.as_node()?;
    return Apply::cast(body).and_then(|_| wrapper(source, body, arity, next));
  }
  let name = match &origin {
    crate::origin::Origin::Package(path) | crate::origin::Origin::Parameter(path) => {
      let name = path.last()?;
      if path.len() != 1 && !origin.library("modules", name) {
        return None;
      }
      name.as_str()
    },
    _ => return None,
  };
  match (name, arity) {
    ("mkMerge", 1) => Some(true),
    ("mkIf" | "mkOverride" | "mkOrder", 2) => Some(false),
    (key, 1) if crate::library::for_file(db, file).wrappers.contains(key) => Some(false),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::Database;

  fn keys(text: &str) -> Vec<String> {
    let mut db = Database::new();
    let file = db.set_file("/module/test.nix", text);
    definitions(&db, file)
      .keys
      .iter()
      .map(|key| dotted(&key.path))
      .collect()
  }

  #[test]
  fn finds_definitions() {
    assert_eq!(
      keys(
        "{ lib, ... }: { imports = [ ]; a.b = 1; c = lib.mkIf true { d = 2; }; e = lib.mkMerge [ \
         { f = 1; } ]; ${x} = { g = 1; }; }"
      ),
      ["a", "a.b", "c", "c.d", "e", "e.f", "${x}.g"]
    );
    assert_eq!(
      keys("{ config, ... }: { options.x = 1; config = { y.z = true; }; config.w = 1; }"),
      ["y", "y.z", "w"]
    );
  }

  #[test]
  fn recognises_modules() {
    let module = |text: &str| {
      let mut db = Database::new();
      let file = db.set_file("/module/test.nix", text);
      is_module(&db, file)
    };
    assert!(module("{ config, ... }: { }"));
    assert!(module("{ pkgs, ... }: { imports = [ ]; }"));
    assert!(!module("{ pkgs, ... }: { a = 1; }"));
    assert!(!module("{ config }: { }"));
    assert!(!module("{ a = 1; }"));
  }
}
