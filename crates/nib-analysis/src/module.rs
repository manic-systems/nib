//! Module recognition and static option definitions.

use std::sync::Arc;

use nixon::{
  ElementId,
  Node,
  TextRange,
  ast::{Apply, AstNode, AttributeEntry, AttributeSet, Binding, Expression, Lambda},
};

use crate::{Db, SourceFile, parse, resolve::unparenthesise, syntax::body_chain, types::reflect};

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

/// One attribute name of a binding in a module's definitions.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OptionKey {
  /// The range of the attribute path component.
  pub range: TextRange,
  /// The option path up to and including this component.
  pub path:  Arc<[String]>,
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
  pub sets: Vec<(ElementId, Arc<[String]>)>,
}

impl Definitions {
  /// Returns the option path the bindings of the set `node` start at.
  #[must_use]
  pub fn set_path(&self, node: ElementId) -> Option<&Arc<[String]>> {
    self
      .sets
      .iter()
      .find_map(|(set, path)| (*set == node).then_some(path))
  }
}

/// Collects option definitions without checking [`is_module`].
///
/// Modules with `config` or `options` define options under `config`.
/// Shorthand modules use top-level bindings except [`RESERVED`] names.
/// Nested sets and recognised wrappers such as `mkIf` preserve the path.
#[salsa::tracked(returns(clone))]
pub fn definitions(db: &dyn Db, file: SourceFile) -> Arc<Definitions> {
  let parsed = parse(db, file);
  let mut found = Definitions::default();
  let source = (db, file);
  if let Some(set) = parsed
    .root()
    .child_nodes()
    .next()
    .and_then(|root| module_set(root).0)
  {
    let full = set
      .entries()
      .any(|entry| first_name(entry).is_some_and(|name| name == "config" || name == "options"));
    if full {
      for entry in set.entries() {
        let AttributeEntry::Binding(binding) = entry else {
          continue;
        };
        if first_name(entry).as_deref() == Some("config") {
          collect_binding(source, binding, 1, &[], &mut found);
        }
      }
    } else {
      collect_set(source, set, &[], true, &mut found);
    }
  }
  Arc::new(found)
}

/// Checks membership in the evaluated module graph when available.
///
/// Otherwise requires a function with `...` returning a set. It must
/// accept `config`, `options` or `modulesPath`, or return a set with
/// `imports`, `options` or `config`.
#[must_use]
pub fn is_module(db: &dyn Db, file: SourceFile) -> bool {
  if let Some(member) = reflect::in_module_graph(db, file.path(db)) {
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

// Reserved names are special only at the top of a shorthand module.
fn collect_set(
  source: (&dyn Db, SourceFile),
  set: AttributeSet<'_, '_>,
  path: &[String],
  top: bool,
  found: &mut Definitions,
) {
  found.sets.push((set.syntax().id(), path.into()));
  for entry in set.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    if top && first_name(entry).is_some_and(|name| RESERVED.contains(&name.as_ref())) {
      continue;
    }
    collect_binding(source, binding, 0, path, found);
  }
}

fn collect_binding(
  source: (&dyn Db, SourceFile),
  binding: Binding<'_, '_>,
  skip: usize,
  path: &[String],
  found: &mut Definitions,
) {
  let Some(attributes) = binding.path() else {
    return;
  };
  let components = attributes.components().skip(skip).collect::<Vec<_>>();
  // `config = { ... };` in a full module has no names of its own.
  let names = match (components.first(), components.last()) {
    (Some(head), Some(last)) => TextRange::new(head.range().start(), last.range().end()),
    _ => attributes.syntax().range(),
  };
  let first = path.len();
  let mut path = path.to_vec();
  for component in components {
    // A dynamic name hides what it and everything below it define.
    let Some(name) = component.static_name() else {
      return;
    };
    path.push(name.into_owned());
    found.keys.push(OptionKey {
      range: component.range(),
      path: path.as_slice().into(),
      names,
      first,
    });
  }
  if let Some(value) = binding.value() {
    collect_value(source, value.syntax(), &path, found);
  }
}

fn collect_value(
  source: (&dyn Db, SourceFile),
  node: Node<'_, '_>,
  path: &[String],
  found: &mut Definitions,
) {
  let node = unparenthesise(node);
  match Expression::cast(node) {
    Some(Expression::AttributeSet(set)) => {
      collect_set(source, set, path, false, found);
    },
    Some(Expression::LetIn(let_in)) => {
      if let Some(body) = let_in.body() {
        collect_value(source, body.syntax(), path, found);
      }
    },
    Some(Expression::With(with)) => {
      if let Some(body) = with.body() {
        collect_value(source, body.syntax(), path, found);
      }
    },
    Some(Expression::Apply(apply)) => {
      let Some(argument) = apply.argument().map(AstNode::syntax) else {
        return;
      };
      let Some(merge) = wrapper(source, apply.syntax(), 0, 12) else {
        return;
      };
      if merge {
        if let Some(Expression::List(list)) = Expression::cast(unparenthesise(argument)) {
          for item in list.items() {
            collect_value(source, item.syntax(), path, found);
          }
        }
      } else {
        collect_value(source, argument, path, found);
      }
    },
    _ => {},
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
      .map(|key| key.path.join("."))
      .collect()
  }

  #[test]
  fn finds_definitions() {
    assert_eq!(
      keys(
        "{ lib, ... }: { imports = [ ]; a.b = 1; c = lib.mkIf true { d = 2; }; e = lib.mkMerge [ \
         { f = 1; } ]; ${x} = { g = 1; }; }"
      ),
      ["a", "a.b", "c", "c.d", "e", "e.f"]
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
