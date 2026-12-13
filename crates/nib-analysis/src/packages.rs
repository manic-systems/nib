//! Static registrations in a Nixpkgs checkout, without evaluating `pkgs`.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nixon::{
  TextRange,
  ast::{Apply, AstNode as _, AttributeSet, BinaryOperator, Binding, Expression, With},
};

use crate::{
  Db,
  Parsed,
  SourceFile,
  arguments::nixpkgs,
  callee::{self, Derivation},
  parse,
  resolve::{resolve_literal, unparenthesise},
  scope::{self, Resolution},
  syntax,
};

/// Locally realised pieces of a single saved package's build environment.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Environment {
  /// [`fingerprint`] of the source when the inputs were inspected.
  pub fingerprint: u64,
  /// Selected attribute path.
  pub package:     String,
  /// Output names from the evaluated derivation.
  pub outputs:     Vec<String>,
  /// Environment variable names. Values are omitted to keep them out of
  /// scripts.
  pub variables:   Vec<String>,
  /// Executable names and possible locations on the build PATH.
  pub tools:       std::collections::BTreeMap<String, Vec<PathBuf>>,
  /// Setup hook scripts, for static analysis only.
  pub hooks:       Vec<PathBuf>,
  /// At least one input was unavailable or a traversal bound was reached.
  pub partial:     bool,
}

/// Hashes the source outside literal phase scripts so edits to those
/// scripts preserve inspected inputs.
///
/// # Panics
///
/// Panics if a script range falls outside `text` or splits a UTF-8 character.
#[must_use]
pub fn fingerprint(text: &str, drv: Derivation<'_>) -> u64 {
  use std::hash::{DefaultHasher, Hash as _, Hasher as _};
  let mut hash = DefaultHasher::new();
  let mut start = 0;
  for script in crate::phase::scripts(drv) {
    if let Some(Expression::String(s)) = script.binding.value() {
      let range = syntax::trimmed_range(s.syntax());
      text[start..range.start().as_usize()].hash(&mut hash);
      start = range.end().as_usize();
    }
  }
  text[start..].hash(&mut hash);
  hash.finish()
}

/// One public attribute and its declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Registration {
  /// Components below pkgs.
  pub path:  Vec<String>,
  /// Registration or implicit overlay.
  pub file:  SourceFile,
  /// Name in that file.
  pub range: TextRange,
}

/// One or more ways a package is instantiated.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Identity {
  /// Direct call sites, including automatic registrations.
  pub registrations: Vec<Registration>,
  /// Direct aliases or overrides.
  pub related:       Vec<Registration>,
}

/// Only the returned derivation represents the package. Nested tests,
/// tools and passthru values must never inherit its source or environment.
#[must_use]
pub fn returned<'a>(db: &dyn Db, file: SourceFile, parsed: &'a Parsed) -> Option<Derivation<'a>> {
  Derivation::resolve(db, file, callee::returned_call(parsed)?, parsed)
}

/// Identity is attached to the name key in the returned derivation.
#[must_use]
pub fn at(
  db: &dyn Db,
  file: SourceFile,
  parsed: &Parsed,
  range: TextRange,
) -> Option<Arc<Identity>> {
  let drv = returned(db, file, parsed)?;
  let key = callee::binding(drv.attrs, "pname").or_else(|| callee::binding(drv.attrs, "name"))?;
  (syntax::component_range(callee::single_name(key)?.1) == range).then(|| identity(db, file))
}

#[derive(Default, Debug, Eq, PartialEq)]
struct Registry {
  calls:   HashMap<PathBuf, Vec<(String, TextRange)>>,
  related: HashMap<String, Vec<(String, TextRange)>>,
}

/// Reads direct redirects from `pkgs/top-level/aliases.nix`.
#[must_use]
pub fn aliases(path: &Path) -> HashMap<String, String> {
  let parsed = Parsed::new(crate::db::read(path).0, true);
  redirects(&parsed)
    .map(|(name, target, _)| (name, target))
    .collect()
}

fn redirects(parsed: &Parsed) -> impl Iterator<Item = (String, String, TextRange)> + '_ {
  let set = alias_set(parsed);
  let scopes = scope::build(parsed, &|name| nixon::BASE_GLOBALS.contains(&name));
  set
    .into_iter()
    .flat_map(|set| set.syntax().child_nodes())
    .filter_map(Binding::cast)
    .filter_map(move |binding| {
      let (name, key) = callee::single_name(binding)?;
      let mut value = unparenthesise(binding.value()?.syntax());
      // warnAlias "message" package
      if let Some(call) = Apply::cast(value) {
        let inner = Apply::cast(call.function()?.syntax())?;
        if syntax::identifier_reference(inner.function()?.syntax())?.text() != "warnAlias"
          || !matches!(inner.argument()?, Expression::String(_))
        {
          return None;
        }
        value = unparenthesise(call.argument()?.syntax());
      }
      let target = match Expression::cast(value)? {
        Expression::Select(select)
          if select.or_token().is_none()
            && syntax::identifier_reference(select.value()?.syntax())?.text() == "self" =>
        {
          syntax::single_name(select.path()?)?.0.into_owned()
        },
        Expression::Literal(_) => {
          let Resolution::With(ids) = &scopes.reference_by_element(value.id())?.resolution else {
            return None;
          };
          let [id] = ids.as_ref() else { return None };
          let node = parsed
            .document()
            .element(scopes.with_scope(*id).node)?
            .as_node()?;
          let namespace = With::cast(node)?.scope()?;
          if syntax::identifier_reference(namespace.syntax())?.text() != "self" {
            return None;
          }
          syntax::identifier_reference(value)?.text().to_owned()
        },
        _ => return None,
      };
      Some((name.into_owned(), target, syntax::component_range(key)))
    })
}

fn alias_set(parsed: &Parsed) -> Option<AttributeSet<'_, '_>> {
  if !parsed.document().is_valid() {
    return None;
  }
  let mut body = syntax::body_chain(parsed.root().child_nodes().next()?).last()?;
  // Nixpkgs appends a separate set of removed names.
  if let Expression::Binary(update) = Expression::cast(body)? {
    if update.operator()? != BinaryOperator::Update
      || syntax::identifier_reference(update.right()?.syntax())?.text() != "plasma5Throws"
    {
      return None;
    }
    body = update.left()?.syntax();
  }
  let call = Apply::cast(body)?;
  if syntax::identifier_reference(call.function()?.syntax())?.text() != "mapAliases" {
    return None;
  }
  AttributeSet::cast(call.argument()?.syntax())
}

#[salsa::tracked(returns(clone))]
fn registry(db: &dyn Db, file: SourceFile) -> Arc<Registry> {
  let parsed = parse(db, file);
  let mut index = Registry::default();
  if file.path(db).ends_with("aliases.nix") {
    for (name, target, range) in redirects(&parsed) {
      index.related.entry(target).or_default().push((name, range));
    }
    return Arc::new(index);
  }
  let Some(body) = parsed
    .root()
    .child_nodes()
    .next()
    .and_then(|n| syntax::body_chain(n).last())
  else {
    return Arc::default();
  };
  let Some(set) = AttributeSet::cast(body)
    .or_else(|| AttributeSet::cast(Apply::cast(body)?.argument()?.syntax()))
  else {
    return Arc::default();
  };
  for binding in set.syntax().child_nodes().filter_map(Binding::cast) {
    let (Some((name, key)), Some(value)) = (callee::single_name(binding), binding.value()) else {
      continue;
    };
    let site = (name.into_owned(), syntax::component_range(key));
    if let Expression::Apply(outer) = value
      && let Some(Expression::Apply(inner)) = outer.function()
      && inner
        .function()
        .and_then(|f| syntax::last_name(f.syntax()))
        .as_deref()
        == Some("callPackage")
      && let Some(Expression::Literal(path)) = inner.argument()
      && let Some(token) = syntax::first_significant_token(path.syntax())
        .filter(|t| t.kind() == nixon::SyntaxKind::Path)
      && let Some(dir) = file.path(db).parent()
      && let Some(path) = resolve_literal(token.text(), dir)
    {
      index.calls.entry(path).or_default().push(site);
      continue;
    }
    let target = match value {
      Expression::Apply(call) => {
        match call.function() {
          Some(Expression::Select(s))
            if matches!(
              syntax::last_name(s.syntax()).as_deref(),
              Some("override" | "overrideAttrs" | "overridePythonAttrs")
            ) =>
          {
            s.value()
          },
          _ => None,
        }
      },
      _ => Some(value),
    };
    if let Some(target) = target.and_then(|v| syntax::identifier_reference(v.syntax())) {
      index
        .related
        .entry(target.text().to_owned())
        .or_default()
        .push(site);
    }
  }
  Arc::new(index)
}

/// Resolve a direct package alias or override from the checkout's registry.
#[must_use]
pub fn variant_of(db: &dyn Db, root: &Path, name: &str) -> Option<String> {
  let index = registry(db, db.load(&root.join("pkgs/top-level/all-packages.nix")));
  index.related.iter().find_map(|(base, variants)| {
    variants
      .iter()
      .any(|(variant, _)| variant == name)
      .then(|| base.clone())
  })
}

/// Read a literal main program from a package without evaluating its metadata.
#[must_use]
pub fn main_program(db: &dyn Db, file: SourceFile) -> Option<String> {
  let parsed = parse(db, file);
  let drv = returned(db, file, &parsed)?;
  if let Some(Expression::AttributeSet(meta)) =
    callee::binding(drv.attrs, "meta").and_then(Binding::value)
  {
    return callee::sibling_string(meta, "mainProgram");
  }
  drv
    .attrs
    .syntax()
    .child_nodes()
    .filter_map(Binding::cast)
    .find_map(|b| {
      let mut path = b.path()?.components();
      if path.next()?.static_name()? != "meta"
        || path.next()?.static_name()? != "mainProgram"
        || path.next().is_some()
      {
        return None;
      }
      let Expression::String(s) = b.value()? else {
        return None;
      };
      syntax::plain_string(s)
    })
}

/// Finds a package source by name, preferring the by-name path.
/// Falls back to a unique registration for the package or its direct
/// base. Ambiguous registrations yield `None`.
#[must_use]
pub fn source(db: &dyn Db, root: &Path, name: &str) -> Option<SourceFile> {
  let path = by_name(root, name);
  if db.stat(&path).status(db) == crate::FileStatus::Text {
    return Some(db.load(&path));
  }
  let index = registry(db, db.load(&root.join("pkgs/top-level/all-packages.nix")));
  let base = variant_of(db, root, name);
  let mut paths = index.calls.iter().filter_map(|(path, sites)| {
    sites
      .iter()
      .any(|(key, _)| key == name || Some(key) == base.as_ref())
      .then_some(path)
  });
  let path = paths.next()?;
  if paths.next().is_some() {
    return None;
  }
  match db.stat(path).status(db) {
    crate::FileStatus::Directory => Some(db.load(&path.join("default.nix"))),
    crate::FileStatus::Text => Some(db.load(path)),
    _ => None,
  }
}

/// Conventional shard path for a top-level attribute.
#[must_use]
pub fn by_name(root: &Path, name: &str) -> PathBuf {
  let shard = name
    .chars()
    .take(2)
    .collect::<String>()
    .to_ascii_lowercase();
  root
    .join("pkgs/by-name")
    .join(shard)
    .join(name)
    .join("package.nix")
}

/// Find direct registrations, including multiple variants of the same file.
#[salsa::tracked(returns(clone))]
pub fn identity(db: &dyn Db, file: SourceFile) -> Arc<Identity> {
  let mut result = Identity::default();
  let path = file.path(db);
  let Some(root) = nixpkgs(db, file).filter(|p| path.starts_with(p.join("pkgs"))) else {
    return Arc::default();
  };
  let top = root.join("pkgs/top-level");
  let python = path.starts_with(root.join("pkgs/development/python-modules"));
  let registry_file = db.load(&top.join(if python {
    "python-packages.nix"
  } else {
    "all-packages.nix"
  }));
  let index = registry(db, registry_file);
  let make = |name: &str, file, range| {
    Registration {
      path: python
        .then(|| "python3Packages".to_owned())
        .into_iter()
        .chain([name.to_owned()])
        .collect(),
      file,
      range,
    }
  };
  if let Some(dir) = path.parent()
    && let Some(name) = dir.file_name().and_then(|s| s.to_str())
    && by_name(&root, name) == *path
  {
    let overlay = db.load(&top.join("by-name-overlay.nix"));
    if let Some(start) = overlay.text(db).find("/package.nix") {
      let offset = nixon::TextSize::new(u32::try_from(start).unwrap_or_default());
      result
        .registrations
        .push(make(name, overlay, TextRange::new(offset, offset)));
    }
  }
  for key in [
    Some(path.as_path()),
    path.parent().filter(|_| path.ends_with("default.nix")),
  ]
  .into_iter()
  .flatten()
  {
    for (name, range) in index.calls.get(key).into_iter().flatten() {
      result.registrations.push(make(name, registry_file, *range));
    }
  }
  for reg in &result.registrations {
    for source in
      std::iter::once(registry_file).chain((!python).then(|| db.load(&top.join("aliases.nix"))))
    {
      for (other, range) in registry(db, source)
        .related
        .get(&reg.path[reg.path.len() - 1])
        .into_iter()
        .flatten()
      {
        result.related.push(make(other, source, *range));
      }
    }
  }
  Arc::new(result)
}
