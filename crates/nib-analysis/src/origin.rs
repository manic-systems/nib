//! Lexical origins for names and selections.
//! Import discovery uses lexical resolution before inference can follow
//! closures across files.

mod package;

use nixon::{
  Document,
  ElementId,
  Node,
  ast::{Apply, AstNode as _, Expression, With},
};
pub(crate) use package::target;

use crate::{
  Db,
  ScopeMap,
  SourceFile,
  parse,
  resolve::unparenthesise,
  scope::{DefinitionId, Resolution, SiteKind},
  scopes,
  syntax::identifier_reference,
  types::{Expr, callee_type},
};

/// A lexical origin. Package paths are relative to the injected package set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Origin {
  /// A global function or a direct selection from builtins.
  Builtin(String),
  /// A parameter supplied by a caller such as callPackage, possibly selected.
  Package(Vec<String>),
  /// A parameter of an inner lambda, with no assumed package scope.
  Parameter(Vec<String>),
  /// A local value, including aliases of a literal lambda or wrapper.
  Local(ElementId),
  /// A dynamic or ambiguous expression.
  Unknown,
}

fn injected_path(name: &str) -> Vec<String> {
  if name == "pkgs" {
    Vec::new()
  } else {
    vec![name.to_owned()]
  }
}

impl Origin {
  /// The package path, including the empty path for pkgs itself.
  #[must_use]
  pub fn package(&self) -> Option<&[String]> {
    if let Self::Package(path) = self {
      Some(path)
    } else {
      None
    }
  }

  /// Resolve both a library re-export and its qualified spelling.
  #[must_use]
  pub fn library(&self, module: &str, name: &str) -> bool {
    let (Self::Package(path) | Self::Parameter(path)) = self else {
      return false;
    };
    let path = path.as_slice();
    matches!(path, [lib, key] if lib == "lib" && key == name)
      || matches!(path, [lib, sub, key] if lib == "lib" && sub == module && key == name)
  }

  /// A public fetcher with verified hash semantics.
  #[must_use]
  pub fn fetcher(&self) -> Option<crate::arguments::Contract> {
    let helper = crate::arguments::Helper::resolve(self.package()?)?;
    helper.hash.then_some(helper.contract)
  }

  fn select(self, name: String) -> Self {
    match self {
      Self::Parameter(mut path) => {
        path.push(name);
        Self::Parameter(path)
      },
      Self::Package(mut path) => {
        path.push(name);
        Self::Package(path)
      },
      Self::Builtin(root) if root == "builtins" => Self::Builtin(name),
      _ => Self::Unknown,
    }
  }
}

/// Resolves a node's origin, returning [`Origin::Unknown`] for invalid IDs.
#[salsa::tracked(returns(clone))]
pub fn of(db: &dyn Db, file: SourceFile, id: ElementId) -> Origin {
  let parsed = parse(db, file);
  let Some(node) = parsed
    .document()
    .element(id)
    .and_then(nixon::Element::as_node)
  else {
    return Origin::Unknown;
  };
  resolve(&scopes(db, file), parsed.document(), node)
}

/// Resolves `node` within one syntax and scope snapshot. Ambiguous
/// expressions and traces exceeding 24 steps yield [`Origin::Unknown`].
#[must_use]
pub fn resolve<'a>(map: &ScopeMap, doc: &'a Document<'a>, node: Node<'a, 'a>) -> Origin {
  trace(map, doc, node, 24).unwrap_or(Origin::Unknown)
}

fn trace<'a>(
  map: &ScopeMap,
  doc: &'a Document<'a>,
  node: Node<'a, 'a>,
  depth: u8,
) -> Option<Origin> {
  let next = depth.checked_sub(1)?;
  let follow = |n| trace(map, doc, n, next);
  let value = |id| doc.element(id)?.as_node();
  let node = unparenthesise(node);
  match Expression::cast(node)? {
    Expression::Select(s) => {
      if s.or_token().is_some() {
        return None;
      }
      let mut result = follow(s.value()?.syntax())?;
      for key in s.path()?.components() {
        result = result.select(key.static_name()?.into_owned());
      }
      Some(result)
    },
    Expression::LetIn(l) => follow(l.body()?.syntax()),
    Expression::Literal(_) => {
      let name = identifier_reference(node)?.text();
      let reference = map.reference_by_element(node.id())?;
      match &reference.resolution {
        Resolution::Global => Some(Origin::Builtin(name.to_owned())),
        Resolution::With(ids) => {
          let [id] = ids.as_ref() else { return None };
          let ns = With::cast(value(map.with_scope(*id).node)?)?.scope()?;
          Some(follow(ns.syntax())?.select(name.to_owned()))
        },
        Resolution::Definition(id) => binding(map, doc, *id, depth),
        Resolution::Unresolved => None,
      }
    },
    _ => Some(Origin::Local(node.id())),
  }
}

/// Resolves a prospective lexical reference before inserting a rewrite.
///
/// # Panics
///
/// Panics if `scope` is outside `map`.
#[must_use]
pub fn lookup<'a>(
  map: &ScopeMap,
  doc: &'a Document<'a>,
  scope: crate::scope::ScopeId,
  name: &str,
) -> Option<Origin> {
  binding(map, doc, map.lookup(scope, name)?, 24)
}

fn binding<'a>(
  map: &ScopeMap,
  doc: &'a Document<'a>,
  id: DefinitionId,
  depth: u8,
) -> Option<Origin> {
  let next = depth.checked_sub(1)?;
  let definition = map.definition(id);
  let name = definition.name.as_ref();
  let [site] = definition.sites.as_slice() else {
    return None;
  };
  let follow = |id| trace(map, doc, doc.element(id)?.as_node()?, next);
  match site.kind {
    SiteKind::Binding {
      value: Some(id),
      dotted: false,
    } => follow(id),
    SiteKind::Inherit { source: Some(id) } => Some(follow(id)?.select(name.to_owned())),
    SiteKind::NamedParameter { default: None } => {
      let root = unparenthesise(doc.root().child_nodes().next()?);
      if map.scope(definition.scope).node != root.id() {
        return Some(Origin::Parameter(vec![name.to_owned()]));
      }
      Some(Origin::Package(injected_path(name)))
    },
    _ => None,
  }
}

/// Lambda receiving the given set. Curried calls (especially callPackage
/// overrides) may already have arguments supplied by another caller.
#[must_use]
pub fn lambda(db: &dyn Db, file: SourceFile, call: Apply<'_, '_>) -> Option<Expr> {
  let head = unparenthesise(call.function()?.syntax());
  let Origin::Local(id) = of(db, file, head.id()) else {
    return None;
  };
  let parsed = parse(db, file);
  let local = parsed.document().element(id)?.as_node()?;
  if Apply::cast(local).is_some()
    && !matches!(
      crate::resolve::import_call(&scopes(db, file), &parsed, local),
      Some((crate::ImportKind::Import, _))
    )
  {
    return None;
  }
  let function = callee_type(db, file, call.syntax().id());
  Some(function.as_function()?.closure.as_ref()?.lambda)
}
