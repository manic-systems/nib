//! Trace only the keys needed to identify a builder. In `left // right`,
//! fall back to `left` only when `right` is known to lack the key.
use std::rc::Rc;

use nixon::{
  ElementId,
  Node,
  ast::{
    Apply,
    AstNode as _,
    AttributeEntry,
    AttributeSet,
    BinaryOperator,
    Expression,
    Lambda,
    With,
  },
};

use super::{Origin, of};
use crate::{
  Db,
  ImportKind,
  SourceFile,
  arguments,
  callee,
  parse,
  resolve::{import_target, unparenthesise},
  scope::{Resolution, SiteKind},
  scopes,
  syntax,
  types::Expr,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Target {
  pub path:       Vec<String>,
  pub customised: bool,
}

#[salsa::tracked(returns(clone))]
pub(crate) fn target(db: &dyn Db, file: SourceFile, node: ElementId) -> Option<Target> {
  let mut resolver = Resolver {
    db,
    fuel: 64,
    bindings: vec![],
  };
  if let Origin::Package(path) = of(db, file, node) {
    // Only look for a caller for a possible builder in an unrecognised
    // namespace. Keep arbitrary selections on the cheap lexical path.
    if path.len() < 2
      || callee::builder(&path).is_some()
      || callee::builder(&path[path.len() - 1..]).is_none()
      || resolver.enclosing_scope(file).is_none()
    {
      return Some(Target {
        path,
        customised: false,
      });
    }
  }
  let Value::Package(target) = resolver.value(Expr { file, node })? else {
    return None;
  };
  // Only extend the contracts we can verify. In particular, don't infer
  // hash semantics or request reflection for an arbitrary local function.
  callee::builder(&target.path)?;
  Some(target)
}

#[derive(Clone, PartialEq)]
enum Value {
  Package(Target),
  Set(Expr),
  Lambda(Expr),
  Update(Expr, Expr),
  Overlay(Rc<Self>, Expr),
  Interpreter(Target, Expr),
  Scope(Expr),
  ScopedCall(Expr),
  Injected(Expr),
  Missing,
}

impl Value {
  fn injected(name: &str) -> Self {
    Self::Package(Target {
      path:       super::injected_path(name),
      customised: false,
    })
  }
}

struct Resolver<'a> {
  db:       &'a dyn Db,
  // Shared between branches, imports and recursive scopes.
  fuel:     u8,
  bindings: Vec<(Expr, Value)>,
}

const fn at(file: SourceFile, node: Node<'_, '_>) -> Expr {
  Expr {
    file,
    node: node.id(),
  }
}

impl Resolver<'_> {
  fn value(&mut self, expr: Expr) -> Option<Value> {
    self.fuel = self.fuel.checked_sub(1)?;
    let file = expr.file;
    let parsed = parse(self.db, file);
    let elem = parsed.document().element(expr.node)?;
    let map = scopes(self.db, file);
    if let Some(reference) = map.reference_by_element(expr.node) {
      return self.reference(file, &map, reference);
    }
    let node = unparenthesise(elem.as_node()?);
    if node.id() != expr.node {
      return self.value(at(file, node));
    }
    let here = |e: Expression<'_, '_>| at(file, e.syntax());
    match Expression::cast(node)? {
      Expression::AttributeSet(_) => Some(Value::Set(expr)),
      Expression::Lambda(_) => Some(Value::Lambda(expr)),
      Expression::With(w) => self.value(here(w.body()?)),
      Expression::LetIn(l) => self.value(here(l.body()?)),
      Expression::Assert(a) => self.value(here(a.body()?)),
      Expression::Select(s) if s.or_token().is_none() => {
        let mut value = self.value(here(s.value()?))?;
        for key in s.path()?.components() {
          value = self.select(value, &key.static_name()?)?;
        }
        Some(value)
      },
      Expression::Binary(b) if b.operator() == Some(BinaryOperator::Update) => {
        Some(Value::Update(here(b.left()?), here(b.right()?)))
      },
      Expression::IfThenElse(b) => {
        let Value::Package(mut left) = self.value(here(b.then_branch()?))? else {
          return None;
        };
        let Value::Package(right) = self.value(here(b.else_branch()?))? else {
          return None;
        };
        left.customised |= right.customised;
        (left.path == right.path).then_some(Value::Package(left))
      },
      Expression::Apply(call) => self.apply(file, call),
      _ => None,
    }
  }

  fn reference(
    &mut self,
    file: SourceFile,
    map: &crate::ScopeMap,
    reference: &crate::scope::Reference,
  ) -> Option<Value> {
    let name = reference.name.as_ref();
    let local = |node| Expr { file, node };
    let id = match &reference.resolution {
      Resolution::With(ids) => {
        let [id] = ids.as_ref() else { return None };
        let parsed = parse(self.db, file);
        let node = parsed
          .document()
          .element(map.with_scope(*id).node)?
          .as_node()?;
        let scope = self.value(at(file, With::cast(node)?.scope()?.syntax()))?;
        return self.select(scope, name);
      },
      Resolution::Definition(id) => *id,
      _ => return None,
    };
    let def = map.definition(id);
    let [site] = def.sites.as_slice() else {
      return None;
    };
    let lambda = local(map.scope(def.scope).node);
    let bound = || {
      self
        .bindings
        .iter()
        .rev()
        .find(|(key, _)| *key == lambda)
        .map(|(_, v)| v.clone())
    };
    match site.kind {
      SiteKind::Binding {
        value: Some(node),
        dotted: false,
      } => self.value(local(node)),
      SiteKind::Inherit { source: Some(node) } => {
        let source = self.value(local(node))?;
        self.select(source, name)
      },
      SiteKind::Parameter => bound(),
      SiteKind::NamedParameter { default } => {
        if let Some(args) = bound() {
          if default.is_some()
            && let Value::Injected(set) = args
          {
            return self.select(Value::Set(set), name);
          }
          return self.select(args, name);
        }
        let parsed = parse(self.db, file);
        if default.is_some()
          || unparenthesise(parsed.root().child_nodes().next()?).id() != lambda.node
        {
          return None;
        }
        Some(Value::injected(name))
      },
      _ => None,
    }
  }

  fn select(&mut self, value: Value, key: &str) -> Option<Value> {
    let field = self.member(value, key)?;
    (field != Value::Missing).then_some(field)
  }

  fn member(&mut self, value: Value, key: &str) -> Option<Value> {
    self.fuel = self.fuel.checked_sub(1)?;
    match value {
      Value::Package(mut target) if !target.customised => {
        target.path.push(key.to_owned());
        Some(Value::Package(target))
      },
      Value::Set(expr) => self.field(expr, key),
      Value::Scope(set) => {
        match self.field(set, key)? {
          Value::Missing if key == "callPackage" => Some(Value::ScopedCall(set)),
          field => Some(field),
        }
      },
      Value::Injected(args) => {
        match self.field(args, key)? {
          Value::Missing => Some(Value::injected(key)),
          value => Some(value),
        }
      },
      Value::Update(left, right) => {
        let right = self.value(right)?;
        match self.member(right, key)? {
          Value::Missing => {
            let left = self.value(left)?;
            self.member(left, key)
          },
          field => Some(field),
        }
      },
      Value::Interpreter(mut target, args) if key == "pkgs" => {
        target.path.push(key.to_owned());
        let base = Value::Package(target);
        match self.field(args, "packageOverrides")? {
          Value::Missing => Some(base),
          Value::Lambda(lambda) => Some(Value::Overlay(Rc::new(base), lambda)),
          _ => None,
        }
      },
      Value::Overlay(base, lambda) => {
        let scope = Value::Overlay(Rc::clone(&base), lambda);
        let Value::Lambda(second) = self.invoke(lambda, scope)? else {
          return None;
        };
        let changes = self.invoke(second, (*base).clone())?;
        match self.member(changes, key)? {
          Value::Missing => self.member((*base).clone(), key),
          field => Some(field),
        }
      },
      _ => None,
    }
  }

  fn field(&mut self, expr: Expr, key: &str) -> Option<Value> {
    let file = expr.file;
    let parsed = parse(self.db, file);
    let set = AttributeSet::cast(parsed.document().element(expr.node)?.as_node()?)?;
    for entry in set.entries() {
      match entry {
        AttributeEntry::Binding(b) => {
          let mut path = b.path()?.components();
          if path.next()?.static_name()? == key {
            if path.next().is_some() {
              return None;
            }
            return self.value(at(file, b.value()?.syntax()));
          }
        },
        AttributeEntry::Inherit(i) => {
          for part in i.attributes() {
            if part.static_name()? == key {
              if let Some(node) = syntax::inherit_source(i) {
                let source = self.value(at(file, node))?;
                return self.select(source, key);
              }
              return self.value(Expr {
                file,
                node: syntax::component_element(part).id(),
              });
            }
          }
        },
      }
    }
    Some(Value::Missing)
  }

  // Values retain references to their defining syntax. Refuse to mix two
  // different instantiations of the same lambda in one resolution.
  fn invoke(&mut self, lambda: Expr, args: Value) -> Option<Value> {
    if let Some((_, old)) = self.bindings.iter().find(|(l, _)| *l == lambda) {
      if *old != args {
        return None;
      }
    } else {
      self.bindings.push((lambda, args));
    }
    let parsed = parse(self.db, lambda.file);
    let node = parsed.document().element(lambda.node)?.as_node()?;
    self.value(at(lambda.file, Lambda::cast(node)?.body()?.syntax()))
  }

  fn apply(&mut self, file: SourceFile, call: Apply<'_, '_>) -> Option<Value> {
    let head = unparenthesise(call.function()?.syntax());
    let arg = at(file, call.argument()?.syntax());
    if let Some(Expression::Select(s)) = Expression::cast(head)
      && s.or_token().is_none()
      && matches!(
        syntax::last_name(head).as_deref(),
        Some("override" | "overrideScope")
      )
    {
      let mut base = self.value(at(file, s.value()?.syntax()))?;
      let mut path = s.path()?.components().peekable();
      while let Some(part) = path.next() {
        let key = part.static_name()?;
        if path.peek().is_some() {
          base = self.select(base, &key)?;
        } else if key == "overrideScope" {
          match &base {
            Value::Overlay(..) | Value::Scope(_) => {},
            Value::Package(t) if arguments::python_scope(&t.path) => {},
            _ => return None,
          }
          let Value::Lambda(lambda) = self.value(arg)? else {
            return None;
          };
          return Some(Value::Overlay(Rc::new(base), lambda));
        } else {
          let Value::Package(mut target) = base else {
            return None;
          };
          if callee::builder(&target.path).is_some() {
            target.customised = true;
            return Some(Value::Package(target));
          }
          match &target.path[..] {
            [name] if arguments::python(name) => {},
            [set, name] if arguments::python_packages(set) && name == "python" => {
              target.path = vec![set.strip_suffix("Packages")?.to_owned()];
            },
            _ => return None,
          }
          let Value::Set(args) = self.value(arg)? else {
            return None;
          };
          return Some(Value::Interpreter(target, args));
        }
      }
    }

    let inner = Apply::cast(head);
    if let Some(inner) = inner
      && of(self.db, file, inner.function()?.syntax().id()).library("customisation", "makeScope")
      && let Value::Package(lib) = self.value(at(file, inner.function()?.syntax()))?
      && Origin::Package(lib.path).library("customisation", "makeScope")
    {
      let Value::Lambda(lambda) = self.value(arg)? else {
        return None;
      };
      let parsed = parse(self.db, lambda.file);
      let node = parsed.document().element(lambda.node)?.as_node()?;
      let set = callee::arguments(Expression::cast(node)?)?;
      let scope = Value::Scope(at(lambda.file, set.syntax()));
      if self.invoke(lambda, scope.clone())? != Value::Set(at(lambda.file, set.syntax())) {
        return None;
      }
      return Some(scope);
    }

    let (kind, source) = import_target(self.db, file, call.syntax().id()).or_else(|| {
      import_target(self.db, file, head.id()).filter(|(kind, _)| *kind == ImportKind::Import)
    })?;
    let parsed = parse(self.db, source);
    let root = at(source, unparenthesise(parsed.root().child_nodes().next()?));
    if kind == ImportKind::Import && inner.is_none() {
      return self.value(root);
    }
    let args = self.value(arg)?;
    let args = match kind {
      ImportKind::Import => args,
      ImportKind::CallPackage => self.call_args(file, inner?, &args)?,
      _ => return None,
    };
    self.invoke(root, args)
  }

  fn call_args(&mut self, file: SourceFile, inner: Apply<'_, '_>, args: &Value) -> Option<Value> {
    let Value::Set(set) = *args else { return None };
    match self.value(at(file, inner.function()?.syntax()))? {
      Value::Package(t) if matches!(&t.path[..], [name] if matches!(name.as_str(), "callPackage" | "callPackages")) => {
        Some(Value::Injected(set))
      },
      Value::ScopedCall(scope) => Some(Value::Update(scope, set)),
      _ => None,
    }
  }

  // A sibling may be called inside a makeScope registered in all-packages.
  // Verify both edges without asking the index to parse the entire checkout.
  fn enclosing_scope(&mut self, file: SourceFile) -> Option<()> {
    let db = self.db;
    let dir = file.path(db).parent()?;
    let parent = db.load(&dir.join("default.nix"));
    if file == parent {
      return None;
    }
    let child = unique_call(db, parent, file)?;
    let registry = db.load(&arguments::nixpkgs(db, file)?.join("pkgs/top-level/all-packages.nix"));
    let registration = unique_call(db, registry, parent)?;
    let parsed = parse(db, registry);
    let pkgs = syntax::body_chain(parsed.root().child_nodes().next()?)
      .filter_map(Lambda::cast)
      .find(|l| l.parameter().is_some_and(|n| n.text() == "pkgs"))?;
    self
      .bindings
      .push((at(registry, pkgs.syntax()), Value::injected("pkgs")));
    let Value::Scope(scope) = self.value(registration)? else {
      return None;
    };
    let parsed = parse(db, parent);
    let call = Apply::cast(parsed.document().element(child.node)?.as_node()?)?;
    let inner = Apply::cast(unparenthesise(call.function()?.syntax()))?;
    let args = self.value(at(parent, call.argument()?.syntax()))?;
    let supplied = self.call_args(parent, inner, &args)?;
    if !matches!(supplied, Value::Update(set, _) if set == scope) {
      return None;
    }
    let parsed = parse(db, file);
    self.bindings.push((
      at(file, unparenthesise(parsed.root().child_nodes().next()?)),
      supplied,
    ));
    Some(())
  }
}

fn unique_call(db: &dyn Db, file: SourceFile, target: SourceFile) -> Option<Expr> {
  let path = target.path(db);
  let imports = crate::imports(db, file);
  let mut calls = imports.iter().filter(|i| {
    i.kind == ImportKind::CallPackage
      && (&i.path == path
        || (path.ends_with("default.nix") && Some(i.path.as_path()) == path.parent()))
  });
  let call = calls.next()?;
  calls.next().is_none().then_some(Expr {
    file,
    node: call.node,
  })
}
