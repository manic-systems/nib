//! Gradual types for Nix expressions across files.
//!
//! [`infer()`] defers fields and function bodies until needed. A cycle such
//! as `let a = a; in a` yields [`Type::Unknown`]. A recursive set can
//! still expose its fields without forcing their values.
//!
//! [`bounds`] limits inference work. Missing information produces no
//! diagnostic and is compatible with any type.

pub mod apply;
pub mod bounds;
pub mod builtins;
pub mod doc;
pub mod eval;
pub mod fixpoint;
mod generated;
pub mod infer;
pub mod model;
pub mod text;
mod values;

pub use apply::{apply, parameter_of, result_of};
pub use eval::{
  Evaluation,
  FileArguments,
  FileScopes,
  Inline,
  ModuleArguments,
  Name,
  Problem,
  Root,
  Scope,
  ScopeId,
  ScopeRoot,
  Severity,
  SourcePosition,
  Submodule,
  ValueId,
  source_hash,
};
pub use infer::{builtins_type, definition_type, file_type, infer, parameter_type, root_expr};
pub use model::{
  Attrs,
  Closure,
  Doc,
  Env,
  Expr,
  Field,
  Fixpoint,
  Function,
  Lazy,
  Rest,
  Signature,
  Site,
  Type,
};
use nixon::{Element, ElementId, TextRange, ast::AstNode as _};
pub use text::{Limits, parse_signature, parse_type, show};
pub use values::{value_of, value_of_argument, value_of_definition, values_in};

use crate::{
  Db,
  SourceFile,
  parse,
  resolve::{ImportKind, import_call, import_target},
  scopes,
};

/// Infers `node` with no arguments bound to enclosing lambdas.
#[must_use]
pub fn type_of(db: &dyn Db, file: SourceFile, node: ElementId) -> Type {
  infer(db, Expr { file, node }, &Env::EMPTY)
}

/// Returns the innermost expression of `file` whose trimmed range covers
/// `range`.
#[must_use]
pub fn expression_at(db: &dyn Db, file: SourceFile, range: TextRange) -> Option<Expr> {
  let parsed = parse(db, file);
  parsed
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .rfind(|node| {
      nixon::ast::Expression::cast(*node).is_some()
        && crate::syntax::trimmed_range(*node).contains_range(range)
    })
    .map(|node| {
      Expr {
        file,
        node: node.id(),
      }
    })
}

/// Infers the innermost expression covering `range`, or [`Type::Unknown`]
/// if no expression covers it.
#[must_use]
pub fn type_at(db: &dyn Db, file: SourceFile, range: TextRange) -> Type {
  expression_at(db, file, range).map_or(Type::Unknown, |expr| infer(db, expr, &Env::EMPTY))
}

/// Returns the type of the function receiving the argument of `apply`.
/// For `callPackage ./x.nix { ... }`, this is the function in `x.nix`.
/// An invalid call or unresolved target yields [`Type::Unknown`].
#[must_use]
pub fn callee_type(db: &dyn Db, file: SourceFile, apply: ElementId) -> Type {
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let Some(node) = parsed.document().element(apply).and_then(Element::as_node) else {
    return Type::Unknown;
  };
  if let Some((ImportKind::CallPackage, _)) = import_call(&map, &parsed, node) {
    return import_target(db, file, apply)
      .map_or(Type::Unknown, |(_, target)| file_type(db, target));
  }
  nixon::ast::Apply::cast(node)
    .and_then(nixon::ast::Apply::function)
    .map_or(Type::Unknown, |function| {
      type_of(db, file, function.syntax().id())
    })
}
