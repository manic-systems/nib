//! Static import resolution without evaluating Nix.
//!
//! [`Import::path`] records the path before checking the target.
//! [`resolve_import`] loads it and expands directories to `default.nix`.

use std::{
  path::{Component, Path, PathBuf},
  sync::Arc,
};

use nixon::{
  ElementId,
  Node,
  SyntaxKind,
  TextRange,
  ast::{Apply, AstNode as _, AttributeEntry, BinaryOperator, Binding, Expression, StringPart},
};

use crate::{
  Db,
  FileStatus,
  Parsed,
  SourceFile,
  flake::{is_flake, outputs_function},
  module::module_set,
  origin::{Origin, resolve},
  scope::{DefinitionKind, ScopeMap},
  syntax::{last_name, literal_string, single_name, trimmed_range},
  types::bounds::MAX_PATH_HOPS,
};

/// How an expression reads another file.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ImportKind {
  /// `import p` or `builtins.import p`.
  Import,
  /// `scopedImport attrs p`.
  ScopedImport,
  /// `callPackage`, `callPackages` or their `With` variants.
  CallPackage,
  /// An item of a module's `imports` list.
  Module,
}

/// One statically known import in a file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Import {
  pub kind:     ImportKind,
  /// The importing call or module list item. For `import p args`, this
  /// is the inner call `import p`.
  pub node:     ElementId,
  pub argument: ElementId,
  /// The trimmed range of the path expression.
  pub range:    TextRange,
  /// Original path before [`resolve_import`] appends `default.nix` for
  /// directories.
  pub path:     PathBuf,
}

/// Returns static imports in source order, including unresolved targets.
/// Lookup paths can require checking candidate files through [`Db::load`].
#[must_use]
pub fn imports(db: &dyn Db, file: SourceFile) -> Arc<[Import]> {
  Arc::clone(&crate::index::summary(db, file).imports)
}

#[must_use]
pub(crate) fn collect_imports(
  db: &dyn Db,
  file: SourceFile,
  parsed: &Parsed,
  map: &ScopeMap,
) -> Vec<Import> {
  let paths = Paths::new(db, file, parsed, map);
  let mut found = Vec::new();
  for node in parsed
    .root()
    .descendants()
    .filter_map(nixon::Element::as_node)
  {
    if let Some((kind, argument)) = import_call(map, parsed, node)
      && let Some(path) = paths.of(argument)
    {
      found.push(Import {
        kind,
        node: node.id(),
        argument: argument.id(),
        range: trimmed_range(argument),
        path,
      });
    }
  }
  for item in module_imports(parsed) {
    if let Some(path) = paths.of(item) {
      found.push(Import {
        kind: ImportKind::Module,
        node: item.id(),
        argument: item.id(),
        range: trimmed_range(item),
        path,
      });
    }
  }
  found.sort_by_key(|import| import.range.start());
  found
}

/// Follows a static import to a readable source file, using `default.nix`
/// for a directory. Skips files that exceed the size limit.
#[must_use]
pub fn resolve_import(db: &dyn Db, path: &Path) -> Option<SourceFile> {
  let file = db.load(path);
  match file.status(db) {
    FileStatus::Text => Some(file),
    FileStatus::Directory => {
      let default = db.load(&path.join("default.nix"));
      (default.status(db) == FileStatus::Text).then_some(default)
    },
    FileStatus::Missing | FileStatus::TooLarge | FileStatus::Unreadable => None,
  }
}

/// Returns the kind and readable target of the import at `node`.
/// For `import p args`, pass the inner call `import p`.
#[must_use]
pub fn import_target(
  db: &dyn Db,
  file: SourceFile,
  node: ElementId,
) -> Option<(ImportKind, SourceFile)> {
  let import = imports(db, file)
    .iter()
    .find(|import| import.node == node)
    .cloned()?;
  Some((import.kind, resolve_import(db, &import.path)?))
}

/// One static import of a file, seen from the importing side.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Importer {
  /// The importing file.
  pub file:   SourceFile,
  pub import: Import,
}

/// Finds workspace imports of `target`, sorted by importing path and position.
#[must_use]
pub fn importers(db: &dyn Db, target: SourceFile) -> Vec<Importer> {
  let path = target.path(db);
  let directory = (path.file_name().is_some_and(|name| name == "default.nix"))
    .then(|| path.parent())
    .flatten();
  let mut found = crate::index::importers_of(db, path);
  if let Some(directory) = directory {
    found.extend(crate::index::importers_of(db, directory));
  }
  found.sort_by(|left, right| {
    (left.file.path(db), left.import.range.start())
      .cmp(&(right.file.path(db), right.import.range.start()))
  });
  found
}

/// Extracts the import kind and its argument without resolving the path.
#[must_use]
pub fn import_call<'doc, 'src>(
  map: &ScopeMap,
  parsed: &Parsed,
  node: Node<'doc, 'src>,
) -> Option<(ImportKind, Node<'doc, 'src>)> {
  let apply = Apply::cast(node)?;
  let function = unparenthesise(apply.function()?.syntax());
  let argument = apply.argument()?.syntax();
  let origin = |head| resolve(map, parsed.document(), head);
  if matches!(origin(function), Origin::Builtin(name) if name == "import") {
    return Some((ImportKind::Import, argument));
  }
  // `f a p`: the inner call is `f a`.
  let inner = Apply::cast(function)?;
  let callee = unparenthesise(inner.function()?.syntax());
  let first = inner.argument()?.syntax();
  let resolved = origin(callee);
  if matches!(&resolved, Origin::Builtin(name) if name == "scopedImport") {
    return Some((ImportKind::ScopedImport, argument));
  }
  // A local function with the same spelling is not a package import.
  // Retain the conventional bare names in incomplete scopes.
  let named = |head, resolved, names: &[&str]| {
    let key = match resolved {
      Origin::Package(path) | Origin::Parameter(path) => path.last().cloned(),
      Origin::Unknown => last_name(head),
      _ => None,
    };
    key.is_some_and(|key| names.contains(&key.as_str()))
  };
  if named(callee, resolved, &["callPackage", "callPackages"]) {
    return Some((ImportKind::CallPackage, first));
  }
  let with = Apply::cast(callee)?.function()?.syntax();
  named(with, origin(with), &["callPackageWith", "callPackagesWith"])
    .then_some((ImportKind::CallPackage, first))
}

/// Strips parentheses.
#[must_use]
pub fn unparenthesise<'doc, 'src>(mut node: Node<'doc, 'src>) -> Node<'doc, 'src> {
  while let Some(Expression::Parenthesized(inner)) = Expression::cast(node) {
    match inner.expression() {
      Some(expression) => node = expression.syntax(),
      None => break,
    }
  }
  node
}

fn module_imports(parsed: &Parsed) -> Vec<Node<'_, '_>> {
  let Some(set) = parsed
    .root()
    .child_nodes()
    .next()
    .and_then(|root| module_set(root).0)
  else {
    return Vec::new();
  };
  let mut items = Vec::new();
  for entry in set.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    if binding
      .path()
      .and_then(single_name)
      .is_none_or(|(name, _)| name != "imports")
    {
      continue;
    }
    let value = Binding::value(binding).map(|value| unparenthesise(value.syntax()));
    if let Some(Expression::List(list)) = value.and_then(Expression::cast) {
      items.extend(list.items().map(|item| unparenthesise(item.syntax())));
    }
  }
  items
}

/// Computes the static paths of one file's expressions.
pub struct Paths<'a> {
  db:     &'a dyn Db,
  file:   SourceFile,
  parsed: &'a Parsed,
  map:    &'a ScopeMap,
  dir:    Option<PathBuf>,
}

impl<'a> Paths<'a> {
  /// Prepares path resolution in `file`, whose tree and scopes are given.
  #[must_use]
  pub fn new(db: &'a dyn Db, file: SourceFile, parsed: &'a Parsed, map: &'a ScopeMap) -> Self {
    let dir = file.path(db).parent().map(Path::to_owned);
    Self {
      db,
      file,
      parsed,
      map,
      dir,
    }
  }

  /// Resolves literals, lookup paths, flake inputs and local aliases.
  /// Accepts literal suffixes such as `./dir + "/x.nix"` and
  /// `"${./dir}/x.nix"`. Returns `None` for unknown paths or alias chains
  /// exceeding [`MAX_PATH_HOPS`].
  #[must_use]
  pub fn of(&self, node: Node<'_, '_>) -> Option<PathBuf> {
    self.path(node, MAX_PATH_HOPS)
  }

  fn node(&self, id: ElementId) -> Option<Node<'a, 'a>> {
    self.parsed.document().element(id)?.as_node()
  }

  fn path(&self, node: Node<'_, '_>, hops: u32) -> Option<PathBuf> {
    let node = unparenthesise(node);
    match Expression::cast(node)? {
      Expression::Literal(literal) => {
        let token = literal.token()?;
        match token.kind() {
          SyntaxKind::Path => resolve_literal(token.text(), self.dir.as_deref()?),
          SyntaxKind::SearchPath => self.search_path(token.text()),
          SyntaxKind::Identifier => self.name(node, hops),
          _ => None,
        }
      },
      Expression::Binary(binary) if binary.operator() == Some(BinaryOperator::Add) => {
        let base = self.path(binary.left()?.syntax(), hops)?;
        let suffix = literal_string(binary.right()?.syntax())?;
        Some(append(&base, &suffix))
      },
      Expression::String(string) => {
        let mut parts = string.parts();
        let StringPart::Interpolation(first) = parts.next()? else {
          return None;
        };
        let base = self.path(first.expression()?.syntax(), hops)?;
        let mut suffix = String::new();
        for part in parts {
          let StringPart::Fragment(fragment) = part else {
            return None;
          };
          suffix.push_str(plain_fragment(fragment.text())?);
        }
        Some(append(&base, &suffix))
      },
      Expression::Select(select) if select.default().is_none() => {
        // `inputs.nixpkgs` where `inputs` is the flake's `outputs` argument.
        let reference = self
          .map
          .reference_by_element(select.value()?.syntax().id())?;
        let definition = self.map.definition(reference.definition()?);
        if !matches!(
          definition.kind,
          DefinitionKind::LambdaArgument | DefinitionKind::LambdaAlias
        ) {
          return None;
        }
        let (name, _) = single_name(select.path()?)?;
        let lambda = self.node(definition.node())?;
        self.flake_input(lambda, &name)
      },
      _ => None,
    }
  }

  fn name(&self, node: Node<'_, '_>, hops: u32) -> Option<PathBuf> {
    let hops = hops.checked_sub(1)?;
    let reference = self.map.reference_by_element(node.id())?;
    let definition = self.map.definition(reference.definition()?);
    if let Some(value) = definition.bound_value() {
      return self.path(self.node(value)?, hops);
    }
    match (definition.kind, definition.sites.as_slice()) {
      (DefinitionKind::Formal, [site]) => {
        // Formal -> FormalSet -> Lambda.
        let lambda = self.node(site.node)?.parent()?.parent()?;
        self.flake_input(lambda, &definition.name)
      },
      _ => None,
    }
  }

  fn flake_input(&self, lambda: Node<'_, '_>, name: &str) -> Option<PathBuf> {
    if !is_flake(self.file.path(self.db))
      || outputs_function(self.parsed).is_none_or(|outputs| outputs.syntax() != lambda)
    {
      return None;
    }
    if name == "self" {
      return self.dir.clone();
    }
    self
      .db
      .settings()
      .inputs(self.db)
      .flake_input(self.dir.as_deref()?, name)
      .map(Path::to_owned)
  }

  // Track missing candidates too. A new file can change lookup order.
  fn search_path(&self, text: &str) -> Option<PathBuf> {
    let inner = text.strip_prefix('<')?.strip_suffix('>')?;
    let found = self
      .db
      .settings()
      .inputs(self.db)
      .find_file(inner, |path| {
        self.db.load(&normalise(path)).status(self.db) != FileStatus::Missing
      })?;
    Some(normalise(&found))
  }
}

fn plain_fragment(text: &str) -> Option<&str> {
  (!text.contains(['\\', '$', '\''])).then_some(text)
}

// Nix concatenates the suffix as text before normalising the path.
fn append(base: &Path, suffix: &str) -> PathBuf {
  let mut joined = base.as_os_str().to_owned();
  joined.push(suffix);
  normalise(Path::new(&joined))
}

/// Resolves the text of a path literal against `dir` and the home
/// directory, removing `.` and `..` lexically as Nix does.
#[must_use]
pub fn resolve_literal(literal: &str, dir: &Path) -> Option<PathBuf> {
  let joined = if let Some(rest) = literal.strip_prefix("~/") {
    PathBuf::from(std::env::var_os("HOME")?).join(rest)
  } else if literal.starts_with('/') {
    PathBuf::from(literal)
  } else {
    dir.join(literal)
  };
  Some(normalise(&joined))
}

/// Removes `.` and applies `..` without touching the file system, as Nix
/// does when it parses a path.
#[must_use]
pub fn normalise(path: &Path) -> PathBuf {
  let mut normal = PathBuf::new();
  for component in path.components() {
    match component {
      Component::CurDir => {},
      Component::ParentDir => {
        normal.pop();
      },
      other => normal.push(other),
    }
  }
  normal
}
