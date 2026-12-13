//! Flake declarations, lock graphs and source trees.

pub mod lock;

use std::{
  collections::BTreeSet,
  path::{Path, PathBuf},
  sync::Arc,
};

use nixon::{
  ElementId,
  TextRange,
  ast::{AstNode as _, AttributeEntry, AttributePath, AttributeSet, Binding, Lambda},
};

use crate::{
  Db,
  FileStatus,
  Parsed,
  SourceFile,
  index::summary,
  resolve::{normalise, resolve_import, unparenthesise},
  syntax::{component_range, is_recursive_set, literal_string, trimmed_range},
};

/// Returns whether `path` is a `flake.nix`.
#[must_use]
pub fn is_flake(path: &Path) -> bool {
  path.file_name().is_some_and(|name| name == "flake.nix")
}

/// One input declared in `inputs`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Declaration {
  pub name:       String,
  /// From the first binding declaring it to the end of the last:
  /// `inputs.a.url = ...;` and `inputs.a.flake = false;` are one input.
  pub range:      TextRange,
  /// The range of the input's name in its first binding.
  pub name_range: TextRange,
  /// The bindings declaring it, in source order.
  pub sites:      Vec<DeclarationSite>,
}

impl Declaration {
  /// Finds a direct field in dotted or nested input declarations.
  #[must_use]
  pub fn field_range(&self, parsed: &Parsed, name: &str) -> Option<TextRange> {
    self.sites.iter().find_map(|site| {
      let binding = Binding::cast(parsed.document().element(site.binding)?.as_node()?)?;
      let mut tail = binding.path()?.components().skip(site.name_index + 1);
      if let Some(field) = tail.next() {
        return (field.static_name()? == name && tail.next().is_none())
          .then(|| trimmed_range(binding.syntax()));
      }
      let set = AttributeSet::cast(unparenthesise(binding.value()?.syntax()))?;
      Some(trimmed_range(crate::callee::binding(set, name)?.syntax()))
    })
  }
}

/// One binding declaring an input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DeclarationSite {
  pub binding:    ElementId,
  /// Which component of the binding's path is the input's name: 1 in
  /// `inputs.a.url = ...;`, 0 in `inputs = { a.url = ...; };`.
  pub name_index: usize,
}

/// Returns the root attribute set of a `flake.nix`, if present.
fn root_set(parsed: &Parsed) -> Option<AttributeSet<'_, '_>> {
  parsed
    .root()
    .child_nodes()
    .next()
    .map(unparenthesise)
    .and_then(AttributeSet::cast)
}

/// Lists declared inputs in source order, grouping dotted and nested bindings.
#[must_use]
pub fn declarations(parsed: &Parsed) -> Vec<Declaration> {
  let mut found = Vec::<Declaration>::new();
  let Some(root) = root_set(parsed) else {
    return found;
  };
  let mut add = |binding: Binding<'_, '_>, name_index: usize| {
    let Some(component) = binding
      .path()
      .and_then(|path| path.components().nth(name_index))
    else {
      return;
    };
    let Some(name) = component.static_name() else {
      return;
    };
    let range = trimmed_range(binding.syntax());
    let site = DeclarationSite {
      binding: binding.syntax().id(),
      name_index,
    };
    match found
      .iter_mut()
      .find(|declaration| declaration.name == name)
    {
      Some(declaration) => {
        declaration.range = declaration.range.cover(range);
        declaration.sites.push(site);
      },
      None => {
        found.push(Declaration {
          name: name.into_owned(),
          range,
          name_range: component_range(component),
          sites: vec![site],
        });
      },
    }
  };
  for entry in root.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    let names = static_path(binding);
    if names.first().map(String::as_str) != Some("inputs") {
      continue;
    }
    if names.len() > 1 {
      add(binding, 1);
      continue;
    }
    let Some(set) = binding
      .value()
      .map(|value| unparenthesise(value.syntax()))
      .and_then(AttributeSet::cast)
    else {
      continue;
    };
    for inner in set.entries() {
      if let AttributeEntry::Binding(inner) = inner
        && !static_path(inner).is_empty()
      {
        add(inner, 0);
      }
    }
  }
  found
}

/// A value with its flattened path relative to `inputs`. For example,
/// `inputs.a.inputs.b = { follows = "c"; };` yields `a.inputs.b.follows`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InputBinding {
  /// The names under `inputs`, outermost first.
  pub path:  Vec<String>,
  /// Absent for `inherit`.
  pub value: Option<ElementId>,
}

/// Flattens dotted and nested input bindings, skipping dynamic paths.
#[must_use]
pub fn input_bindings(parsed: &Parsed) -> Vec<InputBinding> {
  let mut found = Vec::new();
  if let Some(root) = root_set(parsed) {
    flatten(root, &[], &mut found);
  }
  found.retain(|binding| binding.path.first().is_some_and(|n| n == "inputs"));
  for binding in &mut found {
    binding.path.remove(0);
  }
  found
}

fn flatten(set: AttributeSet<'_, '_>, prefix: &[String], found: &mut Vec<InputBinding>) {
  for entry in set.entries() {
    match entry {
      AttributeEntry::Binding(binding) => {
        let Some(path) = binding.path() else {
          continue;
        };
        let names = static_path(binding);
        if names.len() != path.components().count() {
          continue;
        }
        let mut full = prefix.to_vec();
        full.extend(names);
        let value = binding.value().map(|value| unparenthesise(value.syntax()));
        match value.and_then(AttributeSet::cast) {
          Some(inner) if !is_recursive_set(inner) => {
            flatten(inner, &full, found);
          },
          _ => {
            found.push(InputBinding {
              path:  full,
              value: value.map(nixon::Node::id),
            });
          },
        }
      },
      AttributeEntry::Inherit(inherit) => {
        for component in inherit.attributes() {
          if let Some(name) = component.static_name() {
            let mut full = prefix.to_vec();
            full.push(name.into_owned());
            found.push(InputBinding {
              path:  full,
              value: None,
            });
          }
        }
      },
    }
  }
}

/// Returns the first component of each literal `follows` path.
/// Both `"nixpkgs"` and `"nixpkgs/lib"` refer to `nixpkgs`.
#[must_use]
pub fn followed_inputs(parsed: &Parsed) -> BTreeSet<String> {
  input_bindings(parsed)
    .into_iter()
    .filter(|binding| binding.path.last().is_some_and(|n| n == "follows"))
    .filter_map(|binding| literal_string(parsed.document().element(binding.value?)?.as_node()?))
    .filter_map(|target| {
      let first = target.split('/').next()?;
      (!first.is_empty()).then(|| first.to_owned())
    })
    .collect()
}

/// Returns the `outputs` function of `parsed`, a `flake.nix`.
#[must_use]
pub fn outputs_function(parsed: &Parsed) -> Option<Lambda<'_, '_>> {
  root_set(parsed)?.entries().find_map(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return None;
    };
    (static_path(binding) == ["outputs"])
      .then(|| Lambda::cast(unparenthesise(binding.value()?.syntax())))
      .flatten()
  })
}

/// Returns the leading static names of a binding's path.
fn static_path(binding: Binding<'_, '_>) -> Vec<String> {
  binding
    .path()
    .into_iter()
    .flat_map(AttributePath::components)
    .map_while(|component| component.static_name().map(std::borrow::Cow::into_owned))
    .collect()
}

/// Returns the lock file beside `flake`, a `flake.nix`, if it parses.
#[salsa::tracked(returns(clone))]
pub fn lock_file(db: &dyn Db, flake: SourceFile) -> Option<Arc<lock::LockFile>> {
  let path = flake.path(db).parent()?.join("flake.lock");
  let file = db.load(&path);
  if file.status(db) != FileStatus::Text {
    return None;
  }
  lock::parse(&file.text(db)).ok().map(Arc::new)
}

/// Returns the root of the Git repository holding `dir`: the nearest
/// directory with a `.git` entry (a directory, or a file for worktrees).
#[must_use]
pub fn git_root(db: &dyn Db, dir: &Path) -> Option<PathBuf> {
  dir
    .ancestors()
    .find(|ancestor| db.stat(&ancestor.join(".git")).status(db) != FileStatus::Missing)
    .map(Path::to_owned)
}

/// Returns the tree a flake in `dir` can see: its Git repository, whose
/// tracked files are all copied, or the flake's directory otherwise.
#[must_use]
pub fn source_root(db: &dyn Db, dir: &Path) -> PathBuf {
  git_root(db, dir).unwrap_or_else(|| dir.to_owned())
}

/// Returns the `flake.nix` files in the directories holding `path`,
/// nearest first.
#[must_use]
pub fn enclosing_flakes(db: &dyn Db, path: &Path) -> Vec<SourceFile> {
  path
    .ancestors()
    .skip(1)
    .map(|dir| dir.join("flake.nix"))
    .filter(|flake| db.stat(flake).status(db) == FileStatus::Text)
    .map(|flake| db.load(&flake))
    .filter(|flake| flake.status(db) == FileStatus::Text)
    .collect()
}

/// Returns `flake` and the files it reaches within [`source_root`].
/// Follows static imports and `.nix` path literals transitively, including
/// module lists such as `modules = [ ./host.nix ];`.
#[salsa::tracked(returns(clone))]
pub fn flake_code(db: &dyn Db, flake: SourceFile) -> Arc<BTreeSet<PathBuf>> {
  let mut seen = BTreeSet::new();
  let Some(dir) = flake.path(db).parent() else {
    return Arc::new(seen);
  };
  let root = source_root(db, dir);
  let mut pending = vec![flake];
  while let Some(file) = pending.pop() {
    if !seen.insert(file.path(db).clone()) {
      continue;
    }
    let summary = summary(db, file);
    for import in summary.imports.iter() {
      if import.path.starts_with(&root)
        && let Some(target) = resolve_import(db, &import.path)
      {
        pending.push(target);
      }
    }
    for literal in summary.paths.iter() {
      if literal.path.starts_with(&root)
        && literal.path.extension().is_some_and(|ext| ext == "nix")
        && db.stat(&literal.path).status(db) == FileStatus::Text
      {
        let target = db.load(&literal.path);
        if target.status(db) == FileStatus::Text {
          pending.push(target);
        }
      }
    }
  }
  Arc::new(seen)
}

/// Returns the nearest enclosing flake that reaches `file` via [`flake_code`].
#[salsa::tracked]
pub fn flake_of(db: &dyn Db, file: SourceFile) -> Option<SourceFile> {
  // Import targets are normalised, so the file's path must be too.
  let path = normalise(file.path(db));
  enclosing_flakes(db, &path)
    .into_iter()
    .find(|flake| flake_code(db, *flake).contains(&path))
}
