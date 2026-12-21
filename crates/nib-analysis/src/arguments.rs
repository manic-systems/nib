//! Nixpkgs function parameters from source and evaluation.
//!
//! Evaluation supplies public names and optionality. Source adds binding
//! sites and defaults. `functionArgs` loses the ellipsis, so only explicit
//! contracts can rule out extra arguments.

use std::{
  collections::BTreeMap,
  path::PathBuf,
  sync::{Arc, OnceLock},
};

use nixon::{
  Element,
  Node,
  SyntaxKind,
  ast::{Apply, AstNode as _, AttributeSet, Binding, Expression, Lambda, ParameterPattern},
};
use serde::{Deserialize, Serialize};

use crate::{
  Db,
  FileStatus,
  SourceFile,
  callee,
  parse,
  resolve::unparenthesise,
  syntax,
  types::{Doc, Field, Lazy, Site, Type},
};

/// Public parameters reported by `lib.functionArgs` after wrapper exclusions.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Parameters {
  /// Exposes the extendMkDerivation interface.
  pub extension: bool,
  /// Public parameter names.
  pub fields:    BTreeMap<String, Parameter>,
}

/// A public parameter can be inherited from a different file than its siblings.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Parameter {
  /// Whether this parameter may be omitted.
  pub optional: bool,
  /// Missing for computed names and some evaluators.
  pub position: Option<Location>,
}

/// One-based source position from unsafeGetAttrPos.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Location {
  /// The file containing the parameter.
  pub file:   PathBuf,
  pub line:   u32,
  /// Its byte column.
  pub column: u32,
}

#[derive(Default)]
pub(crate) struct Helper {
  path:         &'static str,
  pub name:     &'static str,
  pub hash:     bool,
  pub contract: Contract,
  extension:    bool,
  pub forwards: bool,
  sources:      Vec<(&'static str, &'static str)>,
}

pub(crate) fn python(name: &str) -> bool {
  name
    .strip_prefix("python")
    .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn python_packages(name: &str) -> bool {
  name.strip_suffix("Packages").is_some_and(python)
}

/// A versioned Python package set, selected directly or through its
/// interpreter.
#[must_use]
pub fn python_scope(path: &[String]) -> bool {
  match path {
    [scope] => python_packages(scope),
    [scope, pkgs] => python(scope) && pkgs == "pkgs",
    _ => false,
  }
}

impl Helper {
  pub(crate) fn parameters(&self) -> impl Iterator<Item = &'static str> + '_ {
    self
      .sources
      .iter()
      .flat_map(|(_, keys)| keys.split_whitespace().map(|k| k.trim_start_matches('?')))
  }

  pub(crate) fn builder(&self) -> bool {
    self.extension && !self.name.starts_with("fetch")
  }

  pub(crate) fn resolve(path: &[String]) -> Option<&'static Self> {
    // Prefer a top-level export. Only use a scoped shorthand if unique.
    static INDEX: OnceLock<BTreeMap<&str, Arc<Helper>>> = OnceLock::new();
    let index = INDEX.get_or_init(|| {
      let mut rows = BTreeMap::<_, Self>::new();
      for line in include_str!("data/package-functions.tsv").lines() {
        let mut parts = line.split('\t');
        if let (Some(path), Some(kind), Some(file), Some(keys)) =
          (parts.next(), parts.next(), parts.next(), parts.next())
        {
          let helper = rows.entry(path).or_insert_with(|| {
            Self {
              path,
              name: path.rsplit('.').next().unwrap_or(path),
              hash: kind.starts_with("fetch"),
              extension: matches!(kind, "extend" | "forward"),
              forwards: kind == "forward",
              contract: match (path, kind) {
                (_, "fetch-ref") => Contract::ExactlyOneRevision,
                ("fetchgit", _) | (_, "fetch-optional") => Contract::AtMostOneRevision,
                ("writeShellApplication", _) => Contract::Closed,
                _ => Contract::Open,
              },
              ..Self::default()
            }
          });
          if file != "-" {
            helper.sources.push((file, keys));
          }
        }
      }
      let mut scoped = BTreeMap::new();
      let mut index = BTreeMap::new();
      for (path, row) in rows {
        let helper = Arc::new(row);
        if path != helper.name {
          scoped
            .entry(helper.name)
            .and_modify(|h| *h = None)
            .or_insert_with(|| Some(Arc::clone(&helper)));
        }
        index.insert(path, helper);
      }
      for (name, helper) in scoped {
        if let Some(helper) = helper {
          index.entry(name).or_insert(helper);
        }
      }
      index
    });
    let row = match path {
      [name] => index.get(name.as_str()),
      [scope @ .., name] if python_scope(scope) => {
        index.get(format!("python3Packages.{name}").as_str())
      },
      _ => index.get(path.join(".").as_str()),
    };
    row.map(AsRef::as_ref)
  }
}

/// A function obtained from the package set, before applying any arguments.
pub struct PackageFunction {
  /// Nixpkgs supplying this call.
  pub root: PathBuf,
  /// Selection under pkgs, with no leading "pkgs".
  pub path: Vec<String>,
  helper:   Option<&'static Helper>,
}

/// The enclosing checkout or the pinned Nixpkgs input of this file.
#[salsa::tracked(returns(clone))]
pub fn nixpkgs(db: &dyn Db, file: SourceFile) -> Option<PathBuf> {
  let path = file.path(db);
  let inputs = db.settings().inputs(db);
  for dir in path.ancestors().skip(1) {
    if db
      .stat(&dir.join("pkgs/top-level/all-packages.nix"))
      .status(db)
      == FileStatus::Text
    {
      return Some(dir.to_owned());
    }
    if let Some(input) = inputs.flake_input(dir, "nixpkgs") {
      return Some(input.to_owned());
    }
  }
  inputs
    .tack_project(path)
    .and_then(|project| project.pins.get("nixpkgs"))
    .cloned()
    .or_else(|| {
      inputs.find_file("nixpkgs", |dir| {
        db.stat(dir).status(db) == FileStatus::Directory
      })
    })
}

impl PackageFunction {
  /// Resolve an injected parameter or a selection through a package namespace.
  #[must_use]
  pub fn resolve(db: &dyn Db, file: SourceFile, call: Apply<'_, '_>) -> Option<Self> {
    let head = unparenthesise(call.function()?.syntax());
    let mut path = crate::origin::target(db, file, head.id())?.path;
    let helper = Helper::resolve(&path);
    if path.len() == 1
      && let Some(helper) = helper
      && helper.path != helper.name
    {
      path = helper.path.split('.').map(str::to_owned).collect();
    }
    if path.is_empty() || path.len() > 5 || !path.iter().all(|name| syntax::is_identifier(name)) {
      return None;
    }
    Some(Self {
      root: nixpkgs(db, file)?,
      helper,
      path,
    })
  }

  /// Returns stdenv check switches for `mkDerivation` or the wrapper's
  /// parameters. Source sites require a unique matching pattern.
  #[must_use]
  pub fn builder_parameters(&self, db: &dyn Db) -> Type {
    if self.helper.is_none() && self.path.last().is_some_and(|s| s == "mkDerivation") {
      return self.stdenv_switches(db);
    }
    self.parameter(db, None)
  }

  /// Test switches inherited from the checkout's unwrapped mkDerivation.
  #[must_use]
  pub fn stdenv_switches(&self, db: &dyn Db) -> Type {
    let file = db.load(&self.root.join("pkgs/stdenv/generic/make-derivation.nix"));
    source_row(db, file, "doCheck doInstallCheck")
  }

  /// Name of an evaluated derivation wrapper, excluding fetchers.
  #[must_use]
  pub fn builder_name(&self, evaluated: &Parameters) -> Option<&str> {
    let name = self.path.last()?;
    (evaluated.extension && !name.starts_with("fetch")).then_some(name)
  }

  /// Returns additional argument constraints, defaulting to [`Contract::Open`].
  #[must_use]
  pub fn contract(&self) -> Contract {
    self.helper.map_or(Contract::Open, |h| h.contract)
  }

  /// Source files providing this builder's declared arguments.
  pub fn sources(&self) -> impl Iterator<Item = PathBuf> + '_ {
    self
      .helper
      .into_iter()
      .flat_map(|h| &h.sources)
      .map(|(path, _)| self.root.join(path))
  }

  /// Builds the argument set from source and known helper contracts.
  /// Evaluated names and optionality override the source pattern.
  #[must_use]
  pub fn parameter(&self, db: &dyn Db, evaluated: Option<&Parameters>) -> Type {
    let mut fields = BTreeMap::new();
    let mut closed = false;
    let hash = self.helper.is_some_and(|h| h.hash);
    if let Some(hint) = self.helper {
      for &(path, names) in &hint.sources {
        let row = source_row(db, db.load(&self.root.join(path)), names);
        if let Type::Attrs(attrs) = row {
          fields.extend(attrs.fields.clone());
          closed = (self.contract() == Contract::Closed
            || (hint.extension && hint.sources.len() == 1))
            && attrs.rest == crate::types::Rest::Closed;
        }
      }
    }
    if let Some(answer) = evaluated {
      // Wrappers can also remove arguments. Never resurrect them from an
      // older checkout or the parent builder's parameter pattern.
      fields.retain(|key, _| answer.fields.contains_key(key));
      for (name, parameter) in &answer.fields {
        let field = fields
          .entry(name.clone())
          .or_insert_with(|| Field::of(Lazy::Type(Type::Unknown)));
        if let Some(position) = &parameter.position
          && let Some(found) = at_position(db, position, name)
        {
          *field = found;
        }
        field.optional = parameter.optional;
      }
    }
    if hash {
      fields.entry("hash".into()).or_insert_with(|| {
        Field {
          optional: true,
          doc: Some(Doc::Text("SRI hash of the fetched source.".into())),
          ..Field::of(Lazy::Type(Type::String))
        }
      });
    }
    // Prefer an observed literal. These contracts cover strings without
    // a usable literal default, e.g. nullable refs and required names.
    for (name, field) in &mut fields {
      if field.value == Lazy::Type(Type::Unknown)
        && (matches!(
          name.as_str(),
          "hash" | "url" | "owner" | "repo" | "rev" | "tag" | "varPrefix"
        ) && hash
          || self.contract() == Contract::Closed && matches!(name.as_str(), "name" | "text")
          || name.ends_with("Hash") && self.helper.is_some_and(Helper::builder))
      {
        field.value = Lazy::Type(Type::String);
      }
    }
    Type::attrs(fields, !closed)
  }
}

/// Constraints that cannot be derived from optionality alone.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Contract {
  /// No additional constraints.
  #[default]
  Open,
  /// The literal pattern is the entire accepted set.
  Closed,
  /// A tag or a revision is required, never both.
  ExactlyOneRevision,
  /// Accepts a tag, a revision or neither.
  AtMostOneRevision,
}

impl Contract {
  /// Whether supplying one revision excludes the other.
  #[must_use]
  pub const fn revision_choice(self) -> bool {
    matches!(self, Self::ExactlyOneRevision | Self::AtMostOneRevision)
  }
}

/// Returns `Some(true)` for a string expression and `Some(false)` for
/// an absent key or global `null`. Other values yield `None`.
#[must_use]
pub fn revision_value(map: &crate::ScopeMap, set: AttributeSet<'_, '_>, key: &str) -> Option<bool> {
  if !callee::has_entry(set, key) {
    return Some(false);
  }
  let expr = callee::binding(set, key)?.value()?;
  let node = unparenthesise(expr.syntax());
  if callee::global_name(map, node) == Some("null") {
    return Some(false);
  }
  matches!(Expression::cast(node), Some(Expression::String(_))).then_some(true)
}

// The first parameter receives final attributes, the second the caller's.
fn extension_pattern<'a>(set: AttributeSet<'a, 'a>) -> Option<ParameterPattern<'a, 'a>> {
  let extend = callee::binding(set, "extendDrvArgs")?.value()?;
  let outer = Lambda::cast(unparenthesise(extend.syntax()))?;
  Lambda::cast(unparenthesise(outer.body()?.syntax()))?.parameter_pattern()
}

/// Literal names excluded from a builder extension. An absent list excludes
/// nothing, while an inherited or computed list is unknown.
#[must_use]
pub fn exclusions(set: AttributeSet<'_, '_>, name: &str) -> Option<Vec<String>> {
  if !callee::has_entry(set, name) {
    return Some(Vec::new());
  }
  let Expression::List(list) = callee::binding(set, name)?.value()? else {
    return None;
  };
  list
    .items()
    .map(|item| {
      match item {
        Expression::String(s) => syntax::plain_string(s),
        _ => None,
      }
    })
    .collect()
}

/// A wrapper can deliberately consume a name similar to a stdenv argument.
#[must_use]
pub fn wrapper_argument(drv: callee::Derivation<'_>, name: &str) -> bool {
  if let Some(set) = drv.extension {
    return extension_pattern(set).is_none_or(|pattern| {
      !pattern.has_ellipsis()
        || pattern
          .parameters()
          .any(|f| f.name().is_some_and(|n| n.text() == name))
    });
  }
  drv.declares(name)
}

/// Public fields and stdenv exclusions of a local extendMkDerivation call.
#[must_use]
pub fn extension_parameter(
  file: SourceFile,
  set: AttributeSet<'_, '_>,
) -> Option<(Type, Vec<String>)> {
  let pattern = extension_pattern(set)?;
  let mut hidden = exclusions(set, "excludeFunctionArgNames")?;
  let fields = pattern
    .parameters()
    .filter_map(|f| parameter_field(file, f))
    .filter(|(name, _)| !hidden.contains(name))
    .collect::<Vec<_>>();
  // excludeDrvArgNames only affects the base. The wrapper can still
  // explicitly accept those arguments itself.
  let base = exclusions(set, "excludeDrvArgNames");
  let open = pattern.has_ellipsis()
    && base.is_some()
    && (!callee::has_entry(set, "inheritFunctionArgs")
      || callee::binding(set, "inheritFunctionArgs")
        .and_then(Binding::value)
        .is_some_and(|v| v.syntax().text().trim() == "true"));
  hidden.extend(base.unwrap_or_default());
  Some((Type::attrs(fields, open), hidden))
}

// Verify the exact token against the current editor overlay. A stale
// position must never attach a neighbouring argument's documentation.
fn at_position(db: &dyn Db, pos: &Location, key: &str) -> Option<Field> {
  let file = db.load(&pos.file);
  let parsed = parse(db, file);
  let line = crate::line_index(db, file).line_range(pos.line.checked_sub(1)?)?;
  let column = nixon::TextSize::new(pos.column.checked_sub(1)?);
  if column >= line.len() {
    return None;
  }
  let token = parsed
    .token_at_offset(line.start() + column)
    .right_biased()?;
  let parameter = nixon::ast::Parameter::cast(token.parent())?;
  (parameter.name()?.text() == key).then_some(())?;
  parameter_field(file, parameter).map(|(_, field)| field)
}

fn parameter_field(
  file: SourceFile,
  parameter: nixon::ast::Parameter<'_, '_>,
) -> Option<(String, Field)> {
  let name = parameter.name()?;
  let default = parameter.default();
  let ty = default.map_or(Type::Unknown, default_type);
  Some((name.text().to_owned(), Field {
    sites: vec![Site {
      file,
      node: parameter.syntax().id(),
      name_range: name.range(),
    }],
    optional: default.is_some(),
    doc: comments(parameter.syntax()).map(|doc| Doc::Text(doc.into())),
    ..Field::of(Lazy::Type(ty))
  }))
}

fn default_type(value: Expression<'_, '_>) -> Type {
  match value {
    Expression::String(_) => Type::String,
    Expression::List(_) => Type::List(Arc::new(Type::Unknown)),
    Expression::Literal(literal) if matches!(literal.syntax().text().trim(), "true" | "false") => {
      Type::Bool
    },
    _ => Type::Unknown,
  }
}

// Match a single pattern containing all names attributed to this source.
// An ambiguous or missing match means the offline snapshot cannot be used.
#[salsa::tracked(returns(clone))]
fn source_row(db: &dyn Db, file: SourceFile, names: &'static str) -> Type {
  let parsed = parse(db, file);
  let nodes = || parsed.root().descendants().filter_map(Element::as_node);
  let (extra, keys): (Vec<_>, Vec<_>) = names
    .split_whitespace()
    .partition(|key| key.starts_with('?'));
  let mut patterns = nodes().filter_map(ParameterPattern::cast).filter(|set| {
    keys.iter().all(|key| {
      set
        .parameters()
        .any(|f| f.name().is_some_and(|n| n.text() == *key))
    })
  });
  let Some(set) = patterns.next() else {
    return Type::Unknown;
  };
  if patterns.next().is_some() {
    return Type::Unknown;
  }
  let mut fields = set
    .parameters()
    .filter_map(|f| parameter_field(file, f))
    .filter(|(name, _)| keys.contains(&name.as_str()))
    .collect::<BTreeMap<_, _>>();
  // mapAttrs-generated arguments can lose positions. Recover defaults only
  // for a unique literal set with exactly those computed optional names.
  if !extra.is_empty() {
    let mut candidates = nodes().filter_map(AttributeSet::cast).filter(|set| {
      set.entries().count() == extra.len()
        && extra
          .iter()
          .all(|key| callee::binding(*set, &key[1..]).is_some())
    });
    if let Some(defaults) = candidates.next()
      && candidates.next().is_none()
    {
      for entry in defaults.syntax().child_nodes().filter_map(Binding::cast) {
        if let Some((key, component)) = callee::single_name(entry)
          && let Some(value) = entry.value()
        {
          fields.insert(key.into_owned(), Field {
            sites: vec![Site {
              file,
              node: entry.syntax().id(),
              name_range: component.range(),
            }],
            optional: true,
            ..Field::of(Lazy::Type(default_type(value)))
          });
        }
      }
    }
  }
  Type::attrs(
    fields,
    set.has_ellipsis() || set.parameters().count() != keys.len(),
  )
}

// Nixpkgs documents many builder parameters with adjacent full-line #
// comments. Keep this convention local to those parameters.
fn comments(node: Node<'_, '_>) -> Option<String> {
  if let Some(doc) = syntax::doc_comment(node) {
    return Some(doc);
  }
  let mut token = syntax::first_significant_token(node)?.prev_token();
  let mut lines = Vec::new();
  while let Some(space) = token {
    if space.kind() != SyntaxKind::Whitespace || space.text().matches('\n').count() != 1 {
      break;
    }
    let Some(comment) = space
      .prev_token()
      .filter(|t| t.kind() == SyntaxKind::LineComment)
    else {
      break;
    };
    token = comment.prev_token();
    if !token.is_some_and(|t| t.kind() == SyntaxKind::Whitespace && t.text().contains('\n')) {
      break;
    }
    lines.push(comment.text().trim_start_matches('#').trim());
  }
  lines.reverse();
  (!lines.is_empty() && !lines[0].starts_with("TODO")).then(|| lines.join("\n"))
}
