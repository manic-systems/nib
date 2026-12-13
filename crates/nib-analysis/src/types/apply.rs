//! Function application and signature instantiation.

use std::{collections::BTreeMap, sync::Arc};

use nixon::ast::{AstNode as _, Lambda};

use super::{
  bounds::{MAX_MATCH_DEPTH, MAX_MATCH_FIELDS},
  infer::{infer, parameter_type, refine},
  model::{Attrs, Closure, Expr, Field, Function, Lazy, Rest, Signature, Type},
};
use crate::{Db, parse};

/// Applies `function` to one lazy argument. Partial applications retain
/// their arguments until the whole signature can be instantiated.
#[must_use]
pub fn apply(db: &dyn Db, function: &Type, argument: Lazy) -> Type {
  match function {
    Type::Function(function) => apply_function(db, function, argument),
    Type::Union(members) => {
      Type::union(
        members
          .iter()
          .filter_map(Type::as_function)
          .map(|function| apply_function(db, function, argument.clone())),
      )
    },
    _ => Type::Unknown,
  }
}

// Consult the body when a signature can hide fields, a returned closure
// or a concrete result behind Any, as in lib.importJSON.
fn apply_function(db: &dyn Db, function: &Function, argument: Lazy) -> Type {
  if let Some(fixpoint) = &function.extend {
    return super::fixpoint::extend(fixpoint, argument).force(db);
  }
  if let Some(fixpoint) = function
    .closure
    .as_ref()
    .and_then(|closure| super::fixpoint::special(db, closure, &argument))
  {
    return fixpoint.force(db);
  }
  let Some(signature) = &function.signature else {
    return apply_closure(db, function.closure.as_ref(), argument).force(db);
  };
  let mut args = signature.args.to_vec();
  args.push(argument.clone());
  let declared = if args.len() < signature.parameters.len() {
    Type::Function(Arc::new(Function {
      closure:   None,
      signature: Some(Signature {
        args: args.into(),
        ..signature.clone()
      }),
      extend:    None,
    }))
  } else {
    signature
      .builtin
      .and_then(|name| super::generated::result(db, name, &args))
      .unwrap_or_else(|| instantiate(db, signature, &args))
  };
  let open = matches!(declared, Type::Attrs(_) | Type::Function(_) | Type::Unknown);
  if function.closure.is_none() || !open {
    return declared;
  }
  refine(
    declared,
    apply_closure(db, function.closure.as_ref(), argument).force(db),
  )
}

pub(super) fn apply_closure(db: &dyn Db, closure: Option<&Closure>, argument: Lazy) -> Lazy {
  let Some(closure) = closure else {
    return Lazy::UNKNOWN;
  };
  body(db, closure).map_or(Lazy::UNKNOWN, |body| {
    // Forget recursive arguments after one unfolding so branching calls
    // such as f (g x) ++ f (h x) cannot multiply indefinitely.
    let argument = if argument.mentions(closure.lambda) {
      Lazy::UNKNOWN
    } else {
      argument
    };
    Lazy::Expr(body, closure.env.with(closure.lambda, argument))
  })
}

fn body(db: &dyn Db, closure: &Closure) -> Option<Expr> {
  let parsed = parse(db, closure.lambda.file);
  let body = Lambda::cast(parsed.document().element(closure.lambda.node)?.as_node()?)?.body()?;
  Some(Expr {
    file: closure.lambda.file,
    node: body.syntax().id(),
  })
}

/// The type the function accepts, as far as known.
#[must_use]
pub fn parameter_of(db: &dyn Db, function: &Function) -> Type {
  if let Some(signature) = &function.signature {
    let bindings = bind(db, signature, &signature.args, false);
    return signature
      .parameters
      .get(signature.args.len())
      .map_or(Type::Unknown, |parameter| {
        substitute(parameter, &bindings, false)
      });
  }
  function
    .closure
    .as_ref()
    .map_or(Type::Unknown, |closure| parameter_type(db, closure.lambda))
}

/// What the function returns for an argument of its parameter type: the
/// rest of a signature, or a lambda's body with its parameter unknown.
#[must_use]
pub fn result_of(db: &dyn Db, function: &Function) -> Type {
  if let Some(fixpoint) = &function.extend {
    return super::fixpoint::extend(fixpoint, Lazy::UNKNOWN).force(db);
  }
  if let Some(signature) = &function.signature {
    let bindings = bind(db, signature, &signature.args, false);
    let given = signature.args.len() + 1;
    let result = substitute(&signature.result, &bindings, false);
    if given >= signature.parameters.len() {
      return result;
    }
    let parameters = signature.parameters[given..]
      .iter()
      .map(|parameter| substitute(parameter, &bindings, false))
      .collect::<Vec<_>>();
    return Type::Function(Arc::new(Function {
      closure:   None,
      signature: Some(Signature {
        builtin: None,
        parameters: parameters.into(),
        result,
        args: Arc::new([]),
      }),
      extend:    None,
    }));
  }
  function.closure.as_ref().map_or(Type::Unknown, |closure| {
    body(db, closure).map_or(Type::Unknown, |body| infer(db, body, &closure.env))
  })
}

type Bindings = BTreeMap<Arc<str>, Type>;

fn instantiate(db: &dyn Db, signature: &Signature, args: &[Lazy]) -> Type {
  let bindings = bind(db, signature, args, true);
  substitute(&signature.result, &bindings, true)
}

// Bind data parameters first. In `map (x: x + 1) [ 1 2 ]`, the list
// fixes a = Int before the callback is applied to infer b.
fn bind(db: &dyn Db, signature: &Signature, args: &[Lazy], functions: bool) -> Bindings {
  let mut bindings = Bindings::new();
  let pairs = signature.parameters.iter().zip(args);
  for (parameter, argument) in pairs.clone() {
    if !has_function(parameter) && has_var(parameter) {
      matches(
        db,
        parameter,
        &argument.force(db),
        &mut bindings,
        MAX_MATCH_DEPTH,
      );
    }
  }
  if functions {
    for (parameter, argument) in pairs {
      if has_function(parameter) && has_var(parameter) {
        matches(
          db,
          parameter,
          &argument.force(db),
          &mut bindings,
          MAX_MATCH_DEPTH,
        );
      }
    }
  }
  bindings
}

fn matches(db: &dyn Db, pattern: &Type, actual: &Type, bindings: &mut Bindings, depth: usize) {
  let Some(depth) = depth.checked_sub(1) else {
    return;
  };
  if actual.is_unknown() {
    return;
  }
  match pattern {
    Type::Var(name) => {
      // Variables of other signatures in `actual` mean nothing here.
      let actual = substitute(actual, &Bindings::new(), true);
      if actual.is_unknown() {
        return;
      }
      let bound = bindings.remove(name).map_or_else(
        || actual.clone(),
        |bound| Type::union([bound, actual.clone()]),
      );
      bindings.insert(Arc::clone(name), bound);
    },
    Type::List(pattern) => {
      for member in actual.members() {
        if let Type::List(element) = member {
          matches(db, pattern, element, bindings, depth);
        }
      }
    },
    Type::Attrs(pattern) => {
      for actual in actual.members().iter().filter_map(Type::as_attrs) {
        for (name, field) in &pattern.fields {
          if let Some(actual) = actual.fields.get(name) {
            matches(db, &field.ty(db), &actual.ty(db), bindings, depth);
          }
        }
        if let Rest::Values(pattern) = &pattern.rest {
          for field in actual.fields.values().take(MAX_MATCH_FIELDS) {
            matches(db, pattern, &field.ty(db), bindings, depth);
          }
          if let Rest::Values(rest) = &actual.rest {
            matches(db, pattern, rest, bindings, depth);
          }
        }
      }
    },
    Type::Function(pattern) => {
      let Some(signature) = &pattern.signature else {
        return;
      };
      // Apply the argument to what the pattern says it is given.
      let mut result = actual.clone();
      for parameter in signature.parameters.iter() {
        let parameter = substitute(parameter, bindings, true);
        result = apply(db, &result, Lazy::Type(parameter));
      }
      matches(db, &signature.result, &result, bindings, depth);
    },
    Type::Unknown
    | Type::Never
    | Type::Bool
    | Type::Int
    | Type::Float
    | Type::String
    | Type::Path
    | Type::Null
    | Type::Union(_) => {},
  }
}

// Only close unbound variables after the final argument.
fn substitute(ty: &Type, bindings: &Bindings, close: bool) -> Type {
  match ty {
    Type::Var(name) => {
      bindings
        .get(name)
        .cloned()
        .unwrap_or_else(|| if close { Type::Unknown } else { ty.clone() })
    },
    Type::List(element) => Type::List(Arc::new(substitute(element, bindings, close))),
    Type::Attrs(attrs) if has_var(ty) => {
      let fields = attrs
        .fields
        .iter()
        .map(|(name, field)| {
          let value = match &field.value {
            Lazy::Type(ty) => Lazy::Type(substitute(ty, bindings, close)),
            other => other.clone(),
          };
          (name.clone(), Field {
            value,
            ..field.clone()
          })
        })
        .collect();
      let rest = match &attrs.rest {
        Rest::Values(ty) => Rest::Values(substitute(ty, bindings, close)),
        rest => rest.clone(),
      };
      Type::Attrs(Arc::new(Attrs { fields, rest }))
    },
    Type::Function(function) if has_var(ty) => {
      let Some(signature) = &function.signature else {
        return ty.clone();
      };
      Type::Function(Arc::new(Function {
        closure:   function.closure.clone(),
        signature: Some(Signature {
          builtin:    signature.builtin,
          parameters: signature
            .parameters
            .iter()
            .map(|parameter| substitute(parameter, bindings, close))
            .collect(),
          result:     substitute(&signature.result, bindings, close),
          args:       Arc::clone(&signature.args),
        }),
        extend:    None,
      }))
    },
    Type::Union(members) => {
      Type::union(
        members
          .iter()
          .map(|member| substitute(member, bindings, close)),
      )
    },
    _ => ty.clone(),
  }
}

// Inspect the signature without forcing lazy values.
fn holds(ty: &Type, found: fn(&Type) -> bool) -> bool {
  found(ty)
    || match ty {
      Type::List(element) => holds(element, found),
      Type::Attrs(attrs) => {
        attrs
          .fields
          .values()
          .any(|field| matches!(&field.value, Lazy::Type(ty) if holds(ty, found)))
          || matches!(&attrs.rest, Rest::Values(ty) if holds(ty, found))
      },
      Type::Function(function) => {
        function.signature.as_ref().is_some_and(|signature| {
          signature
            .parameters
            .iter()
            .any(|parameter| holds(parameter, found))
            || holds(&signature.result, found)
        })
      },
      Type::Union(members) => members.iter().any(|member| holds(member, found)),
      _ => false,
    }
}

fn has_var(ty: &Type) -> bool {
  holds(ty, |ty| matches!(ty, Type::Var(_)))
}

fn has_function(ty: &Type) -> bool {
  holds(ty, |ty| matches!(ty, Type::Function(_)))
}
