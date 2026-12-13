//! Workspace symbols and reverse lookups by path.
//!
//! Files in one directory share a shard. A change to a file's [`Summary`]
//! invalidates that shard's index. Reverse lookups consult every shard.

use std::{
  collections::{BTreeMap, HashMap, HashSet},
  path::{Path, PathBuf},
  sync::Arc,
};

use nixon::{
  Node,
  SyntaxKind,
  TextRange,
  ast::{AstNode as _, AttributeEntry, Expression},
};

use crate::{
  Db,
  FileStatus,
  Parsed,
  SourceFile,
  parse,
  resolve::{Import, Importer, collect_imports, resolve_literal, unparenthesise},
  scope::scopes,
  syntax::{body_chain, component_range, trimmed_range},
};

/// How many shards the workspace is split into.
pub const SHARDS: usize = 64;

#[expect(
  missing_docs,
  reason = "salsa generates undocumented constructors, getters and setters"
)]
mod inputs {
  use std::{path::PathBuf, sync::Arc};

  /// Workspace files grouped by directory hash.
  #[salsa::input(debug)]
  pub struct Shard {
    /// The paths, sorted.
    #[returns(ref)]
    pub paths: Arc<[PathBuf]>,
  }
}

pub use inputs::Shard;

/// Returns the shard `path` belongs to: files of one directory share one,
/// so adding a file changes one shard.
#[must_use]
pub fn shard_of(path: &Path) -> usize {
  use std::hash::{Hash as _, Hasher as _};
  let mut hasher = std::hash::DefaultHasher::new();
  path.parent().unwrap_or(path).hash(&mut hasher);
  let shards = u64::try_from(SHARDS).unwrap_or(1);
  usize::try_from(hasher.finish() % shards).unwrap_or_default()
}

/// Kind of declaration represented by a workspace symbol.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SymbolKind {
  /// A key of the set the file evaluates to whose value is a function.
  Function,
  /// A key whose value is an attribute set, or that has nested keys.
  Set,
  /// Any other key.
  Attribute,
  /// A top-level `let` binding.
  Let,
}

/// A top-level binding or exported attribute.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct Symbol {
  pub name:  Box<str>,
  /// What it stands for.
  pub kind:  SymbolKind,
  /// The range of its first site's name.
  pub range: TextRange,
}

/// A path literal and the path it names.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct PathLiteral {
  /// The range of the literal.
  pub range: TextRange,
  /// The absolute, lexically normalised path.
  pub path:  PathBuf,
}

/// What one file contributes to the index.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Summary {
  /// The static imports, in source order ([`crate::imports`]).
  pub imports: Arc<[Import]>,
  /// The names the file offers, in source order.
  pub symbols: Arc<[Symbol]>,
  /// The path literals `./x`, `../x`, `/x` and `~/x`, in source order.
  pub paths:   Arc<[PathLiteral]>,
}

/// Summarises imports, symbols and path literals. Files without text
/// yield an empty summary.
#[salsa::tracked(returns(clone))]
pub fn summary(db: &dyn Db, file: SourceFile) -> Arc<Summary> {
  if file.status(db) != FileStatus::Text {
    return Arc::default();
  }
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let dir = file.path(db).parent().map(Path::to_owned);
  Arc::new(Summary {
    imports: collect_imports(db, file, &parsed, &map).into(),
    symbols: file_symbols(db, file),
    paths:   dir
      .map_or_else(Vec::new, |dir| path_literals(&parsed, &dir))
      .into(),
  })
}

/// Returns top-level `let` bindings and root set keys without resolving
/// imports.
#[salsa::tracked(returns(clone))]
pub fn file_symbols(db: &dyn Db, file: SourceFile) -> Arc<[Symbol]> {
  symbols(&parse(db, file)).into()
}

fn symbols(parsed: &Parsed) -> Vec<Symbol> {
  let mut found = Vec::new();
  let mut seen = HashSet::new();
  for node in parsed.root().child_nodes().take(1).flat_map(body_chain) {
    match Expression::cast(node) {
      Some(Expression::LetIn(let_in)) => {
        entries(let_in.entries(), true, &mut HashSet::new(), &mut found);
      },
      Some(Expression::AttributeSet(set)) => entries(set.entries(), false, &mut seen, &mut found),
      _ => {},
    }
  }
  found
}

// Record only the first site of each static name.
fn entries<'doc, 'src: 'doc>(
  entries: impl Iterator<Item = AttributeEntry<'doc, 'src>>,
  bound: bool,
  seen: &mut HashSet<Box<str>>,
  found: &mut Vec<Symbol>,
) {
  let mut add = |name: &str, kind: SymbolKind, range: TextRange| {
    if seen.insert(name.into()) {
      found.push(Symbol {
        name: name.into(),
        kind: if bound { SymbolKind::Let } else { kind },
        range,
      });
    }
  };
  for entry in entries {
    match entry {
      AttributeEntry::Binding(binding) => {
        let Some(path) = binding.path() else {
          continue;
        };
        let mut components = path.components();
        let Some(first) = components.next() else {
          continue;
        };
        let Some(name) = first.static_name() else {
          continue;
        };
        let kind = if components.next().is_some() {
          SymbolKind::Set
        } else {
          value_kind(binding.value().map(nixon::ast::AstNode::syntax))
        };
        let range = component_range(first);
        add(&name, kind, range);
      },
      AttributeEntry::Inherit(inherit) => {
        for component in inherit.attributes() {
          if let Some(name) = component.static_name() {
            let range = component_range(component);
            add(&name, SymbolKind::Attribute, range);
          }
        }
      },
    }
  }
}

fn value_kind(value: Option<Node<'_, '_>>) -> SymbolKind {
  match value.map(unparenthesise).map(Node::kind) {
    Some(SyntaxKind::Lambda) => SymbolKind::Function,
    Some(SyntaxKind::AttributeSet) => SymbolKind::Set,
    _ => SymbolKind::Attribute,
  }
}

fn path_literals(parsed: &Parsed, dir: &Path) -> Vec<PathLiteral> {
  parsed
    .root()
    .descendants()
    .filter_map(nixon::Element::as_node)
    .filter(|node| node.kind() == SyntaxKind::Literal)
    .filter_map(|node| {
      let token = node.token(SyntaxKind::Path)?;
      Some(PathLiteral {
        range: trimmed_range(node),
        path:  resolve_literal(token.text(), dir)?,
      })
    })
    .collect()
}

/// The reverse tables of one shard.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ShardIndex {
  /// Importing files and [`Summary::imports`] indices by path, before
  /// directory imports expand to `default.nix`.
  pub importers: HashMap<PathBuf, Vec<(SourceFile, usize)>>,
  /// Files and [`Summary::paths`] indices by literal target, sorted by
  /// path to keep directory entries together.
  pub paths:     BTreeMap<PathBuf, Vec<(SourceFile, usize)>>,
  /// The files of the shard holding text with their summaries.
  pub files:     Vec<(SourceFile, Arc<Summary>)>,
}

/// Loads the shard's files and indexes their summaries.
#[salsa::tracked(returns(clone), lru = 256)]
pub fn shard_index(db: &dyn Db, shard: Shard) -> Arc<ShardIndex> {
  let mut index = ShardIndex::default();
  for path in shard.paths(db).iter() {
    let file = db.load(path);
    if file.status(db) != FileStatus::Text {
      continue;
    }
    let summary = summary(db, file);
    for (position, import) in summary.imports.iter().enumerate() {
      index
        .importers
        .entry(import.path.clone())
        .or_default()
        .push((file, position));
    }
    for (position, literal) in summary.paths.iter().enumerate() {
      index
        .paths
        .entry(literal.path.clone())
        .or_default()
        .push((file, position));
    }
    index.files.push((file, summary));
  }
  Arc::new(index)
}

/// Returns the index of every shard of the workspace.
#[must_use]
pub fn workspace_index(db: &dyn Db) -> Vec<Arc<ShardIndex>> {
  db.workspace()
    .iter()
    .map(|shard| shard_index(db, *shard))
    .collect()
}

/// Returns the imports of exactly `path` in the workspace, unsorted.
#[must_use]
pub fn importers_of(db: &dyn Db, path: &Path) -> Vec<Importer> {
  let mut found = Vec::new();
  for index in workspace_index(db) {
    let Some(edges) = index.importers.get(path) else {
      continue;
    };
    for (file, position) in edges {
      if let Some(import) = summary(db, *file).imports.get(*position) {
        found.push(Importer {
          file:   *file,
          import: import.clone(),
        });
      }
    }
  }
  found
}

/// Returns every path literal of the workspace naming exactly `path`, with
/// its file, unsorted.
#[must_use]
pub fn literals_naming(db: &dyn Db, path: &Path) -> Vec<(SourceFile, PathLiteral)> {
  let mut found = Vec::new();
  for index in workspace_index(db) {
    for (file, position) in index.paths.get(path).into_iter().flatten() {
      if let Some(literal) = summary(db, *file).paths.get(*position) {
        found.push((*file, literal.clone()));
      }
    }
  }
  found
}

/// Returns every path literal of the workspace naming `path` or a path
/// inside it, with its file, sorted by file and position.
#[must_use]
pub fn literals_under(db: &dyn Db, path: &Path) -> Vec<(SourceFile, PathLiteral)> {
  let mut found = Vec::new();
  for index in workspace_index(db) {
    let under = index
      .paths
      .range(path.to_owned()..)
      .take_while(|(named, _)| named.starts_with(path));
    for (_, literals) in under {
      for (file, position) in literals {
        if let Some(literal) = summary(db, *file).paths.get(*position) {
          found.push((*file, literal.clone()));
        }
      }
    }
  }
  found.sort_by(|left, right| {
    (left.0.path(db), left.1.range.start()).cmp(&(right.0.path(db), right.1.range.start()))
  });
  found
}
