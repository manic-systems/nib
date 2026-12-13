//! Source-backed Nixpkgs library re-exports and module properties.

use std::{
  collections::{BTreeMap, BTreeSet},
  sync::{Arc, LazyLock},
};

use nixon::{
  Element,
  ast::{Apply, AstNode as _, Binding, Inherit, Select},
};

use crate::{
  Db,
  Parsed,
  SourceFile,
  callee::{dotted, single_name},
  parse,
  syntax::{inherit_source, last_name},
};

/// Top-level aliases and unary module wrappers, extracted from a checkout.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Library {
  /// Unqualified name to its defining library.
  pub exports:  BTreeMap<String, String>,
  /// Module property constructors that accept a value after partial
  /// application.
  pub wrappers: BTreeSet<String>,
}

impl Library {
  /// Extracts re-exports from `lib/default.nix` and wrappers from
  /// `lib/modules.nix`.
  #[must_use]
  pub fn read(lib: &Parsed, modules: &Parsed) -> Self {
    let mut result = Self::default();
    for inherit in lib
      .root()
      .descendants()
      .filter_map(Element::as_node)
      .filter_map(Inherit::cast)
    {
      let Some(path) = inherit_source(inherit)
        .and_then(Select::cast)
        .and_then(dotted)
      else {
        continue;
      };
      let [root, module] = path.as_slice() else {
        continue;
      };
      if root != "self" {
        continue;
      }
      for key in inherit
        .attributes()
        .filter_map(nixon::ast::AttributeComponent::static_name)
      {
        result.exports.insert(key.into_owned(), module.clone());
      }
    }
    for binding in modules
      .root()
      .descendants()
      .filter_map(Element::as_node)
      .filter_map(Binding::cast)
    {
      let Some((key, _)) = single_name(binding) else {
        continue;
      };
      if !key.starts_with("mk") {
        continue;
      }
      let Some(base) = binding
        .value()
        .and_then(|v| Apply::cast(v.syntax()))
        .and_then(Apply::function)
        .and_then(|v| last_name(v.syntax()))
      else {
        continue;
      };
      if matches!(base.as_str(), "mkOverride" | "mkOrder") {
        result.wrappers.insert(key.into_owned());
      }
    }
    result
  }
}

#[salsa::tracked(returns(clone))]
fn index(db: &dyn Db, lib: SourceFile, modules: SourceFile) -> Arc<Library> {
  Arc::new(Library::read(&parse(db, lib), &parse(db, modules)))
}

/// Reads the library visible to `file`. Falls back to the bundled snapshot
/// if either library source is unavailable.
#[must_use]
pub fn for_file(db: &dyn Db, file: SourceFile) -> Arc<Library> {
  static OFFLINE: LazyLock<Arc<Library>> = LazyLock::new(|| {
    let mut library = Library::default();
    for (module, names) in include_str!("data/library.tsv")
      .lines()
      .filter_map(|row| row.split_once('\t'))
    {
      for name in names.split_whitespace() {
        library.exports.insert(name.into(), module.into());
      }
    }
    library
      .wrappers
      .extend(include_str!("data/wrappers.txt").lines().map(str::to_owned));
    Arc::new(library)
  });
  if let Some(root) = crate::arguments::nixpkgs(db, file) {
    let lib = db.load(&root.join("lib/default.nix"));
    let modules = db.load(&root.join("lib/modules.nix"));
    if lib.status(db) == crate::FileStatus::Text && modules.status(db) == crate::FileStatus::Text {
      return index(db, lib, modules);
    }
  }
  Arc::clone(&OFFLINE)
}
