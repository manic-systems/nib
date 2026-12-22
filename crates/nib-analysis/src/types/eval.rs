//! Evaluation results available to inference and rules.
//!
//! Install an [`Evaluation`] with [`crate::Database::set_evaluation`].
//! Answers remain cached until the provider changes. Inference consults
//! it for unbound `pkgs` and module parameters such as `config`. An explicit
//! argument takes precedence. [`super::Lazy::Eval`] defers nested
//! lookups until a field is read.
//!
//! A workspace can hold several module systems at once: NixOS, and inside it
//! one Home Manager configuration per user. Each is a [`Scope`] with options,
//! arguments and packages of its own, and a file can be a module of several.

use std::{collections::BTreeMap, fmt, path::Path, sync::Arc};

use serde::{Deserialize, Serialize};

use super::model::Type;
use crate::{Db, module::Segment};

/// Identifies a [`Scope`], the same across evaluations.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ScopeId(pub u64);

/// Where an evaluated path starts.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Root {
  /// The options of a scope. Paths such as `services.nginx.enable` refer to
  /// their values.
  Options(ScopeId),
  /// A package set, `pkgs`.
  Packages(ScopeId),
}

/// One evaluated module system, such as NixOS or one Home Manager user's.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Scope {
  /// Module arguments that map to an evaluated root (such as `config` or
  /// `pkgs`).
  pub args:      BTreeMap<String, Root>,
  /// Module argument names this scope passes to its modules, if evaluated.
  pub arguments: Option<ModuleArguments>,
}

/// A nested scope whose inline modules appear inside a file under a binding of
/// `parent`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Inline {
  pub scope:  ScopeId,
  /// The enclosing parent scope.
  pub parent: ScopeId,
  /// Option path of this nested scope in `parent`.
  pub path:   Arc<[Segment]>,
}

/// The scopes a file has modules of ([`Evaluation::file_scopes`]).
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct FileScopes {
  /// Scopes whose module graphs import this file directly.
  pub modules: Arc<[ScopeId]>,
  pub inline:  Arc<[Inline]>,
  /// Whether the file is a module, or `None` when only its syntax can tell.
  pub member:  Option<bool>,
  /// Fallback scope assumed when no evaluated module graph imports the file
  /// (used for completions and hover, not diagnostics).
  pub ambient: Option<ScopeId>,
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
/// module system's own.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModuleArguments {
  /// The names of `_module.args`.
  pub args:        Arc<[String]>,
  /// The names of the `specialArgs` given to `evalModules`.
  pub special:     Arc<[String]>,
  /// The names of the outer configuration's arguments, such as `osConfig`.
  pub parent_args: Arc<[String]>,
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

  /// Returns the option path of `scope` that `path`, as written in a module,
  /// stands for.
  ///
  /// Dynamic names and list elements become the placeholders of the options
  /// there. Returns `None` where the options have no such placeholder.
  fn resolve(&self, _scope: ScopeId, _path: &[Segment]) -> Option<Arc<[String]>> {
    None
  }

  /// Returns the scope for `id`, if it exists in the current evaluation.
  fn scope(&self, _id: ScopeId) -> Option<Scope> {
    None
  }

  /// Returns the scopes `file` has modules of.
  fn file_scopes(&self, _file: &Path) -> FileScopes {
    FileScopes::default()
  }

  /// Returns the package set to assume for `pkgs` in `file` outside modules,
  /// as in `shell.nix` and package files.
  fn packages(&self, _file: &Path) -> Option<ScopeId> {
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

/// Returns an evaluated scope ([`Evaluation::scope`]). Tracked queries should
/// read only what they need of it, as [`argument`] does.
#[must_use]
pub fn scope(db: &dyn Db, id: ScopeId) -> Option<Scope> {
  provider(db)?.scope(id)
}

pub use queries::{
  argument,
  file_scopes,
  name,
  names,
  packages,
  problems,
  resolve,
  submodule,
  type_at,
};

// Tracked so a new evaluation only invalidates queries whose answers change.
#[expect(clippy::needless_pass_by_value, reason = "salsa owns the keys")]
mod queries {
  use std::sync::Arc;

  use super::{FileScopes, Name, Problem, Root, ScopeId, Submodule, provider};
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
  pub fn resolve(db: &dyn Db, scope: ScopeId, path: Arc<[Segment]>) -> Option<Arc<[String]>> {
    provider(db)?.resolve(scope, &path)
  }

  /// Returns where the value of the module argument `name` of `scope` is.
  #[salsa::tracked(returns(clone))]
  pub fn argument(db: &dyn Db, scope: ScopeId, name: String) -> Option<Root> {
    super::scope(db, scope)?.args.get(&name).copied()
  }

  /// Returns the scopes `file` has modules of ([`Evaluation::file_scopes`]).
  #[salsa::tracked(returns(clone))]
  pub fn file_scopes(db: &dyn Db, file: SourceFile) -> FileScopes {
    provider(db).map_or_else(FileScopes::default, |evaluation| {
      evaluation.file_scopes(file.path(db))
    })
  }

  /// Returns the package set `pkgs` is in `file` outside modules
  /// ([`Evaluation::packages`]).
  #[salsa::tracked(returns(copy))]
  pub fn packages(db: &dyn Db, file: SourceFile) -> Option<ScopeId> {
    provider(db)?.packages(file.path(db))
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
  use std::{path::Path, sync::Arc};

  use super::{Evaluation, FileScopes, Root, Scope, ScopeId};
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
        (Root::Packages(_), []) => {
          let hello = Lazy::Eval(root, Arc::new(["hello".into()]));
          Some(Type::attrs(
            [("hello".to_owned(), crate::types::Field::of(hello))],
            true,
          ))
        },
        (Root::Packages(_), ["hello"]) => parse_type("{ name :: String; version :: String; ... }"),
        (Root::Options(_), []) => parse_type("{ services :: { web :: { enable :: Bool; }; }; }"),
        _ => None,
      }
    }

    fn scope(&self, id: ScopeId) -> Option<Scope> {
      Some(Scope {
        args:      [("config".to_owned(), Root::Options(id))].into(),
        arguments: None,
      })
    }

    fn file_scopes(&self, _file: &Path) -> FileScopes {
      FileScopes {
        ambient: Some(ScopeId::default()),
        ..FileScopes::default()
      }
    }

    fn packages(&self, _file: &Path) -> Option<ScopeId> {
      Some(ScopeId::default())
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
