//! Fixed points from Nixpkgs' `lib/fixed-points.nix`.
//!
//! Ordinary inference mistakes repeated `lib.extend` calls for recursion.
//! Keep the overlays on one fixed point so extending a library does
//! not consume the recursion budget.

use std::sync::Arc;

use nixon::{
  Element,
  SyntaxKind,
  ast::{AstNode as _, AttributeComponent, Binding, Lambda},
};

use super::{
  apply::apply,
  infer::{root_expr, static_string, update},
  model::{Closure, Expr, Field, Fixpoint, Function, Lazy, Site, Type},
};
use crate::{
  Db,
  parse,
  resolve::unparenthesise,
  syntax::{component_range, single_name},
};

/// Applies the base function to its own result, then each overlay to
/// `final` and `prev`. Adds `__unfix__` and the extender when requested.
/// A cycle while building the layers yields [`Type::Unknown`].
#[must_use]
pub fn force(db: &dyn Db, fixpoint: &Arc<Fixpoint>) -> Type {
  fixpoint_type(db, Arc::clone(fixpoint), ())
}

// Cache merged layers for repeated reads through self. The unit argument
// makes salsa intern the fixed point as the query key.
#[salsa::tracked(returns(clone), cycle_result = on_cycle)]
fn fixpoint_type(db: &dyn Db, fixpoint: Arc<Fixpoint>, _key: ()) -> Type {
  let this = Arc::clone(&fixpoint);
  let result = Lazy::Fixpoint(fixpoint);
  let fixpoint = this;
  // `extends overlay f` is `f` with `overlay` over it.
  let mut function = fixpoint.function.force(db);
  let mut overlays = Vec::new();
  while let Some((overlay, inner)) = extends_parts(db, &function) {
    overlays.push(overlay);
    function = inner.force(db);
  }
  overlays.reverse();
  overlays.extend(fixpoint.overlays.iter().cloned());
  let mut value = apply(db, &function, result.clone());
  for overlay in &overlays {
    let layer = apply(
      db,
      &apply(db, &overlay.force(db), result.clone()),
      Lazy::Type(value.clone()),
    );
    value = update(&value, &layer);
  }
  let mut added = Vec::new();
  if fixpoint.unfix {
    // With overlays, the function is a composition nothing names.
    let unfix = if fixpoint.overlays.is_empty() {
      fixpoint.function.clone()
    } else {
      Lazy::UNKNOWN
    };
    added.push(("__unfix__".to_owned(), Field::of(unfix)));
  }
  if let Some((name, site)) = &fixpoint.extender {
    let extend = Type::Function(Arc::new(Function {
      closure:   None,
      signature: None,
      extend:    Some(Arc::clone(&fixpoint)),
    }));
    added.push((name.to_string(), Field {
      sites: vec![*site],
      ..Field::of(Lazy::Type(extend))
    }));
  }
  if added.is_empty() {
    return value;
  }
  update(&value, &Type::attrs(added, false))
}

fn on_cycle(_db: &dyn Db, _id: salsa::Id, _fixpoint: Arc<Fixpoint>, _key: ()) -> Type {
  Type::Unknown
}

/// Appends `overlay` without forcing the extended fixed point.
#[must_use]
pub fn extend(fixpoint: &Fixpoint, overlay: Lazy) -> Lazy {
  let mut overlays = fixpoint.overlays.to_vec();
  overlays.push(overlay);
  Lazy::Fixpoint(Arc::new(Fixpoint {
    overlays: overlays.into(),
    ..fixpoint.clone()
  }))
}

/// Recognises fixed-point constructors by their definition in
/// `lib/fixed-points.nix`. Returns `None` for ordinary applications.
#[must_use]
pub fn special(db: &dyn Db, closure: &Closure, argument: &Lazy) -> Option<Lazy> {
  let (name, outers) = combinator(db, closure.lambda)?;
  let fixpoint = match (name.as_str(), outers.as_slice()) {
    ("fix", []) => {
      Fixpoint {
        function: argument.clone(),
        overlays: Arc::new([]),
        unfix:    false,
        extender: None,
      }
    },
    ("fix'", []) => {
      Fixpoint {
        function: argument.clone(),
        overlays: Arc::new([]),
        unfix:    true,
        extender: None,
      }
    },
    // `extenderName: rattrs: ...`, given its second argument.
    ("makeExtensibleWithCustomName", [outer]) => {
      let extender = static_string(db, closure.env.argument(*outer)?)?;
      let site = extender_site(db, closure.lambda)?;
      Fixpoint {
        function: argument.clone(),
        overlays: Arc::new([]),
        unfix:    true,
        extender: Some((extender.into(), site)),
      }
    },
    _ => return None,
  };
  Some(Lazy::Fixpoint(Arc::new(fixpoint)))
}

// Collect enclosing lambdas innermost first. For the final parameter of
// `extends = overlay: f: final: ...`, these are f and overlay.
fn combinator(db: &dyn Db, lambda: Expr) -> Option<(String, Vec<Expr>)> {
  let path = lambda.file.path(db);
  if !path.ends_with("lib/fixed-points.nix") {
    return None;
  }
  let parsed = parse(db, lambda.file);
  let mut node = parsed.document().element(lambda.node)?.as_node()?;
  let mut outers = Vec::new();
  let binding = loop {
    let parent = node.parent()?;
    match parent.kind() {
      SyntaxKind::Parenthesized => node = parent,
      SyntaxKind::Lambda => {
        outers.push(Expr {
          file: lambda.file,
          node: parent.id(),
        });
        node = parent;
      },
      _ => break Binding::cast(parent)?,
    }
  };
  if binding.value().map(nixon::ast::AstNode::syntax) != Some(node) {
    return None;
  }
  // The binding is an attribute of the set the file's function returns.
  let set = binding.syntax().parent()?;
  let root = root_expr(db, lambda.file)?;
  let root = parsed.document().element(root.node)?.as_node()?;
  let body = Lambda::cast(unparenthesise(root))?.body()?;
  if unparenthesise(body.syntax()) != set {
    return None;
  }
  let (name, _) = single_name(binding.path()?)?;
  Some((name.into_owned(), outers))
}

fn extends_parts(db: &dyn Db, function: &Type) -> Option<(Lazy, Lazy)> {
  let closure = function.as_function()?.closure.as_ref()?;
  let (name, outers) = combinator(db, closure.lambda)?;
  let [f, overlay] = outers.as_slice() else {
    return None;
  };
  if name != "extends" {
    return None;
  }
  Some((
    closure.env.argument(*overlay)?.clone(),
    closure.env.argument(*f)?.clone(),
  ))
}

// Locate the dynamic binding `${extenderName} = ...;`.
fn extender_site(db: &dyn Db, lambda: Expr) -> Option<Site> {
  let parsed = parse(db, lambda.file);
  let node = parsed.document().element(lambda.node)?.as_node()?;
  node
    .descendants()
    .filter_map(Element::as_node)
    .find_map(|node| {
      let binding = Binding::cast(node)?;
      let component = binding.path()?.components().next()?;
      matches!(component, AttributeComponent::Interpolation(_)).then(|| {
        Site {
          file:       lambda.file,
          node:       node.id(),
          name_range: component_range(component),
        }
      })
    })
}
