//! Gradual types, lazy values and their environments.

use std::{borrow::Cow, collections::BTreeMap, sync::Arc};

use nixon::{ElementId, TextRange};

use super::{
  Root,
  bounds::{MAX_ENV_DEPTH, MAX_MATCH_FIELDS, MAX_UNION},
  eval::{type_at, value_site},
  infer::{infer, select_or},
};
use crate::{Db, SourceFile};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Expr {
  pub file: SourceFile,
  /// For `inherit`, this points to the individual name being read.
  pub node: ElementId,
}

/// One place that binds a name.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Site {
  pub file:       SourceFile,
  /// Points to the enclosing `Binding`, `Inherit`, `Parameter` or `Lambda`.
  pub node:       ElementId,
  /// The range of the name (trimmed for quoted names).
  pub name_range: TextRange,
}

impl Site {
  /// Returns the doc comment there, following a plain `inherit`.
  #[must_use]
  pub fn doc_comment(self, db: &dyn Db) -> Option<Doc> {
    let parsed = crate::parse(db, self.file);
    let node = parsed.document().element(self.node)?.as_node()?;
    if let Some(text) = crate::syntax::doc_comment(node) {
      return Some(Doc::Text(text.into()));
    }
    if node.kind() != nixon::SyntaxKind::Inherit {
      return None;
    }
    // A plain `inherit a b;` reads each name separately from the outer
    // scope. A sourced inherit instead follows Lazy::Attribute below.
    let scopes = crate::scopes(db, self.file);
    let reference = scopes.reference_at(self.name_range.start())?;
    if reference.range != self.name_range {
      return None;
    }
    let crate::scope::Resolution::Definition(id) = reference.resolution else {
      return None;
    };
    let binding = parsed
      .document()
      .element(scopes.definition(id).node())?
      .as_node()?;
    crate::syntax::doc_comment(binding).map(|text| Doc::Text(text.into()))
  }
}

/// Static information about a value if evaluation succeeds.
///
/// [`Type::Unknown`] is compatible with every type. Inference leaves
/// mismatch diagnostics to callers.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum Type {
  #[default]
  Unknown,
  /// Unions ignore branches that terminate with `throw` or `abort`.
  Never,
  Bool,
  /// A 64-bit integer.
  Int,
  Float,
  String,
  Path,
  Null,
  List(Arc<Self>),
  Attrs(Arc<Attrs>),
  Function(Arc<Function>),
  /// [`Type::union`] flattens nested unions and collapses the result to
  /// [`Type::Unknown`] if a member is unknown or the width exceeds
  /// [`MAX_UNION`].
  Union(Arc<[Self]>),
  /// A type variable of a declared signature, such as `a` in
  /// `map :: (a -> b) -> [a] -> [b]`.
  Var(Arc<str>),
}

/// An attribute set with known fields and a rule for additional keys.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Attrs {
  pub fields: BTreeMap<String, Field>,
  pub rest:   Rest,
}

/// The attributes of a set beyond its known fields.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub enum Rest {
  #[default]
  Closed,
  /// Dynamic keys, `...` and partially known sets allow any extra fields.
  Open,
  /// There may be others, all of this type, as in `{ [String] :: a }`.
  Values(Type),
}

/// One known attribute of a set.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Field {
  /// Definitions in source order. For example, `a.b = 1; a.c = 2;` gives
  /// `a` two sites. Attributes inferred without a binding have none.
  pub sites:    Vec<Site>,
  pub value:    Lazy,
  /// Whether the attribute may be missing, as a parameter with a default or
  /// `name? :: T` in a signature.
  pub optional: bool,
  /// Documentation supplied independently of source sites. [`Field::doc`]
  /// also consults the first site.
  pub doc:      Option<Doc>,
}

/// Documentation of an attribute.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Doc {
  /// Markdown text.
  Text(Arc<str>),
  /// The attribute is `builtins.<name>`, documented by the Nix in use.
  Builtin(Arc<str>),
}

impl Field {
  /// A field with one value and no sites.
  #[must_use]
  pub const fn of(value: Lazy) -> Self {
    Self {
      sites: Vec::new(),
      value,
      optional: false,
      doc: None,
    }
  }

  /// Forces the field's lazy value to obtain its type.
  #[must_use]
  pub fn ty(&self, db: &dyn Db) -> Type {
    self.value.force(db)
  }

  /// Falls back to the first definition's doc comment, following
  /// `inherit` to the original binding if needed, and an evaluated value to
  /// the source it was defined in.
  #[must_use]
  pub fn doc(&self, db: &dyn Db) -> Option<Doc> {
    self.follow(db, |field| {
      field
        .doc
        .clone()
        .or_else(|| field.sites.first()?.doc_comment(db))
        .or_else(|| {
          let Lazy::Eval(root @ Root::Value(_), path) = &field.value else {
            return None;
          };
          value_site(db, *root, Arc::clone(path))?.doc_comment(db)
        })
    })
  }

  /// Returns the root and attribute path evaluated by this field,
  /// following `inherit` / attribute chains if needed.
  #[must_use]
  pub fn eval_path(&self, db: &dyn Db) -> Option<(Root, Arc<[String]>)> {
    self.follow(db, |field| {
      match &field.value {
        Lazy::Eval(root, path) => Some((*root, Arc::clone(path))),
        _ => None,
      }
    })
  }

  /// Returns the package set and the path inside it if this field refers to
  /// an evaluated package.
  #[must_use]
  pub fn package_path(&self, db: &dyn Db) -> Option<(Root, Arc<[String]>)> {
    self
      .eval_path(db)
      .filter(|(root, _)| matches!(root, Root::Packages(_)))
  }

  fn follow<T>(&self, db: &dyn Db, mut check: impl FnMut(&Self) -> Option<T>) -> Option<T> {
    let mut field = Cow::Borrowed(self);
    // Inherits of inherits are followed a few times, not around cycles.
    for _ in 0..8 {
      if let Some(result) = check(&field) {
        return Some(result);
      }
      let Lazy::Attribute { value, name, .. } = &field.value else {
        return None;
      };
      let source = value.force(db).field(name)?.clone();
      field = Cow::Owned(source);
    }
    None
  }
}

/// A lambda can have a declared signature as well as an inferred type.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Function {
  /// The lambda and the arguments of the lambdas around it.
  pub closure:   Option<Closure>,
  /// The declared type, from a doc comment or the builtin table, with the
  /// arguments applied so far.
  pub signature: Option<Signature>,
  /// The fixed point extended by this function, for `lib.extend`.
  pub extend:    Option<Arc<Fixpoint>>,
}

/// A Nixpkgs fixed point with overlays applied in order.
/// Each overlay sees the final result and the layers below it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Fixpoint {
  /// The function of the result, `final: { ... }`.
  pub function: Lazy,
  /// The overlays, `final: prev: { ... }`, from the innermost out.
  pub overlays: Arc<[Lazy]>,
  /// Whether the result has `__unfix__`, as `fix'` gives.
  pub unfix:    bool,
  /// The name of the attribute extending the result, as `extend`, and
  /// the binding defining it.
  pub extender: Option<(Arc<str>, Site)>,
}

/// A lambda closed over the arguments of the lambdas around it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Closure {
  pub lambda: Expr,
  /// The arguments of the lambdas enclosing it.
  pub env:    Env,
}

/// A curried signature and its arguments so far. Type variables are
/// instantiated once all arguments are available. For example, `map`
/// takes `a -> b` and `[a]` and returns `[b]`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Signature {
  /// Identity from the builtin table, retained through partial application.
  pub(super) builtin: Option<&'static str>,
  /// The parameters of the curried chain, at least one.
  pub parameters:     Arc<[Type]>,
  /// The result after the last parameter.
  pub result:         Type,
  /// The arguments given so far, fewer than the parameters.
  pub args:           Arc<[Lazy]>,
}

impl Signature {
  /// Returns the builtin this is a call of, also through aliases and
  /// partial application.
  #[must_use]
  pub const fn builtin(&self) -> Option<&'static str> {
    self.builtin
  }
}

/// A value computed when asked for.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Lazy {
  /// A name supplied by a builtin, without a Nix source expression.
  String(Arc<str>),
  /// A finite string array read from local JSON.
  Strings(Arc<[Arc<str>]>),
  /// The value of an expression in an environment.
  Expr(Expr, Env),
  /// Reads a field for `inherit (e) name;` or a function parameter.
  /// Uses the default only when the field is known to be absent.
  Attribute {
    value:   Arc<Self>,
    name:    Arc<str>,
    /// What a missing attribute stands for.
    default: Option<Arc<Self>>,
  },
  /// A set with more attributes of unknown type than the value says, as
  /// `callPackage` passes the given arguments with others from the
  /// package set.
  Opened(Arc<Self>),
  /// A value known already.
  Type(Type),
  /// What evaluation knows at `path` below `root`
  /// (see [`super::eval`]).
  Eval(Root, Arc<[String]>),
  /// A fixed point of nixpkgs' library (see [`super::fixpoint`]).
  Fixpoint(Arc<Fixpoint>),
}

impl Lazy {
  pub const UNKNOWN: Self = Self::Type(Type::Unknown);

  /// Resolves the deferred type, including any evaluation lookup.
  #[must_use]
  pub fn force(&self, db: &dyn Db) -> Type {
    match self {
      Self::String(_) => Type::String,
      Self::Strings(_) => Type::List(Arc::new(Type::String)),
      Self::Expr(expr, env) => infer(db, *expr, env),
      Self::Attribute {
        value,
        name,
        default,
      } => {
        let set = value.force(db);
        select_or(db, &set, name, default.as_deref())
      },
      Self::Opened(value) => {
        match value.force(db) {
          Type::Attrs(attrs) => {
            Type::Attrs(Arc::new(Attrs {
              fields: attrs.fields.clone(),
              rest:   Rest::Open,
            }))
          },
          _ => Type::Unknown,
        }
      },
      Self::Type(ty) => ty.clone(),
      Self::Eval(root, path) => type_at(db, *root, Arc::clone(path)),
      Self::Fixpoint(fixpoint) => super::fixpoint::force(db, fixpoint),
    }
  }

  /// Checks whether an environment or one of its arguments binds
  /// `lambda`'s parameter.
  #[must_use]
  pub fn mentions(&self, lambda: Expr) -> bool {
    match self {
      Self::Expr(_, env) => env.mentions(lambda),
      Self::Attribute { value, default, .. } => {
        value.mentions(lambda)
          || default
            .as_ref()
            .is_some_and(|default| default.mentions(lambda))
      },
      Self::Opened(value) => value.mentions(lambda),
      Self::Fixpoint(fixpoint) => {
        fixpoint.function.mentions(lambda)
          || fixpoint
            .overlays
            .iter()
            .any(|overlay| overlay.mentions(lambda))
      },
      Self::Type(_) | Self::Eval(..) | Self::String(_) | Self::Strings(_) => false,
    }
  }

  /// How deeply arguments nest inside this value's environments.
  fn depth(&self) -> u8 {
    match self {
      Self::Expr(_, env) => env.depth(),
      Self::Attribute { value, default, .. } => {
        value
          .depth()
          .max(default.as_ref().map_or(0, |default| default.depth()))
      },
      Self::Opened(value) => value.depth(),
      Self::Fixpoint(fixpoint) => {
        fixpoint
          .overlays
          .iter()
          .map(Self::depth)
          .fold(fixpoint.function.depth(), u8::max)
      },
      Self::Type(_) | Self::Eval(..) | Self::String(_) | Self::Strings(_) => 0,
    }
  }
}

/// Arguments bound to enclosing lambdas. Inference estimates missing
/// arguments from parameter uses.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Env(Option<Arc<Frame>>);

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Frame {
  lambda:   Expr,
  argument: Lazy,
  parent:   Env,
  depth:    u8,
}

impl Env {
  /// The environment with no arguments known.
  pub const EMPTY: Self = Self(None);

  /// Binds `argument` to `lambda` in a new environment. Arguments that
  /// would exceed [`MAX_ENV_DEPTH`] become unknown.
  #[must_use]
  pub fn with(&self, lambda: Expr, argument: Lazy) -> Self {
    let nested = argument.depth().max(self.depth());
    let (argument, depth) = if nested >= MAX_ENV_DEPTH {
      (Lazy::UNKNOWN, 1)
    } else {
      (argument, nested + 1)
    };
    Self(Some(Arc::new(Frame {
      lambda,
      argument,
      parent: self.clone(),
      depth,
    })))
  }

  /// Returns the argument passed to `lambda`, if known.
  #[must_use]
  pub fn argument(&self, lambda: Expr) -> Option<&Lazy> {
    let mut current = self.0.as_deref();
    while let Some(frame) = current {
      if frame.lambda == lambda {
        return Some(&frame.argument);
      }
      current = frame.parent.0.as_deref();
    }
    None
  }

  /// Returns whether an argument of `lambda` is in the environment or in
  /// the environments of its arguments.
  #[must_use]
  pub fn mentions(&self, lambda: Expr) -> bool {
    let mut current = self.0.as_deref();
    while let Some(frame) = current {
      if frame.lambda == lambda || frame.argument.mentions(lambda) {
        return true;
      }
      current = frame.parent.0.as_deref();
    }
    false
  }

  /// Returns whether no argument is known.
  #[must_use]
  pub const fn is_empty(&self) -> bool {
    self.0.is_none()
  }

  fn depth(&self) -> u8 {
    self.0.as_ref().map_or(0, |frame| frame.depth)
  }

  /// Filters arguments in order, reusing the environment if all survive.
  #[must_use]
  pub(super) fn restrict(&self, keep: &dyn Fn(Expr) -> bool) -> Self {
    let mut frames = Vec::new();
    let mut current = self.0.as_deref();
    let mut dropped = false;
    while let Some(frame) = current {
      if keep(frame.lambda) {
        frames.push(frame);
      } else {
        dropped = true;
      }
      current = frame.parent.0.as_deref();
    }
    if !dropped {
      return self.clone();
    }
    frames.iter().rev().fold(Self::EMPTY, |env, frame| {
      Self(Some(Arc::new(Frame {
        lambda:   frame.lambda,
        argument: frame.argument.clone(),
        depth:    frame.argument.depth().max(env.depth()).saturating_add(1),
        parent:   env,
      })))
    })
  }
}

impl Type {
  /// Flattens and deduplicates a union. An unknown member or more than
  /// [`MAX_UNION`] distinct members yields [`Type::Unknown`].
  ///
  /// [`Type::Never`] is the empty union. `[Never]` drops out alongside
  /// other lists.
  #[must_use]
  pub fn union(types: impl IntoIterator<Item = Self>) -> Self {
    let mut members: Vec<Self> = Vec::new();
    for ty in types {
      let parts = match ty {
        Self::Unknown => return Self::Unknown,
        Self::Never => continue,
        Self::Union(parts) => parts.to_vec(),
        other => vec![other],
      };
      for part in parts {
        if !members.contains(&part) {
          members.push(part);
        }
      }
      if members.len() > MAX_UNION {
        return Self::Unknown;
      }
    }
    // The empty list `[Never]` is any other list too.
    let empty = Self::List(Arc::new(Self::Never));
    if members.len() > 1
      && members.contains(&empty)
      && members
        .iter()
        .any(|member| matches!(member, Self::List(_)) && *member != empty)
    {
      members.retain(|member| *member != empty);
    }
    match members.len() {
      0 => Self::Never,
      1 => members.pop().unwrap_or_default(),
      _ => Self::Union(members.into()),
    }
  }

  /// `int | float`, which signatures spell `Number`.
  #[must_use]
  pub fn number() -> Self {
    Self::Union(Arc::new([Self::Int, Self::Float]))
  }

  /// An open set with no known attributes.
  #[must_use]
  pub fn any_attrs() -> Self {
    Self::Attrs(Arc::new(Attrs {
      fields: BTreeMap::new(),
      rest:   Rest::Open,
    }))
  }

  /// A set with these attributes and others of any type when `open`.
  #[must_use]
  pub fn attrs(fields: impl IntoIterator<Item = (String, Field)>, open: bool) -> Self {
    Self::Attrs(Arc::new(Attrs {
      fields: fields.into_iter().collect(),
      rest:   if open { Rest::Open } else { Rest::Closed },
    }))
  }

  /// Flattens curried signatures so `a -> (b -> c)` becomes `a -> b -> c`.
  #[must_use]
  pub fn function(parameter: Self, result: Self) -> Self {
    let (parameters, result) = match result {
      Self::Function(function) if function.closure.is_none() => {
        match &function.signature {
          Some(signature) if signature.args.is_empty() => {
            let mut parameters = vec![parameter];
            parameters.extend(signature.parameters.iter().cloned());
            (parameters, signature.result.clone())
          },
          _ => (vec![parameter], Self::Function(function)),
        }
      },
      result => (vec![parameter], result),
    };
    Self::Function(Arc::new(Function {
      closure:   None,
      signature: Some(Signature {
        builtin: None,
        parameters: parameters.into(),
        result,
        args: Arc::new([]),
      }),
      extend:    None,
    }))
  }

  /// Returns whether nothing is known.
  #[must_use]
  pub const fn is_unknown(&self) -> bool {
    matches!(self, Self::Unknown)
  }

  /// Returns the attribute set, if the value is known to be one.
  #[must_use]
  pub fn as_attrs(&self) -> Option<&Attrs> {
    match self {
      Self::Attrs(attrs) => Some(attrs),
      _ => None,
    }
  }

  /// Returns the function, if the value is known to be one.
  #[must_use]
  pub fn as_function(&self) -> Option<&Function> {
    match self {
      Self::Function(function) => Some(function),
      _ => None,
    }
  }

  /// Returns the members of a union, or the type itself.
  #[must_use]
  pub fn members(&self) -> &[Self] {
    match self {
      Self::Union(members) => members,
      other => std::slice::from_ref(other),
    }
  }

  /// True when `a.name or d` is known to take the fallback.
  #[must_use]
  pub fn lacks(&self, name: &str) -> bool {
    match self {
      Self::Unknown | Self::Never | Self::Var(_) => false,
      Self::Attrs(attrs) => matches!(attrs.rest, Rest::Closed) && !attrs.fields.contains_key(name),
      Self::Union(members) => members.iter().all(|member| member.lacks(name)),
      Self::Bool
      | Self::Int
      | Self::Float
      | Self::String
      | Self::Path
      | Self::Null
      | Self::List(_)
      | Self::Function(_) => true,
    }
  }

  /// Returns whether the value is known to be a set with the attribute
  /// `name`.
  #[must_use]
  pub fn has(&self, name: &str) -> bool {
    match self {
      Self::Attrs(attrs) => attrs.fields.get(name).is_some_and(|field| !field.optional),
      Self::Union(members) => members.iter().all(|member| member.has(name)),
      _ => false,
    }
  }

  #[must_use]
  pub fn attribute(&self, db: &dyn Db, name: &str) -> Self {
    match self {
      Self::Attrs(attrs) => {
        attrs.fields.get(name).map_or_else(
          || {
            match &attrs.rest {
              Rest::Values(ty) => ty.clone(),
              Rest::Closed | Rest::Open => Self::Unknown,
            }
          },
          |field| field.ty(db),
        )
      },
      Self::Union(members) => {
        Self::union(
          members
            .iter()
            .filter(|member| !member.lacks(name))
            .map(|member| member.attribute(db, name)),
        )
      },
      Self::Never => Self::Never,
      _ => Self::Unknown,
    }
  }

  /// What is shared by every possible selection at a dynamic key.
  /// Inspect only one level of a bounded, closed set. In particular,
  /// never enumerate a whole package set for `pkgs.${name}`.
  #[must_use]
  pub fn dynamic_attribute(&self, db: &dyn Db) -> Self {
    let Some(attrs) = self.as_attrs() else {
      return Self::Unknown;
    };
    if let Rest::Values(ty) = &attrs.rest
      && attrs.fields.is_empty()
    {
      return ty.clone();
    }
    if !self.is_closed() || attrs.fields.len() > MAX_MATCH_FIELDS {
      return Self::Unknown;
    }
    let mut values = attrs.fields.values().map(|field| field.ty(db));
    let Some(first) = values.next() else {
      return Self::Unknown;
    };
    let Some(set) = first.as_attrs() else {
      return Self::Unknown;
    };
    if set.fields.len() > MAX_MATCH_FIELDS {
      return Self::Unknown;
    }
    let mut shared = set.fields.clone();
    for value in values {
      let Some(other) = value.as_attrs() else {
        return Self::Unknown;
      };
      shared.retain(|name, field| {
        let Some(next) = other.fields.get(name) else {
          return false;
        };
        if next.value != field.value {
          field.value = Lazy::UNKNOWN;
        }
        if next.sites != field.sites {
          field.sites.clear();
        }
        field.optional |= next.optional;
        true
      });
      if shared.is_empty() {
        return Self::Unknown;
      }
    }
    Self::attrs(shared, true)
  }

  /// Returns the first field named `name` across the set or union.
  #[must_use]
  pub fn field(&self, name: &str) -> Option<&Field> {
    self
      .members()
      .iter()
      .filter_map(Self::as_attrs)
      .find_map(|attrs| attrs.fields.get(name))
  }

  /// Collects known fields. In a union, the first definition of each name wins.
  #[must_use]
  pub fn fields(&self) -> BTreeMap<&str, &Field> {
    let mut fields = BTreeMap::new();
    for attrs in self.members().iter().filter_map(Self::as_attrs) {
      for (name, field) in &attrs.fields {
        fields.entry(name.as_str()).or_insert(field);
      }
    }
    fields
  }

  /// Returns whether the set, or every set of a union, has no attributes
  /// beyond its known fields.
  #[must_use]
  pub fn is_closed(&self) -> bool {
    self.members().iter().all(|member| {
      member
        .as_attrs()
        .is_some_and(|attrs| matches!(attrs.rest, Rest::Closed))
    })
  }
}
