//! Evaluation results available to inference and rules.
//!
//! Install an [`Evaluation`] with [`crate::Database::set_evaluation`].
//! Answers remain cached until the provider changes. Inference consults
//! it for unbound `pkgs` and module `config` parameters. An explicit
//! argument takes precedence. [`super::Lazy::Eval`] defers nested
//! lookups until a field is read.

use std::{fmt, path::Path, sync::Arc};

use super::model::Type;
use crate::{Db, module::Segment};

/// Where an evaluated path starts.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Root {
  /// The package set, `pkgs`.
  Packages,
  /// Module configuration. Paths such as `services.nginx.enable` refer
  /// to option values.
  Config,
}

/// What evaluation knows about the name at a path ([`Evaluation::name`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Name {
  /// Absent from a current evaluation.
  Missing,
  /// A set of names, such as `services`, or the root itself.
  Namespace,
  Option {
    /// Replacement path for a renamed option.
    renamed_to: Option<String>,
    /// What to do instead, when it was removed.
    removed:    Option<String>,
  },
  Package {
    /// Whether it is an alias.
    alias:    bool,
    /// The package an alias stands for, when known.
    alias_of: Option<String>,
  },
  /// Path below a package, freeform submodule or `attrsOf` option.
  /// Name checks stop here.
  Unchecked,
}

/// The names an evaluated configuration passes its modules besides the
/// module system's own ([`Evaluation::module_arguments`]).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ModuleArguments {
  /// The names of `_module.args`.
  pub args:    Arc<[String]>,
  /// The names of the `specialArgs` given to `evalModules`.
  pub special: Arc<[String]>,
}

/// The submodule an option's value or element is ([`Evaluation::submodule`]).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Submodule {
  /// Whether a set defining it holds option values only. Otherwise it is a
  /// module, in which `config`, `options` and `imports` are special.
  pub shorthand_only: bool,
}

/// Severity of an evaluation diagnostic.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Severity {
  /// An evaluation error or a failed assertion.
  Error,
  Warning,
}

/// Something the last evaluation reported in a file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Problem {
  pub severity: Severity,
  pub message:  String,
  /// One-based line and byte column, when available.
  pub position: Option<(u32, u32)>,
  /// [`source_hash`] at evaluation time. An edit can invalidate the position.
  pub source:   Option<u64>,
}

/// Computes a stable 64-bit FNV-1a hash for detecting stale diagnostics.
#[must_use]
pub fn source_hash(bytes: &[u8]) -> u64 {
  bytes.iter().fold(0xCBF2_9CE4_8422_2325, |hash, byte| {
    (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01B3)
  })
}

/// Answers types, names and problems from evaluation.
pub trait Evaluation: Send + Sync {
  /// Returns the type of the value at `path` below `root`, or `None` when
  /// it is not known. The empty path is the root itself.
  fn type_at(&self, root: Root, path: &[String]) -> Option<Type>;

  /// Looks up a name below `root`. Return `None` if unknown or absent
  /// from stale data. Only current data can establish [`Name::Missing`].
  fn name(&self, _root: Root, _path: &[String]) -> Option<Name> {
    None
  }

  /// Returns direct child names, or `None` if unknown.
  fn names(&self, _root: Root, _path: &[String]) -> Option<Arc<[String]>> {
    None
  }

  /// Returns the submodule the value at `path` below `root` is, or `None`
  /// when it is something else or unknown.
  fn submodule(&self, _root: Root, _path: &[String]) -> Option<Submodule> {
    None
  }

  /// Returns the option path below `root` that `path`, as written in a
  /// module, stands for.
  ///
  /// Dynamic names and list elements become the placeholders of the options
  /// there. Returns `None` where the options have no such placeholder.
  fn resolve(&self, _root: Root, _path: &[Segment]) -> Option<Arc<[String]>> {
    None
  }

  /// Returns whether `file` is part of the evaluated module graph, or
  /// `None` if the graph is unavailable or only gives an anonymous location.
  fn in_module_graph(&self, _file: &Path) -> Option<bool> {
    None
  }

  /// Returns the names the evaluated configuration holding `file` passes
  /// its modules besides the module system's own, or `None` when they are
  /// not known.
  fn module_arguments(&self, _file: &Path) -> Option<ModuleArguments> {
    None
  }

  /// Returns what the last evaluation reported in `file`.
  fn problems(&self, _file: &Path) -> Vec<Problem> {
    Vec::new()
  }
}

/// Compare installed evaluations by identity.
#[derive(Clone, Default)]
pub struct Provider(Option<Arc<dyn Evaluation>>);

impl Provider {
  /// Wraps an evaluation.
  #[must_use]
  pub fn new(evaluation: Option<Arc<dyn Evaluation>>) -> Self {
    Self(evaluation)
  }
}

impl PartialEq for Provider {
  fn eq(&self, other: &Self) -> bool {
    match (&self.0, &other.0) {
      (None, None) => true,
      (Some(left), Some(right)) => Arc::ptr_eq(left, right),
      _ => false,
    }
  }
}

impl Eq for Provider {}

impl fmt::Debug for Provider {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(if self.0.is_some() {
      "Provider(installed)"
    } else {
      "Provider(none)"
    })
  }
}

pub use input::EvalInput;

#[expect(
  missing_docs,
  reason = "salsa generates undocumented constructors, getters and setters"
)]
mod input {
  use super::Provider;

  /// The salsa input holding the [`Provider`].
  #[salsa::input(singleton)]
  pub struct EvalInput {
    #[returns(ref)]
    pub provider: Provider,
  }
}

fn provider(db: &dyn Db) -> Option<Arc<dyn Evaluation>> {
  EvalInput::try_get(db).and_then(|input| input.provider(db).0.clone())
}

pub use queries::{
  in_module_graph,
  module_arguments,
  name,
  names,
  problems,
  resolve,
  submodule,
  type_at,
};

// Tracked so a new evaluation only invalidates queries whose answers change.
#[expect(clippy::needless_pass_by_value, reason = "salsa owns the keys")]
mod queries {
  use std::sync::Arc;

  use super::{ModuleArguments, Name, Problem, Root, Submodule, provider};
  use crate::{Db, SourceFile, module::Segment, types::Type};

  /// Returns the evaluated type at `path` below `root`, or [`Type::Unknown`]
  /// if no evaluation is installed or the path is unknown.
  #[salsa::tracked(returns(clone))]
  pub fn type_at(db: &dyn Db, root: Root, path: Arc<[String]>) -> Type {
    provider(db)
      .and_then(|evaluation| evaluation.type_at(root, &path))
      .unwrap_or_default()
  }

  /// Returns what the installed evaluation knows about the name at `path`
  /// below `root` ([`Evaluation::name`]).
  #[salsa::tracked(returns(clone))]
  pub fn name(db: &dyn Db, root: Root, path: Arc<[String]>) -> Option<Name> {
    provider(db)?.name(root, &path)
  }

  /// Returns the names below `path` ([`Evaluation::names`]).
  #[salsa::tracked(returns(clone))]
  pub fn names(db: &dyn Db, root: Root, path: Arc<[String]>) -> Option<Arc<[String]>> {
    provider(db)?.names(root, &path)
  }

  /// Returns the submodule at `path` ([`Evaluation::submodule`]).
  #[salsa::tracked(returns(copy))]
  pub fn submodule(db: &dyn Db, root: Root, path: Arc<[String]>) -> Option<Submodule> {
    provider(db)?.submodule(root, &path)
  }

  /// Returns the option path `path` stands for ([`Evaluation::resolve`]).
  #[salsa::tracked(returns(clone))]
  pub fn resolve(db: &dyn Db, root: Root, path: Arc<[Segment]>) -> Option<Arc<[String]>> {
    provider(db)?.resolve(root, &path)
  }

  /// Returns whether `file` is in the evaluated module graph
  /// ([`Evaluation::in_module_graph`]).
  #[salsa::tracked(returns(copy))]
  pub fn in_module_graph(db: &dyn Db, file: SourceFile) -> Option<bool> {
    provider(db)?.in_module_graph(file.path(db))
  }

  /// Returns the names the evaluated configuration holding `file` passes its
  /// modules ([`Evaluation::module_arguments`]).
  #[salsa::tracked(returns(clone))]
  pub fn module_arguments(db: &dyn Db, file: SourceFile) -> Option<ModuleArguments> {
    provider(db)?.module_arguments(file.path(db))
  }

  /// Returns what the last evaluation reported in `file`
  /// ([`Evaluation::problems`]).
  #[salsa::tracked(returns(clone))]
  pub fn problems(db: &dyn Db, file: SourceFile) -> Vec<Problem> {
    provider(db).map_or_else(Vec::new, |evaluation| evaluation.problems(file.path(db)))
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;

  use super::{Evaluation, Root};
  use crate::{
    Database,
    types::{Lazy, Limits, Type, file_type, parse_type, show},
  };

  // Read pkgs.hello lazily and expose services.web.enable as a Bool.
  struct Stub;

  impl Evaluation for Stub {
    fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
      let path = path.iter().map(String::as_str).collect::<Vec<_>>();
      match (root, path.as_slice()) {
        (Root::Packages, []) => {
          let hello = Lazy::Eval(Root::Packages, Arc::new(["hello".into()]));
          Some(Type::attrs(
            [("hello".to_owned(), crate::types::Field::of(hello))],
            true,
          ))
        },
        (Root::Packages, ["hello"]) => parse_type("{ name :: String; version :: String; ... }"),
        (Root::Config, []) => parse_type("{ services :: { web :: { enable :: Bool; }; }; }"),
        _ => None,
      }
    }
  }

  fn module_type(evaluation: Option<Arc<dyn Evaluation>>) -> String {
    let mut db = Database::new();
    db.set_evaluation(evaluation);
    let file = db.set_file(
      "/eval/module.nix",
      "{ config, pkgs, ... }: [ pkgs.hello.name config.services.web.enable ]",
    );
    let ty = file_type(&db, file);
    let result = ty.as_function().map_or_else(Type::default, |function| {
      crate::types::result_of(&db, function)
    });
    show(&db, &result, Limits::DEFAULT)
  }

  #[test]
  fn eval_types_packages_and_options() {
    assert_eq!(module_type(Some(Arc::new(Stub))), "[String | Bool]");
    assert_eq!(module_type(None), "[Any]");
  }
}
