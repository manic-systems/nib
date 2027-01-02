//! Recognising function calls and derivation arguments from syntax.

use nixon::{
  Node,
  ast::{
    Apply,
    AstNode as _,
    AttributeComponent,
    AttributeEntry,
    AttributeSet,
    Binding,
    Expression,
    Select,
  },
};

use crate::{
  ScopeMap,
  arguments::Helper,
  origin::{self, Origin},
  resolve::{outermost_parentheses, unparenthesise},
  scope::Resolution,
  syntax::identifier_reference,
};

/// Returns the names of a selection of plain attribute names from a plain
/// identifier, such as `["lib", "types", "bool"]`.
#[must_use]
pub fn dotted(select: Select<'_, '_>) -> Option<Vec<String>> {
  if select.or_token().is_some() {
    return None;
  }
  let mut names = Vec::new();
  let mut current = select.value()?;
  let mut tails = vec![select];
  // Selections nest on the left: `(a.b).c`-free chains are one `Select`.
  loop {
    match current {
      Expression::Select(inner) if inner.or_token().is_none() => {
        tails.push(inner);
        current = inner.value()?;
      },
      Expression::Literal(literal) => {
        names.push(identifier_reference(literal.syntax())?.text().to_owned());
        break;
      },
      _ => return None,
    }
  }
  for tail in tails.iter().rev() {
    for component in tail.path()?.components() {
      names.push(component.static_name()?.into_owned());
    }
  }
  Some(names)
}

/// Returns the call whose argument is the attribute set `set`, directly.
#[must_use]
pub fn call_of_set<'a>(set: AttributeSet<'a, 'a>) -> Option<Apply<'a, 'a>> {
  let apply = Apply::cast(set.syntax().parent()?)?;
  (apply.argument()?.syntax() == set.syntax()).then_some(apply)
}

/// Returns the call whose argument is `node`, in parentheses or not.
#[must_use]
pub fn call_of_argument<'doc, 'src>(node: Node<'doc, 'src>) -> Option<Apply<'doc, 'src>> {
  let slot = outermost_parentheses(node);
  let call = Apply::cast(slot.parent()?)?;
  (call.argument()?.syntax() == slot).then_some(call)
}

/// Returns the set holding `binding`.
#[must_use]
pub fn set_of<'a>(binding: Binding<'a, 'a>) -> Option<AttributeSet<'a, 'a>> {
  AttributeSet::cast(binding.syntax().parent()?)
}

/// Returns the single static name a binding defines, for `name = value;`
/// without a dotted path, with the component naming it.
#[must_use]
pub fn single_name<'a>(
  binding: Binding<'a, 'a>,
) -> Option<(std::borrow::Cow<'a, str>, AttributeComponent<'a, 'a>)> {
  crate::syntax::single_name(binding.path()?)
}

/// Returns the direct binding of a static, single-component attribute.
#[must_use]
pub fn binding<'a>(set: AttributeSet<'a, 'a>, name: &str) -> Option<Binding<'a, 'a>> {
  set.entries().find_map(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return None;
    };
    (single_name(binding)?.0 == name).then_some(binding)
  })
}

/// The outer application returned by a function or file after removing
/// lexical wrappers.
#[must_use]
pub fn returned_call(parsed: &crate::Parsed) -> Option<Apply<'_, '_>> {
  let body = crate::syntax::body_chain(parsed.root().child_nodes().next()?).last()?;
  Apply::cast(body)
}

/// Returns the plain string value of a direct binding.
#[must_use]
pub fn sibling_string(set: AttributeSet<'_, '_>, name: &str) -> Option<String> {
  let Expression::String(string) = binding(set, name)?.value()? else {
    return None;
  };
  crate::syntax::plain_string(string)
}

/// Returns whether `set` has an entry binding `name`, as `name = ...;`,
/// `name.x = ...;` or `inherit name;`.
#[must_use]
pub fn has_entry(set: AttributeSet<'_, '_>, name: &str) -> bool {
  set
    .entries()
    .any(|entry| binds(entry, |found| found == name))
}

/// Whether any static top-level name defined by this entry matches.
pub fn binds(entry: AttributeEntry<'_, '_>, matches: impl Fn(&str) -> bool) -> bool {
  match entry {
    AttributeEntry::Binding(binding) => {
      binding
        .path()
        .and_then(|path| path.components().next())
        .and_then(AttributeComponent::static_name)
        .is_some_and(|name| matches(&name))
    },
    AttributeEntry::Inherit(inherit) => {
      inherit
        .attributes()
        .filter_map(AttributeComponent::static_name)
        .any(|name| matches(&name))
    },
  }
}

/// Returns the identifier's global name, excluding shadowed globals.
#[must_use]
pub fn global_name<'a>(scopes: &ScopeMap, node: Node<'a, 'a>) -> Option<&'a str> {
  let token = identifier_reference(node)?;
  let reference = scopes.reference_by_element(node.id())?;
  (reference.resolution == Resolution::Global).then(|| token.text())
}

/// Returns known derivation settings sorted by name. Only core names
/// make reliable typo suggestions because setup hooks vary by ecosystem.
/// `cargo xtask generate --only metadata` generates this table from Nix and
/// Nixpkgs.
#[must_use]
pub fn derivation_arguments() -> &'static [(&'static str, ArgumentKind)] {
  static TABLE: std::sync::OnceLock<Vec<(&str, ArgumentKind)>> = std::sync::OnceLock::new();
  TABLE.get_or_init(|| {
    include_str!("data/derivation_arguments.txt")
      .lines()
      .filter(|line| !line.is_empty() && !line.starts_with('#'))
      .filter_map(|line| {
        let (name, kind) = line.split_once(' ')?;
        Some((
          name,
          if kind == "core" {
            ArgumentKind::Core
          } else {
            ArgumentKind::Hook
          },
        ))
      })
      .collect()
  })
}

/// Which set of argument names supplies a derivation setting.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum ArgumentKind {
  /// A primitive or stdenv argument.
  Core,
  /// A setting consumed by a setup hook.
  Hook,
}

/// Returns the source of a known derivation setting, or `None` if unknown.
#[must_use]
pub fn argument_kind(name: &str) -> Option<ArgumentKind> {
  let table = derivation_arguments();
  let i = table.binary_search_by_key(&name, |(key, _)| key).ok()?;
  Some(table[i].1)
}

fn stdenv(path: &[String]) -> bool {
  matches!(path, [name] if name == "stdenv" || name == "stdenvNoCC")
}

pub(crate) fn builder(path: &[String]) -> Option<(&'static str, Option<&'static Helper>)> {
  if let [env @ .., key] = path
    && key == "mkDerivation"
    && (env.is_empty() || stdenv(env))
  {
    return Some(("mkDerivation", None));
  }
  let helper = Helper::resolve(path)?;
  helper.builder().then_some((helper.name, Some(helper)))
}

/// Returns whether `call` applies an uncustomised builder that takes both
/// `attrs` and `finalAttrs: attrs`, whatever its argument looks like.
#[must_use]
pub fn calls_final_attrs_builder(
  db: &dyn crate::Db,
  file: crate::SourceFile,
  call: Apply<'_, '_>,
) -> bool {
  call
    .function()
    .and_then(|function| origin::target(db, file, unparenthesise(function.syntax()).id()))
    .filter(|target| !target.customised)
    .and_then(|target| builder(&target.path))
    .is_some_and(|(name, helper)| takes_final_attrs(name, helper))
}

fn takes_final_attrs(name: &str, helper: Option<&Helper>) -> bool {
  name == "mkDerivation" || helper.is_some_and(|helper| helper.forwards)
}

/// A builder call whose argument set is available for analysis.
#[derive(Clone, Copy)]
pub struct Derivation<'a> {
  /// The application, including any wrappers around the argument set.
  pub call:       Apply<'a, 'a>,
  /// Last component of the builder name.
  pub name:       &'a str,
  /// An override may change defaults and dispatch even with the same argument
  /// names.
  pub customised: bool,
  helper:         Option<&'static Helper>,
  /// Locally defined extension, when the wrapper is visible in this file.
  pub extension:  Option<AttributeSet<'a, 'a>>,
  /// The set after unwrapping a final-attributes function.
  pub attrs:      AttributeSet<'a, 'a>,
}

impl<'a> Derivation<'a> {
  /// Resolve package builders and local extendMkDerivation wrappers.
  #[must_use]
  pub fn resolve(
    db: &dyn crate::Db,
    file: crate::SourceFile,
    call: Apply<'a, 'a>,
    parsed: &'a crate::Parsed,
  ) -> Option<Self> {
    let attrs = arguments(call.argument()?)?;
    let head = unparenthesise(call.function()?.syntax());
    let (name, helper, customised, extension) =
      if let Some(target) = origin::target(db, file, head.id()) {
        let (name, helper) = builder(&target.path)?;
        (name, helper, target.customised, None)
      } else {
        let Origin::Local(id) = origin::of(db, file, head.id()) else {
          return None;
        };
        let local = parsed.document().element(id)?.as_node()?;
        let extension = extension_args(local, db, file)?;
        (
          identifier_reference(head)?.text(),
          None,
          false,
          Some(extension),
        )
      };
    Some(Self {
      call,
      name,
      customised,
      helper,
      extension,
      attrs,
    })
  }

  /// Recognises phase contexts even when only one conditional branch
  /// selects stdenv. Use [`Self::resolve`] for lint decisions.
  #[must_use]
  pub fn for_phase(
    db: &dyn crate::Db,
    file: crate::SourceFile,
    call: Apply<'a, 'a>,
    scopes: &ScopeMap,
    parsed: &'a crate::Parsed,
  ) -> Option<Self> {
    let document = parsed.document();
    if let Some(drv) = Self::resolve(db, file, call, parsed) {
      return Some(drv);
    }
    let select = Select::cast(unparenthesise(call.function()?.syntax()))?;
    if select.or_token().is_some()
      || crate::syntax::single_name(select.path()?)?.0 != "mkDerivation"
    {
      return None;
    }
    let resolve = |expr: Expression<'a, 'a>| origin::resolve(scopes, document, expr.syntax());
    let Origin::Local(id) = resolve(select.value()?) else {
      return None;
    };
    let branch = nixon::ast::IfThenElse::cast(document.element(id)?.as_node()?)?;
    let a = resolve(branch.then_branch()?);
    let b = resolve(branch.else_branch()?);
    if ![a.package()?, b.package()?].into_iter().any(stdenv) {
      return None;
    }
    Some(Self {
      call,
      name: "mkDerivation",
      customised: true,
      helper: None,
      extension: None,
      attrs: arguments(call.argument()?)?,
    })
  }

  /// Whether the upstream builder declares this parameter.
  #[must_use]
  pub fn declares(&self, key: &str) -> bool {
    self.parameters().any(|name| name == key)
  }

  /// Public arguments of this particular Nixpkgs wrapper.
  pub fn parameters(&self) -> impl Iterator<Item = &'static str> {
    self.helper.into_iter().flat_map(Helper::parameters)
  }

  /// Checks whether rewriting `rec` to `finalAttrs` preserves this field.
  /// Wrappers may consume or rewrite arguments before forwarding them.
  #[must_use]
  pub fn forwards(&self, attribute: &str) -> bool {
    (!self.customised && self.extension.is_none() && self.name == "mkDerivation")
      || (self.accepts_final_attrs() && matches!(attribute, "pname" | "version" | "src"))
  }

  /// Builders whose final-attributes calling convention nib understands.
  #[must_use]
  pub fn accepts_final_attrs(&self) -> bool {
    !self.customised && self.extension.is_none() && takes_final_attrs(self.name, self.helper)
  }
}

// Only treat a local wrapper as a builder if its base is one too.
fn extension_args<'a>(
  value: Node<'a, 'a>,
  db: &dyn crate::Db,
  file: crate::SourceFile,
) -> Option<AttributeSet<'a, 'a>> {
  let call = Apply::cast(value)?;
  let head = unparenthesise(call.function()?.syntax());
  if !origin::of(db, file, head.id()).library("customisation", "extendMkDerivation") {
    return None;
  }
  let set = AttributeSet::cast(unparenthesise(call.argument()?.syntax()))?;
  binding(set, "extendDrvArgs")?;
  let base = binding(set, "constructDrv")?.value()?.syntax();
  let target = origin::target(db, file, base.id())?;
  if target.customised {
    return None;
  }
  builder(&target.path)?;
  Some(set)
}

/// Returns the attribute set of an argument: a literal set, or a function
/// returning one (the `finalAttrs:` form), in parentheses or not.
#[must_use]
pub fn arguments<'a>(mut argument: Expression<'a, 'a>) -> Option<AttributeSet<'a, 'a>> {
  loop {
    argument = match argument {
      Expression::AttributeSet(set) => return Some(set),
      Expression::Parenthesized(inner) => inner.expression()?,
      Expression::Lambda(lambda) => lambda.body()?,
      Expression::LetIn(let_in) => let_in.body()?,
      Expression::With(with) => with.body()?,
      _ => return None,
    };
  }
}
