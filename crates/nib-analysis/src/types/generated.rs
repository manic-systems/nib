//! Recover finite keys before applying a polymorphic signature.
//! Match builtin identities so aliases work and local names stay local.
use std::{collections::BTreeMap, sync::Arc};

use nixon::ast::{AstNode as _, BinaryOperator, Expression};

use super::{
  Env,
  Expr,
  Field,
  Lazy,
  Type,
  apply,
  apply::apply_closure,
  bounds::{MAX_LIST_ITEMS, MAX_PATH_HOPS},
  infer::{literal_source, static_path, static_string},
};
use crate::{
  Db,
  parse,
  resolve::{ImportKind, import_target},
};

pub(super) fn result(db: &dyn Db, name: &str, args: &[Lazy]) -> Option<Type> {
  match (name, args) {
    ("listToAttrs", [list]) => {
      let mut fields = BTreeMap::new();
      let mut budget = MAX_LIST_ITEMS;
      for item in items(db, list, &mut budget, MAX_PATH_HOPS)? {
        let pair = item.force(db);
        let pair = pair.as_attrs()?;
        let key = static_string(db, &pair.fields.get("name")?.value)?;
        // listToAttrs keeps the first occurrence. Leave values lazy.
        let value = &pair.fields.get("value")?.value;
        fields
          .entry(key)
          .or_insert_with(|| Field::of(value.clone()));
      }
      Some(Type::attrs(fields, false))
    },
    ("mapAttrs", [mapper, set]) => {
      let set = set.force(db);
      let attrs = set.as_attrs()?;
      if !set.is_closed() || attrs.fields.len() > MAX_LIST_ITEMS {
        return None;
      }
      let mapper = mapper.force(db);
      let mut fields = attrs.fields.clone();
      for (key, field) in &mut fields {
        let f = apply(db, &mapper, Lazy::String(key.as_str().into()));
        let closure = f.as_function()?.closure.as_ref()?;
        field.value = apply_closure(db, Some(closure), field.value.clone());
        field.doc = None;
      }
      Some(Type::attrs(fields, false))
    },
    ("fromJSON", [source]) => json(db, source),
    _ => None,
  }
}

// Preserve the environment where the list was written.
fn lazy(expr: Expr, env: &Env, child: Expression<'_, '_>) -> Lazy {
  Lazy::Expr(
    Expr {
      node: child.syntax().id(),
      ..expr
    },
    env.clone(),
  )
}

fn selected(db: &dyn Db, value: &Lazy, key: &str) -> Option<Lazy> {
  let set = value.force(db);
  let field = set.as_attrs()?.fields.get(key)?;
  (!field.optional).then(|| field.value.clone())
}

// Both sides of ++ share the budget, including cycles through fields.
fn items(db: &dyn Db, list: &Lazy, budget: &mut usize, depth: u32) -> Option<Vec<Lazy>> {
  let depth = depth.checked_sub(1)?;
  *budget = budget.checked_sub(1)?;
  let source = literal_source(db, list, MAX_PATH_HOPS)?;
  let Lazy::Expr(expr, env) = &source else {
    if let Lazy::Attribute {
      value,
      name,
      default: None,
    } = source
    {
      return items(db, &selected(db, &value, &name)?, budget, depth);
    }
    if let Lazy::Strings(names) = source {
      *budget = budget.checked_sub(names.len())?;
      return Some(names.iter().cloned().map(Lazy::String).collect());
    }
    return None;
  };
  let parsed = parse(db, expr.file);
  let lazy = |e| lazy(*expr, env, e);
  match Expression::cast(parsed.document().element(expr.node)?.as_node()?)? {
    Expression::List(list) => {
      let values = list.items().take(*budget + 1).map(lazy).collect::<Vec<_>>();
      *budget = budget.checked_sub(values.len())?;
      Some(values)
    },
    Expression::Binary(op) if op.operator() == Some(BinaryOperator::Concatenate) => {
      let mut left = items(db, &lazy(op.left()?), budget, depth)?;
      left.extend(items(db, &lazy(op.right()?), budget, depth)?);
      Some(left)
    },
    Expression::Select(select) if select.default().is_none() => {
      let mut value = lazy(select.value()?);
      for key in select.path()?.components() {
        value = selected(db, &value, &key.static_name()?)?;
      }
      items(db, &value, budget, depth)
    },
    Expression::LetIn(expr) => items(db, &lazy(expr.body()?), budget, depth),
    Expression::Apply(call) => {
      if let Some((ImportKind::Import, file)) = import_target(db, expr.file, expr.node) {
        let root = Lazy::Expr(super::root_expr(db, file)?, Env::EMPTY);
        return items(db, &root, budget, depth);
      }
      let function = lazy(call.function()?).force(db);
      let arg = lazy(call.argument()?);
      let f = function.as_function()?;
      if let Some(closure) = &f.closure {
        return items(db, &apply_closure(db, Some(closure), arg), budget, depth);
      }
      let sig = f.signature.as_ref()?;
      match (sig.builtin?, sig.args.as_ref()) {
        ("map", [f]) => {
          let values = items(db, &arg, budget, depth)?;
          let function = f.force(db);
          let closure = function.as_function()?.closure.as_ref()?;
          Some(
            values
              .into_iter()
              .map(|v| apply_closure(db, Some(closure), v))
              .collect(),
          )
        },
        ("attrNames", []) => {
          let set = arg.force(db);
          let attrs = set.as_attrs()?;
          *budget = budget.checked_sub(attrs.fields.len())?;
          if !set.is_closed() || attrs.fields.values().any(|f| f.optional) {
            return None;
          }
          Some(
            attrs
              .fields
              .keys()
              .map(|k| Lazy::String(k.as_str().into()))
              .collect(),
          )
        },
        _ => None,
      }
    },
    _ => None,
  }
}

// Nixpkgs stores platform groups in JSON. Only read small, tracked files.
fn json(db: &dyn Db, source: &Lazy) -> Option<Type> {
  let Lazy::Expr(expr, env) = literal_source(db, source, MAX_PATH_HOPS)? else {
    return None;
  };
  let parsed = parse(db, expr.file);
  let call = nixon::ast::Apply::cast(parsed.document().element(expr.node)?.as_node()?)?;
  let function = lazy(expr, &env, call.function()?).force(db);
  if function.as_function()?.signature.as_ref()?.builtin != Some("readFile") {
    return None;
  }
  let path = static_path(db, &lazy(expr, &env, call.argument()?))?;
  if path.extension()? != "json" {
    return None;
  }
  let text = db.load(&path).text(db);
  if text.len() > 64 * 1024 {
    return None;
  }
  let table = serde_json::from_str::<BTreeMap<String, Vec<String>>>(&text).ok()?;
  if table.len() > MAX_LIST_ITEMS {
    return None;
  }
  Some(Type::attrs(
    table.into_iter().map(|(k, v)| {
      (
        k,
        Field::of(Lazy::Strings(v.into_iter().map(Arc::from).collect())),
      )
    }),
    false,
  ))
}
