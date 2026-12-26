//! Curried calls and the functions they call.

use nib_analysis::{
  Database,
  Parsed,
  SourceFile,
  nixon::{
    Element,
    Node,
    ast::{Apply, AstNode as _, Expression, Lambda, Select},
  },
  parse,
  scope::Resolution,
  scopes,
  types::{Expr, Field, type_of},
};
use nib_eval::Builtin;

use crate::Snapshot;

/// A function and all the arguments it is given: `f a b` is `(f a) b`.
pub(crate) struct Call<'doc> {
  pub head:      Node<'doc, 'doc>,
  /// The arguments, in source order.
  pub arguments: Vec<Node<'doc, 'doc>>,
}

impl<'doc> Call<'doc> {
  /// Takes apart the call ending in `apply`, its last argument's.
  #[must_use]
  pub(crate) fn of(apply: Apply<'doc, 'doc>) -> Option<Self> {
    let mut arguments = Vec::new();
    let mut head = apply.syntax();
    while let Some(apply) = Apply::cast(head) {
      arguments.push(apply.argument()?.syntax());
      head = apply.function()?.syntax();
    }
    arguments.reverse();
    Some(Self { head, arguments })
  }
}

/// Returns the call giving the result of `apply` its next argument: `f a b`
/// for the `f a` in it.
#[must_use]
pub(crate) fn next_apply<'doc>(apply: Apply<'doc, 'doc>) -> Option<Apply<'doc, 'doc>> {
  let parent = apply.syntax().parent().and_then(Apply::cast)?;
  (parent.function()?.syntax() == apply.syntax()).then_some(parent)
}

/// A builtin and the number of arguments it already has.
pub(crate) struct AppliedBuiltin<'a> {
  pub builtin: &'a Builtin,
  pub given:   usize,
}

impl<'a> AppliedBuiltin<'a> {
  /// Returns the builtin `head` stands for, also through aliases and partial
  /// application.
  #[must_use]
  pub(crate) fn of(snapshot: &'a Snapshot, file: SourceFile, head: Node<'_, '_>) -> Option<Self> {
    let ty = type_of(&snapshot.db, file, head.id());
    ty.as_function()
      .and_then(|function| function.signature.as_ref())
      .and_then(|signature| {
        Some(Self {
          builtin: super::builtin(&snapshot.builtins, signature.builtin()?)?,
          given:   signature.args.len(),
        })
      })
      .or_else(|| named_builtin(snapshot, file, head).map(|builtin| Self { builtin, given: 0 }))
  }

  /// Returns the names of the parameters still to be given.
  #[must_use]
  pub(crate) fn parameters(&self) -> &'a [String] {
    self.builtin.args.get(self.given..).unwrap_or_default()
  }
}

/// The builtin `head` names: `map`, `builtins.map`, or a name from `with
/// builtins;`.
fn named_builtin<'a>(
  snapshot: &'a Snapshot,
  file: SourceFile,
  head: Node<'_, '_>,
) -> Option<&'a Builtin> {
  let field = head_field(&snapshot.db, file, head);
  if let Some(name) = field.as_ref().and_then(super::builtin_field) {
    return super::builtin(&snapshot.builtins, name);
  }
  let map = scopes(&snapshot.db, file);
  let reference = map.reference_by_element(head.id())?;
  matches!(reference.resolution, Resolution::Global)
    .then(|| super::builtin_of_global(&snapshot.builtins, &reference.name))
    .flatten()
}

/// The attribute `head` selects or reads through `with`, if it does.
#[must_use]
pub(crate) fn head_field(db: &Database, file: SourceFile, head: Node<'_, '_>) -> Option<Field> {
  if let Some(select) = Select::cast(head) {
    let path = select.path()?;
    let last = path.components().last()?.range();
    return super::path_attribute(db, file, path, last)?
      .field()
      .cloned();
  }
  let map = scopes(db, file);
  let reference = map.reference_by_element(head.id())?;
  let Resolution::With(withs) = &reference.resolution else {
    return None;
  };
  withs.iter().find_map(|with| {
    super::with_namespace(db, file, &map, *with)
      .field(&reference.name)
      .cloned()
  })
}

/// Returns the names of the parameters the function `head` still takes, in
/// order. A parameter without a name, such as a pattern, is `None`.
#[must_use]
pub(crate) fn parameter_names(
  snapshot: &Snapshot,
  file: SourceFile,
  head: Node<'_, '_>,
) -> Vec<Option<String>> {
  if let Some(builtin) = AppliedBuiltin::of(snapshot, file, head) {
    return builtin.parameters().iter().cloned().map(Some).collect();
  }
  let ty = type_of(&snapshot.db, file, head.id());
  let Some(closure) = ty
    .as_function()
    .and_then(|function| function.closure.as_ref())
  else {
    return Vec::new();
  };
  let parsed = parse(&snapshot.db, closure.lambda.file);
  curried_lambdas(&parsed, closure.lambda)
    .map(|lambda| lambda.parameter().map(|name| name.text().to_owned()))
    .collect()
}

/// Returns `lambda` and the lambdas directly in its body, outermost first.
pub(crate) fn curried_lambdas(
  parsed: &Parsed,
  lambda: Expr,
) -> impl Iterator<Item = Lambda<'_, '_>> {
  let outermost = parsed
    .document()
    .element(lambda.node)
    .and_then(Element::as_node)
    .and_then(Lambda::cast);
  std::iter::successors(outermost, |lambda| {
    match lambda.body()? {
      Expression::Lambda(lambda) => Some(lambda),
      _ => None,
    }
  })
  .take(16)
}
