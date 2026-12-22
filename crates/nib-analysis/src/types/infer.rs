//! Expression types cached by file, syntax node and enclosing arguments.

use std::{
  collections::{BTreeMap, BTreeSet, HashMap},
  path::{Path, PathBuf},
  sync::Arc,
};

use nixon::{
  Element,
  ElementId,
  Node,
  SyntaxKind,
  ast::{
    Apply,
    AstNode as _,
    AttributeComponent,
    AttributeSet,
    BinaryOperation,
    BinaryOperator,
    Binding,
    Expression,
    Inherit,
    Lambda,
    Select,
    StringExpression,
    UnaryOperator,
    With,
  },
};

use super::{
  Root,
  apply::apply,
  bounds::{MAX_LIST_ITEMS, MAX_PATH_HOPS, MAX_USE_DEPTH, MAX_USE_FIELDS},
  builtins::builtin_type,
  doc::declared_type,
  model::{Attrs, Closure, Env, Expr, Field, Function, Lazy, Rest, Site, Type},
  values::{declared_parameter, given},
};
use crate::{
  Db,
  Parsed,
  SourceFile,
  flake::{declarations, enclosing_flakes, is_flake, outputs_function},
  module,
  parse,
  resolve::{
    ImportKind,
    Paths,
    import_call,
    import_target,
    normalise,
    resolve_import,
    unparenthesise,
  },
  scope::{DefinitionId, DefinitionKind, Resolution, ScopeMap, SiteKind, WithId},
  scopes,
  syntax::{
    component_element,
    component_range,
    element_trimmed_range,
    inherit_source,
    is_recursive_set,
    plain_string,
  },
};

/// Returns the type of `expr` (an expression node, or the name of an
/// `inherit`, which reads that name) in `env`.
#[must_use]
pub fn infer(db: &dyn Db, expr: Expr, env: &Env) -> Type {
  let env = if env.is_empty() {
    Env::EMPTY
  } else {
    // Only the lambdas around the expression matter; dropping the others
    // lets every caller share one cached answer.
    let parsed = parse(db, expr.file);
    let enclosing = parsed
      .document()
      .element(expr.node)
      .map_or_else(Vec::new, |element| {
        let parent = match element {
          Element::Node(node) => node.parent(),
          Element::Token(token) => Some(token.parent()),
        };
        parent
          .into_iter()
          .flat_map(|parent| std::iter::once(parent).chain(parent.ancestors()))
          .filter(|node| node.kind() == SyntaxKind::Lambda)
          .map(Node::id)
          .collect::<Vec<_>>()
      });
    env.restrict(&|lambda| lambda.file == expr.file && enclosing.contains(&lambda.node))
  };
  infer_query(db, expr.file, expr.node, env)
}

/// Infers the root expression, returning [`Type::Unknown`] for missing
/// or unreadable files. Tack resolvers expose their pins directly.
#[must_use]
pub fn file_type(db: &dyn Db, file: SourceFile) -> Type {
  if let Some(pins) = tack_pins(db, file) {
    return pins;
  }
  root_expr(db, file).map_or(Type::Unknown, |root| infer(db, root, &Env::EMPTY))
}

/// Returns the root expression of `file`.
#[must_use]
pub fn root_expr(db: &dyn Db, file: SourceFile) -> Option<Expr> {
  let parsed = parse(db, file);
  parsed.root().child_nodes().next().map(|root| {
    Expr {
      file,
      node: root.id(),
    }
  })
}

#[salsa::tracked(returns(clone), cycle_result = on_cycle)]
fn infer_query(db: &dyn Db, file: SourceFile, node: ElementId, env: Env) -> Type {
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let builder = Builder {
    db,
    file,
    env,
    parsed: &parsed,
    map: &map,
  };
  // Identifiers, and the names of a plain `inherit` (a token or a quoted
  // string), read a variable.
  if map.reference_by_element(node).is_some() {
    return builder.reference(node);
  }
  parsed
    .document()
    .element(node)
    .and_then(Element::as_node)
    .map_or(Type::Unknown, |node| builder.expression(node))
}

fn on_cycle(_db: &dyn Db, _id: salsa::Id, _file: SourceFile, _node: ElementId, _env: Env) -> Type {
  Type::Unknown
}

/// Infers a definition without arguments for enclosing lambdas.
///
/// # Panics
///
/// Panics if `id` is outside the definition table of `file`.
#[must_use]
pub fn definition_type(db: &dyn Db, file: SourceFile, id: DefinitionId) -> Type {
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let builder = Builder {
    db,
    file,
    env: Env::EMPTY,
    parsed: &parsed,
    map: &map,
  };
  builder.definition(id)
}

/// Selects `name`, using `default` if absent and joining both types if
/// presence is uncertain. Without a default, returns the attribute type.
#[must_use]
pub fn select_or(db: &dyn Db, set: &Type, name: &str, default: Option<&Lazy>) -> Type {
  match default {
    None => set.attribute(db, name),
    Some(default) if set.lacks(name) => default.force(db),
    Some(_) if set.has(name) => set.attribute(db, name),
    Some(default) => Type::union([set.attribute(db, name), default.force(db)]),
  }
}

struct Builder<'a> {
  db:     &'a dyn Db,
  file:   SourceFile,
  env:    Env,
  parsed: &'a Parsed,
  map:    &'a ScopeMap,
}

impl Builder<'_> {
  const fn expr(&self, node: ElementId) -> Expr {
    Expr {
      file: self.file,
      node,
    }
  }

  fn lazy(&self, node: Node<'_, '_>) -> Lazy {
    Lazy::Expr(self.expr(node.id()), self.env.clone())
  }

  fn infer(&self, node: Node<'_, '_>) -> Type {
    infer(self.db, self.expr(node.id()), &self.env)
  }

  // Nixpkgs binds `name = "extend"` and selects it through `${name}`.
  fn component_name(
    &self,
    component: AttributeComponent<'_, '_>,
  ) -> Option<std::borrow::Cow<'static, str>> {
    if let Some(name) = component.static_name() {
      return Some(std::borrow::Cow::Owned(name.into_owned()));
    }
    let AttributeComponent::Interpolation(interpolation) = component else {
      return None;
    };
    let expression = interpolation.expression()?;
    static_string(self.db, &self.lazy(expression.syntax())).map(std::borrow::Cow::Owned)
  }

  fn infer_optional(&self, node: Option<Expression<'_, '_>>) -> Type {
    node.map_or(Type::Unknown, |node| self.infer(node.syntax()))
  }

  fn expression(&self, node: Node<'_, '_>) -> Type {
    let inferred = self.peeled(node);
    match declared_type(self.db, self.file, node.id()) {
      None => inferred,
      Some(declared) => refine(declared, inferred),
    }
  }

  fn peeled(&self, mut node: Node<'_, '_>) -> Type {
    // Wrappers are peeled here rather than through queries, which keeps
    // the query stack shallow on deeply nested files.
    loop {
      let next = match Expression::cast(node) {
        Some(Expression::Parenthesized(inner)) => inner.expression(),
        Some(Expression::LetIn(let_in)) => let_in.body(),
        Some(Expression::With(with)) => with.body(),
        Some(Expression::Assert(assert)) => assert.body(),
        Some(_) => break,
        None => return Type::Unknown,
      };
      match next {
        Some(next) => node = next.syntax(),
        None => return Type::Unknown,
      }
    }
    let Some(expression) = Expression::cast(node) else {
      return Type::Unknown;
    };
    match expression {
      Expression::Literal(literal) => {
        match literal.kind() {
          Some(SyntaxKind::Integer) => Type::Int,
          Some(SyntaxKind::Float) => Type::Float,
          Some(SyntaxKind::Path | SyntaxKind::SearchPath) => Type::Path,
          Some(SyntaxKind::Uri) => Type::String,
          Some(SyntaxKind::Identifier) => self.reference(node.id()),
          _ => Type::Unknown,
        }
      },
      Expression::String(_) => Type::String,
      Expression::Path(_) => Type::Path,
      Expression::List(list) => {
        if list.items().nth(MAX_LIST_ITEMS).is_some() {
          return Type::List(Arc::new(Type::Unknown));
        }
        let items = list.items().map(|item| self.infer(item.syntax()));
        Type::List(Arc::new(Type::union(items)))
      },
      Expression::AttributeSet(_) => Type::Attrs(Arc::new(self.attrs(entries(node, 0)))),
      Expression::Lambda(_) => {
        Type::Function(Arc::new(Function {
          closure:   Some(Closure {
            lambda: self.expr(node.id()),
            env:    self.env.clone(),
          }),
          signature: None,
          extend:    None,
        }))
      },
      Expression::Apply(_) => self.apply(node),
      Expression::Select(select) => self.select(select),
      Expression::HasAttribute(_) => Type::Bool,
      Expression::IfThenElse(conditional) => {
        Type::union([
          self.infer_optional(conditional.then_branch()),
          self.infer_optional(conditional.else_branch()),
        ])
      },
      Expression::Unary(unary) => {
        match unary.operator() {
          Some(UnaryOperator::Not) => Type::Bool,
          Some(UnaryOperator::Negate) => {
            arithmetic(&self.infer_optional(unary.operand()), &Type::Int)
          },
          None => Type::Unknown,
        }
      },
      Expression::Binary(binary) => self.binary(binary),
      // Wrappers are peeled above; legacy `let` and errors are unknown.
      _ => Type::Unknown,
    }
  }

  fn binary(&self, binary: BinaryOperation<'_, '_>) -> Type {
    let left = || self.infer_optional(binary.left());
    let right = || self.infer_optional(binary.right());
    let Some(operator) = binary.operator() else {
      return Type::Unknown;
    };
    match operator {
      BinaryOperator::Equal
      | BinaryOperator::NotEqual
      | BinaryOperator::Less
      | BinaryOperator::Greater
      | BinaryOperator::LessEqual
      | BinaryOperator::GreaterEqual
      | BinaryOperator::And
      | BinaryOperator::Or
      | BinaryOperator::Implication => Type::Bool,
      BinaryOperator::Update => update(&left(), &right()),
      BinaryOperator::Add => pairwise(&left(), &right(), add),
      BinaryOperator::Subtract | BinaryOperator::Multiply | BinaryOperator::Divide => {
        pairwise(&left(), &right(), arithmetic)
      },
      BinaryOperator::Concatenate => {
        let element = |ty: Type| {
          match ty {
            Type::List(element) => (*element).clone(),
            _ => Type::Unknown,
          }
        };
        Type::List(Arc::new(Type::union([element(left()), element(right())])))
      },
      BinaryOperator::PipeInto => {
        let argument = binary
          .left()
          .map_or(Lazy::UNKNOWN, |argument| self.lazy(argument.syntax()));
        apply(self.db, &right(), argument)
      },
      BinaryOperator::PipeFrom => {
        let argument = binary
          .right()
          .map_or(Lazy::UNKNOWN, |argument| self.lazy(argument.syntax()));
        apply(self.db, &left(), argument)
      },
    }
  }

  fn apply(&self, node: Node<'_, '_>) -> Type {
    if let Some((kind, path)) = import_call(self.map, self.parsed, node) {
      let target = import_target(self.db, self.file, node.id())
        .map(|(_, target)| target)
        .or_else(|| {
          // `callLibs = file: import file { ... }`: the path is an argument.
          let path = static_path(self.db, &self.lazy(path))?;
          resolve_import(self.db, &path)
        });
      let Some(target) = target else {
        return Type::Unknown;
      };
      let root = file_type(self.db, target);
      return match kind {
        ImportKind::Import | ImportKind::ScopedImport | ImportKind::Module => root,
        ImportKind::CallPackage => {
          let argument = Apply::cast(node)
            .and_then(Apply::argument)
            .map_or(Lazy::UNKNOWN, |argument| {
              Lazy::Opened(Arc::new(self.lazy(argument.syntax())))
            });
          apply(self.db, &root, argument)
        },
      };
    }
    let Some(call) = Apply::cast(node) else {
      return Type::Unknown;
    };
    let function = self.infer_optional(call.function());
    let argument = call
      .argument()
      .map_or(Lazy::UNKNOWN, |argument| self.lazy(argument.syntax()));
    apply(self.db, &function, argument)
  }

  fn select(&self, select: Select<'_, '_>) -> Type {
    let (Some(value), Some(path)) = (select.value(), select.path()) else {
      return Type::Unknown;
    };
    let default = select.default().map(|default| self.lazy(default.syntax()));
    let mut current = self.infer(value.syntax());
    let mut certain = true;
    for component in path.components() {
      let Some(name) = self.component_name(component) else {
        certain = false;
        current = current.dynamic_attribute(self.db);
        continue;
      };
      if default.is_some() && current.lacks(&name) {
        // `a.b or d` where `a` is known not to have `b`.
        return default.map_or(Type::Unknown, |default| default.force(self.db));
      }
      certain &= current.has(&name);
      current = current.attribute(self.db, &name);
    }
    match default {
      Some(default) if !certain => Type::union([current, default.force(self.db)]),
      _ => current,
    }
  }

  fn reference(&self, element: ElementId) -> Type {
    let Some(reference) = self.map.reference_by_element(element) else {
      return Type::Unknown;
    };
    match &reference.resolution {
      Resolution::Definition(id) => self.definition(*id),
      Resolution::Global => global(self.db, &reference.name),
      Resolution::With(withs) => {
        with_namespace(self.parsed, self.map, withs, &reference.name, |scope| {
          self.infer(scope)
        })
        .map_or(Type::Unknown, |namespace| {
          namespace.attribute(self.db, &reference.name)
        })
      },
      Resolution::Unresolved => Type::Unknown,
    }
  }

  fn definition(&self, id: DefinitionId) -> Type {
    let definition = self.map.definition(id);
    if matches!(
      definition.kind,
      DefinitionKind::LambdaParameter
        | DefinitionKind::LambdaAlias
        | DefinitionKind::NamedParameter
    ) {
      return self.parameter(id);
    }
    let node = |id: ElementId| self.parsed.document().element(id)?.as_node();
    let mut pending = Pending::default();
    for site in &definition.sites {
      let whole = match site.kind {
        SiteKind::Binding {
          value: Some(value),
          dotted: false,
        } => {
          pending.given(node(value), Lazy::Expr(self.expr(value), self.env.clone()));
          continue;
        },
        SiteKind::Binding { dotted: true, .. } => {
          pending
            .dotted
            .extend(node(site.node).map(|binding| (binding, 1)));
          continue;
        },
        SiteKind::Inherit {
          source: Some(source),
        } => {
          Lazy::Attribute {
            value:   Arc::new(Lazy::Expr(self.expr(source), self.env.clone())),
            name:    definition.name.as_ref().into(),
            default: None,
          }
        },
        SiteKind::Inherit { source: None } => {
          // `inherit name;` reads `name` from outside; the reference
          // recorded at the name says where.
          self
            .map
            .reference_at(site.name_range.start())
            .filter(|reference| reference.range == site.name_range)
            .map_or(Lazy::UNKNOWN, |outer| {
              Lazy::Expr(self.expr(outer.element), self.env.clone())
            })
        },
        SiteKind::Binding { value: None, .. }
        | SiteKind::Parameter
        | SiteKind::NamedParameter { .. } => Lazy::UNKNOWN,
      };
      pending.whole.push(whole);
    }
    self.merge(pending).force(self.db)
  }

  fn parameter(&self, id: DefinitionId) -> Type {
    let definition = self.map.definition(id);
    let site = definition.first_site();
    let lambda = match site.kind {
      SiteKind::NamedParameter { .. } => {
        self
          .parsed
          .document()
          .element(site.node)
          .and_then(Element::as_node)
          .and_then(Node::parent)
          .and_then(Node::parent)
          .map(Node::id)
      },
      _ => Some(site.node),
    };
    let Some(lambda) = lambda.map(|node| self.expr(node)) else {
      return Type::Unknown;
    };
    let Some(argument) = self.env.argument(lambda) else {
      return parameter_bound(self.db, lambda, id);
    };
    match (definition.kind, site.kind) {
      (DefinitionKind::NamedParameter, SiteKind::NamedParameter { default }) => {
        let default = default.map(|default| Lazy::Expr(self.expr(default), self.env.clone()));
        select_or(
          self.db,
          &argument.force(self.db),
          &definition.name,
          default.as_ref(),
        )
      },
      _ => argument.force(self.db),
    }
  }

  // Each entry carries the number of path components already matched.
  fn attrs(&self, list: Vec<(Node<'_, '_>, usize)>) -> Attrs {
    let mut attrs = Attrs::default();
    let mut names = BTreeMap::<String, Pending<'_, '_>>::new();
    for (node, depth) in list {
      if let Some(binding) = Binding::cast(node) {
        let Some(path) = binding.path() else {
          attrs.rest = Rest::Open;
          continue;
        };
        let mut components = path.components().skip(depth);
        let Some(component) = components.next() else {
          continue;
        };
        let Some(name) = self.component_name(component) else {
          attrs.rest = Rest::Open;
          continue;
        };
        let entry = names.entry(name.into_owned()).or_default();
        entry.sites.push(Site {
          file:       self.file,
          node:       node.id(),
          name_range: component_range(component),
        });
        if components.next().is_some() {
          entry.dotted.push((node, depth + 1));
        } else if let Some(value) = binding.value() {
          // The value node itself, not the unparenthesised one, carries
          // the doc comment's declared type.
          entry.given(Some(value.syntax()), self.lazy(value.syntax()));
        } else {
          entry.whole.push(Lazy::UNKNOWN);
        }
      } else if let Some(inherit) = Inherit::cast(node) {
        let source = inherit_source(inherit).map(|source| self.lazy(source));
        for component in inherit.attributes() {
          let Some(name) = self.component_name(component) else {
            attrs.rest = Rest::Open;
            continue;
          };
          let element = component_element(component);
          let entry = names.entry(name.to_string()).or_default();
          entry.sites.push(Site {
            file:       self.file,
            node:       node.id(),
            name_range: element_trimmed_range(element),
          });
          // `inherit name;` reads the name's own reference.
          entry.whole.push(source.as_ref().map_or_else(
            || Lazy::Expr(self.expr(element.id()), self.env.clone()),
            |source| {
              Lazy::Attribute {
                value:   Arc::new(source.clone()),
                name:    name.as_ref().into(),
                default: None,
              }
            },
          ));
        }
      }
    }
    for (name, mut pending) in names {
      let sites = std::mem::take(&mut pending.sites);
      attrs.fields.insert(name, Field {
        sites,
        ..Field::of(self.merge(pending))
      });
    }
    attrs
  }

  // Nix merges a literal set with dotted entries, as in
  // `a = { b = 1; }; a.c = 2;`. The linter handles conflicting values.
  fn merge(&self, pending: Pending<'_, '_>) -> Lazy {
    let Pending {
      mut whole,
      mut dotted,
      literal,
      ..
    } = pending;
    match (whole.len(), dotted.is_empty()) {
      (1, true) => whole.pop().unwrap_or(Lazy::UNKNOWN),
      (0, false) => Lazy::Type(Type::Attrs(Arc::new(self.attrs(dotted)))),
      (1, false) if !literal.is_empty() => {
        dotted.extend(literal);
        Lazy::Type(Type::Attrs(Arc::new(self.attrs(dotted))))
      },
      _ => Lazy::UNKNOWN,
    }
  }
}

#[derive(Default)]
struct Pending<'doc, 'src> {
  sites:   Vec<Site>,
  // Whole bindings and inherits.
  whole:   Vec<Lazy>,
  // Remaining components of dotted bindings.
  dotted:  Vec<(Node<'doc, 'src>, usize)>,
  // Set literal entries eligible for merging.
  literal: Vec<(Node<'doc, 'src>, usize)>,
}

impl<'doc, 'src> Pending<'doc, 'src> {
  fn given(&mut self, node: Option<Node<'doc, 'src>>, value: Lazy) {
    if let Some(set) = node
      .map(unparenthesise)
      .filter(|set| AttributeSet::cast(*set).is_some_and(|set| !is_recursive_set(set)))
    {
      self.literal.extend(entries(set, 0));
    }
    self.whole.push(value);
  }
}

// An unknown inner namespace can shadow a known outer field.
pub(crate) fn with_namespace(
  parsed: &Parsed,
  map: &ScopeMap,
  withs: &[WithId],
  name: &str,
  namespace: impl Fn(Node<'_, '_>) -> Type,
) -> Option<Type> {
  withs.iter().find_map(|with| {
    let ty = parsed
      .document()
      .element(map.with_scope(*with).node)
      .and_then(Element::as_node)
      .and_then(With::cast)
      .and_then(With::scope)
      .map_or(Type::Unknown, |scope| namespace(scope.syntax()));
    (!ty.lacks(name)).then_some(ty)
  })
}

fn entries<'doc, 'src>(set: Node<'doc, 'src>, depth: usize) -> Vec<(Node<'doc, 'src>, usize)> {
  set
    .child_nodes()
    .filter(|node| matches!(node.kind(), SyntaxKind::Binding | SyntaxKind::Inherit))
    .map(|node| (node, depth))
    .collect()
}

// Keep lambda parameters alongside declared signatures. A declared function
// can also be a callable set with __functor.
pub(super) fn refine(declared: Type, inferred: Type) -> Type {
  match (declared, inferred) {
    (Type::Function(declared), Type::Function(inferred))
      if inferred.closure.is_some() && declared.closure.is_none() =>
    {
      Type::Function(Arc::new(Function {
        closure:   inferred.closure.clone(),
        signature: declared.signature.clone(),
        extend:    None,
      }))
    },
    (declared @ Type::Function(_), Type::Attrs(_)) | (declared, Type::Unknown) => declared,
    (_, inferred) => inferred,
  }
}

fn global(db: &dyn Db, name: &str) -> Type {
  match name {
    "builtins" => builtins_type(db),
    "true" | "false" => Type::Bool,
    "null" => Type::Null,
    name => {
      builtin_type(name)
        .or_else(|| name.strip_prefix("__").and_then(builtin_type))
        .unwrap_or_default()
    },
  }
}

/// Returns the configured `builtins` set with known signatures.
#[salsa::tracked(returns(clone))]
pub fn builtins_type(db: &dyn Db) -> Type {
  let fields = db
    .settings()
    .builtins(db)
    .iter()
    .map(|name| {
      let ty = if name == "builtins" {
        Type::any_attrs()
      } else {
        builtin_type(name).unwrap_or_default()
      };
      (name.clone(), Field {
        doc: Some(super::model::Doc::Builtin(name.as_str().into())),
        ..Field::of(Lazy::Type(ty))
      })
    })
    .collect::<Vec<_>>();
  Type::attrs(fields, false)
}

// In `left // right`, an open right side may override any left field.
pub(super) fn update(left: &Type, right: &Type) -> Type {
  let (left, right) = match (left, right) {
    (Type::Attrs(left), Type::Attrs(right)) => (Arc::clone(left), Arc::clone(right)),
    (Type::Attrs(left), Type::Unknown) => (Arc::clone(left), Arc::new(open())),
    (Type::Unknown, Type::Attrs(right)) => (Arc::new(open()), Arc::clone(right)),
    (Type::Unknown, Type::Unknown) => return Type::any_attrs(),
    _ => return Type::Unknown,
  };
  let mut merged = (*left).clone();
  if !matches!(right.rest, Rest::Closed) {
    // Any key of the left side may be overridden by an unknown one.
    for field in merged.fields.values_mut() {
      field.value = match &right.rest {
        Rest::Values(ty) => Lazy::Type(Type::union([field.value.force_cheap(), ty.clone()])),
        Rest::Closed | Rest::Open => Lazy::UNKNOWN,
      };
    }
  }
  for (name, field) in &right.fields {
    let mut field = field.clone();
    if let Some(left) = left.fields.get(name) {
      field.optional &= left.optional;
    }
    merged.fields.insert(name.clone(), field);
  }
  merged.rest = match (&left.rest, &right.rest) {
    (Rest::Open, _) | (_, Rest::Open) => Rest::Open,
    (Rest::Closed, rest) | (rest, Rest::Closed) => rest.clone(),
    (Rest::Values(left), Rest::Values(right)) => {
      Rest::Values(Type::union([left.clone(), right.clone()]))
    },
  };
  Type::Attrs(Arc::new(merged))
}

const fn open() -> Attrs {
  Attrs {
    fields: BTreeMap::new(),
    rest:   Rest::Open,
  }
}

impl Lazy {
  fn force_cheap(&self) -> Type {
    match self {
      Self::Type(ty) => ty.clone(),
      _ => Type::Unknown,
    }
  }
}

fn pairwise(left: &Type, right: &Type, operation: fn(&Type, &Type) -> Type) -> Type {
  Type::union(left.members().iter().flat_map(|left| {
    right
      .members()
      .iter()
      .map(move |right| operation(left, right))
  }))
}

fn arithmetic(left: &Type, right: &Type) -> Type {
  match (left, right) {
    (Type::Int, Type::Int) => Type::Int,
    (Type::Float, Type::Int | Type::Float) | (Type::Int, Type::Float) => Type::Float,
    _ => Type::number(),
  }
}

fn add(left: &Type, right: &Type) -> Type {
  match (left, right) {
    (Type::String, _) => Type::String,
    (Type::Path, _) => Type::Path,
    (Type::Int | Type::Float, _) | (_, Type::Int | Type::Float) => arithmetic(left, right),
    (_, Type::String | Type::Path) => Type::union([Type::String, Type::Path]),
    _ => Type::Unknown,
  }
}

pub(super) fn static_path(db: &dyn Db, value: &Lazy) -> Option<PathBuf> {
  let Lazy::Expr(expr, _) = literal_source(db, value, MAX_PATH_HOPS)? else {
    return None;
  };
  let parsed = parse(db, expr.file);
  let map = scopes(db, expr.file);
  Paths::new(db, expr.file, &parsed, &map).of(parsed.document().element(expr.node)?.as_node()?)
}

pub(super) fn static_string(db: &dyn Db, value: &Lazy) -> Option<String> {
  match literal_source(db, value, MAX_PATH_HOPS)? {
    Lazy::String(name) => Some(name.to_string()),
    Lazy::Expr(expr, _) => {
      let parsed = parse(db, expr.file);
      plain_string(StringExpression::cast(
        parsed.document().element(expr.node)?.as_node()?,
      )?)
    },
    _ => None,
  }
}

// Follow local bindings and known arguments until a non-name expression
// or the hop limit. Parentheses do not consume hops.
pub(super) fn literal_source(db: &dyn Db, value: &Lazy, hops: u32) -> Option<Lazy> {
  let hops = hops.checked_sub(1)?;
  let Lazy::Expr(expr, env) = value else {
    return Some(value.clone());
  };
  let parsed = parse(db, expr.file);
  // A plain `inherit name` refers to the parameter through a token.
  let node = parsed
    .document()
    .element(expr.node)?
    .as_node()
    .map_or(expr.node, |node| unparenthesise(node).id());
  let map = scopes(db, expr.file);
  let Some(reference) = map.reference_by_element(node) else {
    return Some(Lazy::Expr(Expr { node, ..*expr }, env.clone()));
  };
  let definition = map.definition(reference.definition()?);
  let site = definition.first_site();
  let next = if let Some(value) = definition.bound_value() {
    Lazy::Expr(
      Expr {
        file: expr.file,
        node: value,
      },
      env.clone(),
    )
  } else if let SiteKind::Inherit { source: Some(node) } = site.kind {
    Lazy::Attribute {
      value:   Arc::new(Lazy::Expr(Expr { node, ..*expr }, env.clone())),
      name:    definition.name.as_ref().into(),
      default: None,
    }
  } else if (definition.kind, site.kind) == (DefinitionKind::LambdaParameter, SiteKind::Parameter) {
    let lambda = Expr {
      file: expr.file,
      node: site.node,
    };
    env.argument(lambda)?.clone()
  } else {
    return None;
  };
  literal_source(db, &next, hops)
}

fn parameter_bound(db: &dyn Db, lambda: Expr, id: DefinitionId) -> Type {
  let map = scopes(db, lambda.file);
  let definition = map.definition(id);
  let given = given(db, lambda, definition);
  if let Some((root, path)) = &given {
    let evaluated = super::eval::type_at(db, *root, Arc::clone(path));
    // The source of the library has the types of its functions.
    if definition.kind == DefinitionKind::NamedParameter
      && &*definition.name == "lib"
      && matches!(evaluated, Type::Attrs(_))
      && let Some(lib) = nixpkgs_lib(db, lambda.file)
    {
      return with_uses(lib_type(db, *lib), &evaluated);
    }
    if !evaluated.is_unknown() {
      return evaluated;
    }
  }
  if let Some(inputs) = flake_inputs(db, lambda.file, lambda.node) {
    match definition.kind {
      DefinitionKind::NamedParameter => {
        if let Some(input) = inputs.field(&definition.name) {
          return input.ty(db);
        }
      },
      DefinitionKind::LambdaAlias => {
        // Known flake inputs take precedence over fields inferred from the pattern.
        let mut fields = pattern_type(db, lambda)
          .as_ref()
          .map(Type::fields)
          .into_iter()
          .flatten()
          .map(|(name, field)| (name.to_owned(), field.clone()))
          .collect::<BTreeMap<_, _>>();
        fields.extend(
          inputs
            .fields()
            .into_iter()
            .map(|(name, field)| (name.to_owned(), field.clone())),
        );
        return Type::attrs(fields, true);
      },
      _ => return inputs,
    }
  }
  if definition.kind == DefinitionKind::LambdaAlias {
    return pattern_type(db, lambda).unwrap_or_default();
  }
  if definition.kind == DefinitionKind::NamedParameter
    && given.is_none()
    && let Some((root, path)) = eval_root(db, lambda, &definition.name)
  {
    let evaluated = Lazy::Eval(root, path).force(db);
    if !evaluated.is_unknown() {
      return evaluated;
    }
  }
  if let Some(declared) = declared_parameter(db, lambda, definition) {
    return declared;
  }
  let uses = parameter_uses(db, lambda.file)
    .get(&id)
    .map_or(Type::Unknown, |uses| uses.to_type(MAX_USE_DEPTH));
  if definition.kind == DefinitionKind::NamedParameter
    && &*definition.name == "lib"
    && let Some(lib) = nixpkgs_lib(db, lambda.file)
  {
    return with_uses(lib_type(db, *lib), &uses);
  }
  if definition.kind == DefinitionKind::NamedParameter
    && &*definition.name == "inputs"
    && let Some(inputs) = project_inputs(db, lambda.file)
  {
    return with_uses(inputs, &uses);
  }
  uses
}

// Modules often receive `specialArgs = { inherit inputs; }`. Overlay the
// nearest flake's inputs on tack pins and leave room for other arguments.
#[salsa::tracked(returns(clone))]
fn project_inputs(db: &dyn Db, file: SourceFile) -> Option<Type> {
  let inputs = db.settings().inputs(db);
  let path = normalise(file.path(db));
  let mut fields = BTreeMap::new();
  for (name, source) in inputs
    .tack_project(&path)
    .into_iter()
    .flat_map(|project| &project.pins)
  {
    fields.insert(name.clone(), input_field(db, source));
  }
  if let Some(flake) = enclosing_flakes(db, &path).into_iter().next() {
    let own = flake
      .path(db)
      .parent()
      .and_then(|dir| inputs.flakes.get(dir));
    for (name, source) in own.into_iter().flatten() {
      fields.insert(name.clone(), input_field(db, source));
    }
    if let Some(outputs) = flake_outputs(db, flake) {
      fields.insert("self".to_owned(), Field::of(outputs));
    }
  }
  (!fields.is_empty()).then(|| Type::attrs(fields, true))
}

// Keep the resolver open for pins whose sources we could not locate.
#[salsa::tracked(returns(clone))]
fn tack_pins(db: &dyn Db, file: SourceFile) -> Option<Type> {
  let inputs = db.settings().inputs(db);
  let project = inputs.tack_resolver(&normalise(file.path(db)))?;
  let mut fields = project
    .pins
    .iter()
    .map(|(name, source)| (name.clone(), input_field(db, source)))
    .collect::<Vec<_>>();
  fields.extend(
    ["_meta", "_patched"].map(|name| (name.to_owned(), Field::of(Lazy::Type(Type::any_attrs())))),
  );
  Some(Type::attrs(fields, true))
}

fn input_field(db: &dyn Db, source: &Path) -> Field {
  Field::of(flake_outputs(db, db.load(&source.join("flake.nix"))).unwrap_or(Lazy::UNKNOWN))
}

// Nix also supplies inputs whose source paths we could not resolve.
#[salsa::tracked(returns(clone))]
fn flake_inputs(db: &dyn Db, file: SourceFile, node: ElementId) -> Option<Type> {
  let path = file.path(db);
  if !is_flake(path) {
    return None;
  }
  let parsed = parse(db, file);
  let outputs = outputs_function(&parsed)?;
  if outputs.syntax().id() != node {
    return None;
  }
  let dir = path.parent()?;
  let mut names = declarations(&parsed)
    .into_iter()
    .map(|declaration| declaration.name)
    .collect::<BTreeSet<_>>();
  names.extend(
    outputs
      .parameter_pattern()
      .into_iter()
      .flat_map(nixon::ast::ParameterPattern::parameters)
      .filter_map(|parameter| Some(parameter.name()?.text().to_owned())),
  );
  let inputs = db.settings().inputs(db);
  let mut fields = names
    .into_iter()
    .filter(|name| name != "self")
    .filter_map(|name| {
      let source = inputs.flake_input(dir, &name)?;
      Some((name, input_field(db, source)))
    })
    .collect::<Vec<_>>();
  fields.extend(flake_outputs(db, file).map(|outputs| ("self".to_owned(), Field::of(outputs))));
  Some(Type::attrs(fields, true))
}

// A flake input exposes source metadata alongside its outputs.
fn flake_outputs(db: &dyn Db, flake: SourceFile) -> Option<Lazy> {
  let parsed = parse(db, flake);
  let body = outputs_function(&parsed)?.body()?;
  Some(Lazy::Opened(Arc::new(Lazy::Expr(
    Expr {
      file: flake,
      node: body.syntax().id(),
    },
    Env::EMPTY,
  ))))
}

// The arguments of a module are those of its scope. `pkgs` can occur anywhere.
// Infer lib separately from Nixpkgs source.
fn eval_root(db: &dyn Db, lambda: Expr, name: &str) -> Option<(Root, Arc<[String]>)> {
  let argument = module::arguments(db, lambda.file, lambda.node, name)
    .into_iter()
    .next();
  argument.or_else(|| {
    let packages = (name == "pkgs").then(|| super::eval::packages(db, lambda.file))??;
    Some((Root::Packages(packages), Arc::default()))
  })
}

// Prefer the nearest flake's nixpkgs input to <nixpkgs>.
#[salsa::tracked]
fn nixpkgs_lib(db: &dyn Db, file: SourceFile) -> Option<SourceFile> {
  let root = crate::arguments::nixpkgs(db, file)?;
  resolve_import(db, &normalise(&root.join("lib")))
}

// Leave lib open for extensions supplied by callers.
#[salsa::tracked(returns(clone), cycle_result = lib_cycle)]
fn lib_type(db: &dyn Db, lib: SourceFile) -> Type {
  root_expr(db, lib).map_or(Type::Unknown, |root| {
    Lazy::Opened(Arc::new(Lazy::Expr(root, Env::EMPTY))).force(db)
  })
}

fn lib_cycle(_db: &dyn Db, _id: salsa::Id, _lib: SourceFile) -> Type {
  Type::Unknown
}

// Uses such as lib.nvim.x can reveal fields added by an extension.
fn with_uses(lib: Type, uses: &Type) -> Type {
  if lib.is_unknown() {
    return uses.clone();
  }
  let extra = uses
    .fields()
    .into_iter()
    .filter(|(name, _)| lib.field(name).is_none())
    .map(|(name, field)| (name.to_owned(), field.clone()))
    .collect::<Vec<_>>();
  if extra.is_empty() {
    return lib;
  }
  let mut fields = lib
    .fields()
    .into_iter()
    .map(|(name, field)| (name.to_owned(), field.clone()))
    .collect::<Vec<_>>();
  fields.extend(extra);
  Type::attrs(fields, true)
}

/// The type of a function's parameter when no argument is known: the
/// parameters as a set, or the shape the parameter's uses imply.
#[must_use]
pub fn parameter_type(db: &dyn Db, lambda: Expr) -> Type {
  if let Some(parameters) = pattern_type(db, lambda) {
    return parameters;
  }
  let map = scopes(db, lambda.file);
  let parsed = parse(db, lambda.file);
  let argument = parsed
    .document()
    .element(lambda.node)
    .and_then(Element::as_node)
    .and_then(Lambda::cast)
    .and_then(Lambda::parameter);
  let definition = argument.and_then(|token| {
    map
      .definition_at(token.range().start())
      .filter(|definition| definition.name_range() == token.range())
  });
  definition.map_or(Type::Unknown, |definition| {
    parameter_bound(db, lambda, definition.id)
  })
}

fn pattern_type(db: &dyn Db, lambda: Expr) -> Option<Type> {
  let parsed = parse(db, lambda.file);
  let map = scopes(db, lambda.file);
  let node = parsed.document().element(lambda.node)?.as_node()?;
  let set = Lambda::cast(node)?.parameter_pattern()?;
  let mut fields = Vec::new();
  for parameter in set.parameters() {
    let Some(name) = parameter.name() else {
      continue;
    };
    let ty = map
      .definition_at(name.range().start())
      .filter(|definition| definition.name_range() == name.range())
      .map_or(Type::Unknown, |definition| {
        parameter_bound(db, lambda, definition.id)
      });
    fields.push((name.text().to_owned(), Field {
      sites: vec![Site {
        file:       lambda.file,
        node:       parameter.syntax().id(),
        name_range: name.range(),
      }],
      optional: parameter.default().is_some(),
      ..Field::of(Lazy::Type(ty))
    }));
  }
  Some(Type::attrs(fields, set.has_ellipsis()))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Uses {
  fields: BTreeMap<String, Self>,
}

impl Uses {
  fn to_type(&self, depth: usize) -> Type {
    if self.fields.is_empty() || depth == 0 {
      return Type::Unknown;
    }
    let fields = self
      .fields
      .iter()
      .take(MAX_USE_FIELDS)
      .map(|(name, uses)| (name.clone(), Field::of(Lazy::Type(uses.to_type(depth - 1)))));
    Type::attrs(fields, true)
  }
}

// `x: x.a.b` requires a.b. Tests and selections with defaults do not
// require the field to exist, so they impose no constraint.
#[salsa::tracked(returns(clone))]
fn parameter_uses(db: &dyn Db, file: SourceFile) -> Arc<HashMap<DefinitionId, Uses>> {
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let mut uses = HashMap::<DefinitionId, Uses>::new();
  for reference in map.references() {
    let Resolution::Definition(id) = reference.resolution else {
      continue;
    };
    if !matches!(
      map.definition(id).kind,
      DefinitionKind::LambdaParameter | DefinitionKind::NamedParameter
    ) {
      continue;
    }
    let Some(node) = parsed
      .document()
      .element(reference.element)
      .and_then(Element::as_node)
    else {
      continue;
    };
    let Some(select) = node.parent().and_then(Select::cast) else {
      continue;
    };
    if select.default().is_some() || select.value().is_none_or(|value| value.syntax() != node) {
      continue;
    }
    let Some(path) = select.path() else {
      continue;
    };
    let mut current = uses.entry(id).or_default();
    for component in path.components().take(MAX_USE_DEPTH) {
      let Some(name) = component.static_name() else {
        break;
      };
      current = current.fields.entry(name.into_owned()).or_default();
    }
  }
  Arc::new(uses)
}
