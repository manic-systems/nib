//! Lexical name resolution within a file.
//!
//! Lexical bindings and globals take precedence over `with`. When neither
//! applies, resolution records candidate namespaces innermost first.
//! Identifiers in attribute paths are keys. Dynamic keys and interpolations
//! contain ordinary expressions.

use std::{
  collections::{BTreeMap, HashMap, HashSet},
  sync::Arc,
};

use nixon::{
  ElementId,
  Node,
  SyntaxKind,
  TextRange,
  TextSize,
  ast::{
    AstNode as _,
    AttributeComponent,
    AttributeEntry,
    AttributeSet,
    Binding,
    Inherit,
    Lambda,
    LetIn,
    With,
  },
};

use crate::{
  Db,
  Parsed,
  SourceFile,
  parse,
  syntax::{
    component_element,
    component_range,
    identifier_reference,
    inherit_source,
    is_recursive_set,
    trimmed_range,
  },
};

macro_rules! index_type {
  ($(#[$attribute:meta])* $name:ident) => {
    $(#[$attribute])*
    #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct $name(u32);

    impl $name {
      /// Returns the position of the item in its table.
      #[must_use]
      pub const fn index(self) -> usize {
        self.0 as usize
      }

      pub(crate) fn from_index(index: usize) -> Self {
        Self(u32::try_from(index).unwrap_or(u32::MAX))
      }
    }
  };
}

index_type!(
  /// Identifies a [`Scope`] within one [`ScopeMap`].
  ScopeId
);
index_type!(
  /// Identifies a [`Definition`] within one [`ScopeMap`].
  DefinitionId
);
index_type!(
  /// Identifies a [`Reference`] within one [`ScopeMap`].
  ReferenceId
);
index_type!(
  /// Identifies a [`WithScope`] within one [`ScopeMap`].
  WithId
);
index_type!(
  /// Identifies a liveness region in [`crate::live`].
  RegionId
);

/// What introduced a scope.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScopeKind {
  /// Globals live outside the root scope, which has no definitions.
  Root,
  /// A `let ... in ...` expression.
  Let,
  /// A legacy `let { ... }` expression.
  LegacyLet,
  /// A `rec { ... }` attribute set.
  Rec,
  /// A function's parameters and optional alias.
  Lambda,
  /// The body of a `with` expression.
  With(WithId),
}

/// A region of the file in which a set of names is visible.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Scope {
  pub id:     ScopeId,
  /// The enclosing scope, `None` only for the root.
  pub parent: Option<ScopeId>,
  /// What introduced the scope.
  pub kind:   ScopeKind,
  /// The `LetIn`, `LegacyLet`, `AttributeSet`, `Lambda` or `With` node, or
  /// the root.
  pub node:   ElementId,
  /// The trimmed range in which the scope's names are visible.
  pub range:  TextRange,
  names:      BTreeMap<Box<str>, DefinitionId>,
}

impl Scope {
  /// Iterates over the scope's own definitions, sorted by name.
  pub fn definitions(&self) -> impl Iterator<Item = DefinitionId> + '_ {
    self.names.values().copied()
  }

  /// Returns the scope's own definition of `name`.
  #[must_use]
  pub fn get(&self, name: &str) -> Option<DefinitionId> {
    self.names.get(name).copied()
  }
}

/// Which construct a definition belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DefinitionKind {
  /// A binding or inherited name in `let ... in`.
  Let,
  /// A binding or inherited name in a legacy `let { }`.
  LegacyLet,
  /// An attribute of a `rec { }` set.
  Rec,
  /// The parameter in `x: body`.
  LambdaParameter,
  /// The alias in `x @ { ... }: body` or `{ ... } @ x: body`.
  LambdaAlias,
  /// A parameter in `{ x ? default, ... }: body`.
  NamedParameter,
}

/// How one site of a definition binds its name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SiteKind {
  /// `name = value;` or `name.more.path = value;`.
  Binding {
    /// The value expression, if it parsed.
    value:  Option<ElementId>,
    /// Whether the path has more than one component, so the value is only
    /// part of the name's value.
    dotted: bool,
  },
  /// `inherit name;` or `inherit (source) name;`.
  Inherit {
    /// The source expression of `inherit (source)`.
    source: Option<ElementId>,
  },
  /// A simple parameter or pattern alias.
  Parameter,
  NamedParameter {
    /// The default expression, if any.
    default: Option<ElementId>,
  },
}

/// One place that binds a definition's name.
///
/// `a.x = 1; a.y = 2;` in one `let` is a single definition with two sites.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DefinitionSite {
  /// The range of the name token (trimmed for quoted names).
  pub name_range: TextRange,
  pub node:       ElementId,
  pub kind:       SiteKind,
}

/// A name bound by a `let`, `rec`, legacy `let { }` or function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Definition {
  pub id:    DefinitionId,
  pub name:  Box<str>,
  /// The construct binding the name.
  pub kind:  DefinitionKind,
  /// The scope the name is bound in.
  pub scope: ScopeId,
  /// Non-empty, in source order.
  pub sites: Vec<DefinitionSite>,
}

impl Definition {
  /// Returns the first binding site.
  ///
  /// # Panics
  ///
  /// Panics if `sites` is empty.
  #[must_use]
  pub fn first_site(&self) -> DefinitionSite {
    self.sites[0]
  }

  /// Returns the range of the first site's name token.
  ///
  /// # Panics
  ///
  /// Panics if `sites` is empty.
  #[must_use]
  pub fn name_range(&self) -> TextRange {
    self.first_site().name_range
  }

  /// Returns the first site's defining node.
  ///
  /// # Panics
  ///
  /// Panics if `sites` is empty.
  #[must_use]
  pub fn node(&self) -> ElementId {
    self.first_site().node
  }

  /// Returns the expression of a single undotted `let` or `rec` binding.
  /// Returns `None` for inherits, missing values and multiple sites.
  #[must_use]
  pub const fn bound_value(&self) -> Option<ElementId> {
    let [site] = self.sites.as_slice() else {
      return None;
    };
    match (self.kind, site.kind) {
      (
        DefinitionKind::Let | DefinitionKind::LegacyLet | DefinitionKind::Rec,
        SiteKind::Binding {
          value: Some(value),
          dotted: false,
        },
      ) => Some(value),
      _ => None,
    }
  }

  /// Returns whether every site is an `inherit`.
  #[must_use]
  pub fn is_inherited(&self) -> bool {
    self
      .sites
      .iter()
      .all(|site| matches!(site.kind, SiteKind::Inherit { .. }))
  }
}

/// What a reference resolved to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Resolution {
  /// A lexical definition.
  Definition(DefinitionId),
  /// A name from [`crate::Settings::globals`].
  Global,
  /// Not lexically bound, but inside these `with` scopes, innermost first.
  With(Box<[WithId]>),
  /// Not bound anywhere.
  Unresolved,
}

/// How a reference appears in the source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReferenceKind {
  /// An identifier expression.
  Identifier,
  /// A name in a plain `inherit name;`.
  Inherit,
}

/// One use of a variable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reference {
  pub id:             ReferenceId,
  pub name:           Box<str>,
  /// The identifier token's range (trimmed for quoted inherit names).
  pub range:          TextRange,
  /// The `Literal` node of an identifier expression, or the identifier token
  /// or string node in an `inherit`.
  pub element:        ElementId,
  pub kind:           ReferenceKind,
  /// The scope the name was looked up from.
  pub scope:          ScopeId,
  /// What the name resolved to.
  pub resolution:     Resolution,
  pub(crate) regions: Option<u32>,
}

impl Reference {
  /// Returns the definition the reference resolved to, if lexical.
  #[must_use]
  pub const fn definition(&self) -> Option<DefinitionId> {
    match self.resolution {
      Resolution::Definition(id) => Some(id),
      _ => None,
    }
  }
}

/// A `with` expression.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WithScope {
  /// The `with`'s identifier.
  pub id:             WithId,
  pub node:           ElementId,
  /// The scope covering the `with` body.
  pub scope:          ScopeId,
  /// The trimmed range of the whole `with` expression.
  pub range:          TextRange,
  /// The trimmed range of the namespace expression after `with`.
  pub namespace:      TextRange,
  references_through: Vec<ReferenceId>,
}

// References in this region die only when every owner is dead.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Region {
  pub(crate) owners: Vec<DefinitionId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RegionLink {
  pub(crate) region: RegionId,
  pub(crate) parent: Option<u32>,
}

/// Resolved names for one file. IDs belong to the map that issued them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScopeMap {
  scopes:                  Vec<Scope>,
  definitions:             Vec<Definition>,
  references:              Vec<Reference>,
  withs:                   Vec<WithScope>,
  references_to:           Vec<Vec<ReferenceId>>,
  pub(crate) regions:      Vec<Region>,
  pub(crate) region_links: Vec<RegionLink>,
  index:                   Index,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Index {
  // First reference per element.
  references_by_element: HashMap<u32, ReferenceId>,
  // Sorted by start offset.
  sites:                 Vec<(TextRange, DefinitionId)>,
  // Largest end among sites[..=i], for overlapping ranges.
  sites_max_end:         Vec<TextSize>,
  // Sorted by start, outer before inner, then by ID.
  scopes:                Vec<ScopeId>,
  // Index of the nearest preceding scope containing each range.
  scopes_containing:     Vec<Option<u32>>,
  scopes_by_node:        HashMap<u32, ScopeId>,
  // Each list is sorted by range.
  references_by_name:    HashMap<Box<str>, Vec<ReferenceId>>,
}

impl ScopeMap {
  /// The root scope comes first.
  #[must_use]
  pub fn scopes(&self) -> &[Scope] {
    &self.scopes
  }

  /// Returns the scope identified by `id`.
  ///
  /// # Panics
  ///
  /// Panics if `id` is outside the scope table.
  #[must_use]
  pub fn scope(&self, id: ScopeId) -> &Scope {
    &self.scopes[id.index()]
  }

  /// Returns every definition, in preorder of their scopes.
  #[must_use]
  pub fn definitions(&self) -> &[Definition] {
    &self.definitions
  }

  /// Returns the definition identified by `id`.
  ///
  /// # Panics
  ///
  /// Panics if `id` is outside the definition table.
  #[must_use]
  pub fn definition(&self, id: DefinitionId) -> &Definition {
    &self.definitions[id.index()]
  }

  /// Returns every reference, sorted by range.
  #[must_use]
  pub fn references(&self) -> &[Reference] {
    &self.references
  }

  /// References wholly inside a source range, in document order.
  pub fn references_in(&self, range: TextRange) -> impl Iterator<Item = &Reference> + '_ {
    let first = self
      .references
      .partition_point(|r| r.range.start() < range.start());
    self.references[first..]
      .iter()
      .take_while(move |r| r.range.start() < range.end())
      .filter(move |r| range.contains_range(r.range))
  }

  /// Returns the reference identified by `id`.
  ///
  /// # Panics
  ///
  /// Panics if `id` is outside the reference table.
  #[must_use]
  pub fn reference(&self, id: ReferenceId) -> &Reference {
    &self.references[id.index()]
  }

  /// Yields references to `definition` in source order.
  ///
  /// # Panics
  ///
  /// Panics if `definition` is outside the analysed map.
  pub fn references_to(&self, definition: DefinitionId) -> impl Iterator<Item = &Reference> + '_ {
    self.references_to[definition.index()]
      .iter()
      .map(|id| self.reference(*id))
  }

  /// Returns the reference whose name covers `offset`, preferring the one
  /// starting at `offset` when two touch it.
  #[must_use]
  pub fn reference_at(&self, offset: TextSize) -> Option<&Reference> {
    let after = self
      .references
      .partition_point(|reference| reference.range.start() <= offset);
    let candidates = &self.references[after.saturating_sub(2)..after];
    candidates
      .iter()
      .rev()
      .find(|reference| reference.range.contains_inclusive(offset))
  }

  /// Returns the reference recorded for `element`: a `Literal` node, or a
  /// name token or string node in an `inherit`.
  #[must_use]
  pub fn reference_by_element(&self, element: ElementId) -> Option<&Reference> {
    let id = self.index.references_by_element.get(&element.get())?;
    Some(self.reference(*id))
  }

  /// Returns the earliest definition whose name covers `offset`.
  #[must_use]
  pub fn definition_at(&self, offset: TextSize) -> Option<&Definition> {
    let sites = &self.index.sites;
    let after = sites.partition_point(|(range, _)| range.start() <= offset);
    (0..after)
      .rev()
      .take_while(|index| self.index.sites_max_end[*index] >= offset)
      .filter(|index| sites[*index].0.contains_inclusive(offset))
      .map(|index| sites[index].1)
      .min()
      .map(|id| self.definition(id))
  }

  /// Returns each site's name range and definition in start order.
  /// Walk alongside the token stream to classify names in one pass.
  #[must_use]
  pub fn sites_by_range(&self) -> &[(TextRange, DefinitionId)] {
    &self.index.sites
  }

  /// Returns the innermost scope whose range contains `offset`, preferring
  /// the one starting at `offset` when two sibling scopes touch it.
  #[must_use]
  pub fn scope_at(&self, offset: TextSize) -> ScopeId {
    let order = &self.index.scopes;
    let after = order.partition_point(|id| self.scope(*id).range.start() <= offset);
    let mut candidate = after.checked_sub(1);
    while let Some(index) = candidate {
      let id = order[index];
      if self.scope(id).range.contains_inclusive(offset) {
        return id;
      }
      candidate = self.index.scopes_containing[index].map(|parent| parent as usize);
    }
    ScopeId(0)
  }

  /// Returns the scope introduced by `node`: a `LetIn`, `LegacyLet`, `rec`
  /// `AttributeSet`, `Lambda` or `With` node, or the root.
  #[must_use]
  pub fn scope_of_node(&self, node: ElementId) -> Option<ScopeId> {
    self.index.scopes_by_node.get(&node.get()).copied()
  }

  /// Iterates over the references to `name` whose range lies inside
  /// `range`, in source order.
  pub fn references_named_in<'map>(
    &'map self,
    name: &str,
    range: TextRange,
  ) -> impl Iterator<Item = &'map Reference> + 'map {
    let ids = self
      .index
      .references_by_name
      .get(name)
      .map_or(&[][..], Vec::as_slice);
    let start = ids.partition_point(|id| self.reference(*id).range.start() < range.start());
    ids[start..]
      .iter()
      .map(|id| self.reference(*id))
      .take_while(move |reference| reference.range.start() <= range.end())
      .filter(move |reference| range.contains_range(reference.range))
  }

  /// Yields `scope` and its ancestors, innermost first.
  ///
  /// # Panics
  ///
  /// Panics if `scope` is outside this map.
  pub fn ancestors(&self, scope: ScopeId) -> impl Iterator<Item = &Scope> {
    std::iter::successors(Some(self.scope(scope)), |scope| {
      scope.parent.map(|parent| self.scope(parent))
    })
  }

  /// Resolves `name` lexically from `scope`, excluding globals and `with`.
  ///
  /// # Panics
  ///
  /// Panics if `scope` is outside this map.
  #[must_use]
  pub fn lookup(&self, scope: ScopeId, name: &str) -> Option<DefinitionId> {
    self.ancestors(scope).find_map(|scope| scope.get(name))
  }

  fn resolve(
    &self,
    scope: ScopeId,
    name: &str,
    is_global: impl FnOnce(&str) -> bool,
  ) -> Resolution {
    let mut withs = Vec::new();
    for scope in self.ancestors(scope) {
      if let ScopeKind::With(with) = scope.kind {
        withs.push(with);
      } else if let Some(definition) = scope.get(name) {
        return Resolution::Definition(definition);
      }
    }
    if is_global(name) {
      Resolution::Global
    } else if withs.is_empty() {
      Resolution::Unresolved
    } else {
      Resolution::With(withs.into_boxed_slice())
    }
  }

  /// Checks whether moving `reference` to `scope` preserves its binding.
  ///
  /// # Panics
  ///
  /// Panics if `scope` is outside this map.
  #[must_use]
  pub fn resolves_same(&self, scope: ScopeId, reference: &Reference) -> bool {
    self.resolve(scope, &reference.name, |_| {
      reference.resolution == Resolution::Global
    }) == reference.resolution
  }

  /// Returns enclosing `with` scopes, innermost first.
  ///
  /// # Panics
  ///
  /// Panics if `scope` is outside this map.
  #[must_use]
  pub fn enclosing_withs(&self, scope: ScopeId) -> Vec<WithId> {
    self
      .ancestors(scope)
      .filter_map(|scope| {
        match scope.kind {
          ScopeKind::With(with) => Some(with),
          _ => None,
        }
      })
      .collect()
  }

  /// Returns every `with` expression, in preorder.
  #[must_use]
  pub fn withs(&self) -> &[WithScope] {
    &self.withs
  }

  /// Returns the `with` expression identified by `id`.
  ///
  /// # Panics
  ///
  /// Panics if `id` is outside the `with` table.
  #[must_use]
  pub fn with_scope(&self, id: WithId) -> &WithScope {
    &self.withs[id.index()]
  }

  /// Yields references that may resolve through `with` in source order.
  ///
  /// # Panics
  ///
  /// Panics if `with` is outside the `with` table.
  pub fn references_through(&self, with: WithId) -> impl Iterator<Item = &Reference> + '_ {
    self.withs[with.index()]
      .references_through
      .iter()
      .map(|id| self.reference(*id))
  }

  pub(crate) fn regions_of(&self, reference: &Reference) -> impl Iterator<Item = RegionId> + '_ {
    std::iter::successors(reference.regions, |link| {
      self.region_links[*link as usize].parent
    })
    .map(|link| self.region_links[link as usize].region)
  }
}

/// Resolves every name in `file`.
#[salsa::tracked(returns(clone), lru = 256)]
pub fn scopes(db: &dyn Db, file: SourceFile) -> Arc<ScopeMap> {
  let parsed = parse(db, file);
  let settings = db.settings();
  let globals = settings
    .globals(db)
    .iter()
    .map(String::as_str)
    .collect::<HashSet<_>>();
  Arc::new(build(&parsed, &|name| globals.contains(name)))
}

/// Resolves names in standalone syntax, using `is_global` for names
/// without lexical bindings. Use [`scopes`] for a database file.
#[must_use]
pub fn build(parsed: &Parsed, is_global: &dyn Fn(&str) -> bool) -> ScopeMap {
  let root = parsed.root();
  let mut builder = Builder {
    is_global,
    map: ScopeMap {
      scopes:        Vec::new(),
      definitions:   Vec::new(),
      references:    Vec::new(),
      withs:         Vec::new(),
      references_to: Vec::new(),
      regions:       Vec::new(),
      region_links:  Vec::new(),
      index:         Index::default(),
    },
    stack: Vec::new(),
  };
  let root_scope = builder.new_scope(None, ScopeKind::Root, root.id(), root.range());
  builder.stack.push(Task {
    node:    root,
    scope:   root_scope,
    regions: None,
  });
  while let Some(task) = builder.stack.pop() {
    builder.visit(task);
  }
  builder.finish()
}

#[derive(Clone, Copy)]
struct Task<'doc, 'src> {
  node:    Node<'doc, 'src>,
  scope:   ScopeId,
  regions: Option<u32>,
}

#[derive(Clone, Copy)]
struct EntryContext {
  // Values, dynamic keys and inherit sources see the recursive scope.
  inner:    ScopeId,
  // Plain `inherit a;` reads a from outside even when it binds a inside.
  outer:    ScopeId,
  defining: bool,
  regions:  Option<u32>,
}

struct Builder<'doc, 'src, 'globals> {
  is_global: &'globals dyn Fn(&str) -> bool,
  map:       ScopeMap,
  // An explicit stack because operator chains nest arbitrarily deep.
  stack:     Vec<Task<'doc, 'src>>,
}

impl<'doc, 'src> Builder<'doc, 'src, '_> {
  fn visit(&mut self, task: Task<'doc, 'src>) {
    let Task {
      node,
      scope,
      regions,
    } = task;
    match node.kind() {
      SyntaxKind::Literal => {
        if let Some(token) = identifier_reference(node) {
          self.add_reference(
            token.text(),
            token.range(),
            node.id(),
            ReferenceKind::Identifier,
            scope,
            regions,
          );
        }
      },
      SyntaxKind::AttributeSet => {
        let Some(set) = AttributeSet::cast(node) else {
          return;
        };
        if is_recursive_set(set) {
          let inner = self.new_scope(Some(scope), ScopeKind::Rec, node.id(), trimmed_range(node));
          self.define_entries(node, inner, DefinitionKind::Rec);
          let start = self.stack.len();
          self.visit_entries(node, EntryContext {
            inner,
            outer: scope,
            defining: true,
            regions,
          });
          self.stack[start..].reverse();
        } else {
          let start = self.stack.len();
          self.visit_entries(node, EntryContext {
            inner: scope,
            outer: scope,
            defining: false,
            regions,
          });
          self.stack[start..].reverse();
        }
      },
      SyntaxKind::LetIn => {
        let inner = self.new_scope(Some(scope), ScopeKind::Let, node.id(), trimmed_range(node));
        self.define_entries(node, inner, DefinitionKind::Let);
        let start = self.stack.len();
        self.visit_entries(node, EntryContext {
          inner,
          outer: scope,
          defining: true,
          regions,
        });
        if let Some(body) = LetIn::cast(node).and_then(LetIn::body) {
          self.push(body.syntax(), inner, regions);
        }
        self.stack[start..].reverse();
      },
      SyntaxKind::LegacyLet => {
        let inner = self.new_scope(
          Some(scope),
          ScopeKind::LegacyLet,
          node.id(),
          trimmed_range(node),
        );
        self.define_entries(node, inner, DefinitionKind::LegacyLet);
        let start = self.stack.len();
        self.visit_entries(node, EntryContext {
          inner,
          outer: scope,
          defining: true,
          regions,
        });
        self.stack[start..].reverse();
      },
      SyntaxKind::Lambda => self.visit_lambda(node, scope, regions),
      SyntaxKind::With => self.visit_with(node, scope, regions),
      _ => self.push_children(node, scope, regions),
    }
  }

  fn push(&mut self, node: Node<'doc, 'src>, scope: ScopeId, regions: Option<u32>) {
    self.stack.push(Task {
      node,
      scope,
      regions,
    });
  }

  fn push_children(&mut self, node: Node<'doc, 'src>, scope: ScopeId, regions: Option<u32>) {
    let start = self.stack.len();
    for child in node.child_nodes() {
      self.push(child, scope, regions);
    }
    // Visit in source order so identifiers come out in preorder.
    self.stack[start..].reverse();
  }

  fn new_scope(
    &mut self,
    parent: Option<ScopeId>,
    kind: ScopeKind,
    node: ElementId,
    range: TextRange,
  ) -> ScopeId {
    let id = ScopeId::from_index(self.map.scopes.len());
    self.map.scopes.push(Scope {
      id,
      parent,
      kind,
      node,
      range,
      names: BTreeMap::new(),
    });
    id
  }

  fn define(
    &mut self,
    scope: ScopeId,
    name: &str,
    kind: DefinitionKind,
    site: DefinitionSite,
  ) -> DefinitionId {
    if let Some(existing) = self.map.scopes[scope.index()].get(name) {
      self.map.definitions[existing.index()].sites.push(site);
      return existing;
    }
    let id = DefinitionId::from_index(self.map.definitions.len());
    self.map.definitions.push(Definition {
      id,
      name: name.into(),
      kind,
      scope,
      sites: vec![site],
    });
    self.map.references_to.push(Vec::new());
    self.map.scopes[scope.index()].names.insert(name.into(), id);
    id
  }

  fn new_region(&mut self, owners: Vec<DefinitionId>, parent: Option<u32>) -> Option<u32> {
    if owners.is_empty() {
      return parent;
    }
    let region = RegionId::from_index(self.map.regions.len());
    self.map.regions.push(Region { owners });
    let link = u32::try_from(self.map.region_links.len()).unwrap_or(u32::MAX);
    self.map.region_links.push(RegionLink { region, parent });
    Some(link)
  }

  // Register all names before visiting values to support mutual recursion.
  fn define_entries(&mut self, node: Node<'doc, 'src>, scope: ScopeId, kind: DefinitionKind) {
    for entry in node.child_nodes() {
      if let Some(binding) = Binding::cast(entry) {
        let Some(path) = binding.path() else {
          continue;
        };
        let mut components = path.components();
        let Some(component) = components.next() else {
          continue;
        };
        let dotted = components.next().is_some();
        let Some(name) = component.static_name() else {
          continue;
        };
        let site = DefinitionSite {
          name_range: component_range(component),
          node:       entry.id(),
          kind:       SiteKind::Binding {
            value: binding.value().map(|value| value.syntax().id()),
            dotted,
          },
        };
        self.define(scope, &name, kind, site);
      } else if let Some(inherit) = Inherit::cast(entry) {
        let source = inherit_source(inherit).map(Node::id);
        for component in inherit.attributes() {
          let Some(name) = component.static_name() else {
            continue;
          };
          let site = DefinitionSite {
            name_range: component_range(component),
            node:       entry.id(),
            kind:       SiteKind::Inherit { source },
          };
          self.define(scope, &name, kind, site);
        }
      }
    }
  }

  // Callers reverse their stack segment to preserve source order.
  fn visit_entries(&mut self, node: Node<'doc, 'src>, context: EntryContext) {
    for child in node.child_nodes() {
      match cast_entry(child) {
        Some(AttributeEntry::Binding(binding)) => {
          self.visit_binding(binding, context);
        },
        Some(AttributeEntry::Inherit(inherit)) => {
          self.visit_inherit(inherit, context);
        },
        // Other children are the `let` body, handled by the caller, or
        // recovered errors.
        None => {
          if child.kind() == SyntaxKind::ErrorNode {
            self.push(child, context.inner, context.regions);
          }
        },
      }
    }
  }

  fn visit_binding(&mut self, binding: Binding<'doc, 'src>, context: EntryContext) {
    let mut owner = None;
    if let Some(path) = binding.path() {
      for (index, component) in path.components().enumerate() {
        match component {
          AttributeComponent::Identifier(_) => {},
          AttributeComponent::String(string) => {
            self.push(string.syntax(), context.inner, context.regions);
          },
          AttributeComponent::Interpolation(interpolation) => {
            self.push(interpolation.syntax(), context.inner, context.regions);
          },
        }
        if index == 0 && context.defining {
          owner = component
            .static_name()
            .and_then(|name| self.map.scopes[context.inner.index()].get(&name));
        }
      }
    }
    if let Some(value) = binding.value() {
      let regions = self.new_region(owner.into_iter().collect(), context.regions);
      self.push(value.syntax(), context.inner, regions);
    }
  }

  fn visit_inherit(&mut self, inherit: Inherit<'doc, 'src>, context: EntryContext) {
    let source = inherit_source(inherit);
    let owners = if context.defining {
      inherit
        .attributes()
        .filter_map(AttributeComponent::static_name)
        .filter_map(|name| self.map.scopes[context.inner.index()].get(&name))
        .collect::<Vec<_>>()
    } else {
      Vec::new()
    };
    if let Some(source) = source {
      let regions = self.new_region(owners, context.regions);
      self.push(source, context.inner, regions);
    }
    for component in inherit.attributes() {
      match component {
        AttributeComponent::Interpolation(interpolation) => {
          // Invalid Nix, but its expression is still worth resolving.
          self.push(interpolation.syntax(), context.outer, context.regions);
        },
        AttributeComponent::Identifier(_) | AttributeComponent::String(_) if source.is_none() => {
          let Some(name) = component.static_name() else {
            continue;
          };
          let owner = if context.defining {
            self.map.scopes[context.inner.index()].get(&name)
          } else {
            None
          };
          let regions = self.new_region(owner.into_iter().collect(), context.regions);
          let element = component_element(component).id();
          self.add_reference(
            &name,
            component_range(component),
            element,
            ReferenceKind::Inherit,
            context.outer,
            regions,
          );
        },
        AttributeComponent::Identifier(_) | AttributeComponent::String(_) => {},
      }
    }
  }

  fn visit_lambda(&mut self, node: Node<'doc, 'src>, scope: ScopeId, regions: Option<u32>) {
    let Some(lambda) = Lambda::cast(node) else {
      return;
    };
    let inner = self.new_scope(
      Some(scope),
      ScopeKind::Lambda,
      node.id(),
      trimmed_range(node),
    );
    if let Some(parameter) = lambda.parameter() {
      let kind = if lambda.at_token().is_some() {
        DefinitionKind::LambdaAlias
      } else {
        DefinitionKind::LambdaParameter
      };
      self.define(inner, parameter.text(), kind, DefinitionSite {
        name_range: parameter.range(),
        node:       node.id(),
        kind:       SiteKind::Parameter,
      });
    }
    let mut defaults = Vec::new();
    if let Some(pattern) = lambda.parameter_pattern() {
      for parameter in pattern.parameters() {
        let Some(name) = parameter.name() else {
          continue;
        };
        let default = parameter.default();
        let definition = self.define(
          inner,
          name.text(),
          DefinitionKind::NamedParameter,
          DefinitionSite {
            name_range: name.range(),
            node:       parameter.syntax().id(),
            kind:       SiteKind::NamedParameter {
              default: default.map(|default| default.syntax().id()),
            },
          },
        );
        if let Some(default) = default {
          defaults.push((default.syntax(), definition));
        }
      }
    }
    let start = self.stack.len();
    for (default, definition) in defaults {
      let regions = self.new_region(vec![definition], regions);
      self.push(default, inner, regions);
    }
    if let Some(body) = lambda.body() {
      self.push(body.syntax(), inner, regions);
    }
    self.stack[start..].reverse();
  }

  fn visit_with(&mut self, node: Node<'doc, 'src>, scope: ScopeId, regions: Option<u32>) {
    let Some(with) = With::cast(node) else {
      return;
    };
    let id = WithId::from_index(self.map.withs.len());
    let body_range = with
      .body()
      .map_or_else(|| trimmed_range(node), |body| trimmed_range(body.syntax()));
    let inner = self.new_scope(Some(scope), ScopeKind::With(id), node.id(), body_range);
    self.map.withs.push(WithScope {
      id,
      node: node.id(),
      scope: inner,
      range: trimmed_range(node),
      namespace: with.scope().map_or_else(
        || trimmed_range(node),
        |scope| trimmed_range(scope.syntax()),
      ),
      references_through: Vec::new(),
    });
    let start = self.stack.len();
    if let Some(namespace) = with.scope() {
      self.push(namespace.syntax(), scope, regions);
    }
    if let Some(body) = with.body() {
      self.push(body.syntax(), inner, regions);
    }
    self.stack[start..].reverse();
  }

  fn add_reference(
    &mut self,
    name: &str,
    range: TextRange,
    element: ElementId,
    kind: ReferenceKind,
    scope: ScopeId,
    regions: Option<u32>,
  ) {
    let resolution = self.map.resolve(scope, name, self.is_global);
    self.map.references.push(Reference {
      id: ReferenceId(0),
      name: name.into(),
      range,
      element,
      kind,
      scope,
      resolution,
      regions,
    });
  }

  fn finish(mut self) -> ScopeMap {
    let map = &mut self.map;
    map
      .references
      .sort_by_key(|reference| (reference.range.start(), reference.range.end()));
    for (index, reference) in map.references.iter_mut().enumerate() {
      let id = ReferenceId::from_index(index);
      reference.id = id;
      match &reference.resolution {
        Resolution::Definition(definition) => {
          map.references_to[definition.index()].push(id);
        },
        Resolution::With(withs) => {
          for with in withs {
            map.withs[with.index()].references_through.push(id);
          }
        },
        Resolution::Global | Resolution::Unresolved => {},
      }
    }
    map.index = Index::build(map);
    self.map
  }
}

impl Index {
  fn build(map: &ScopeMap) -> Self {
    let mut references_by_element = HashMap::new();
    for reference in &map.references {
      references_by_element
        .entry(reference.element.get())
        .or_insert(reference.id);
    }

    let mut sites = map
      .definitions
      .iter()
      .flat_map(|definition| {
        definition
          .sites
          .iter()
          .map(|site| (site.name_range, definition.id))
      })
      .collect::<Vec<_>>();
    sites.sort_unstable_by_key(|(range, id)| (range.start(), range.end(), *id));
    let sites_max_end = sites
      .iter()
      .scan(TextSize::from(0), |max, (range, _)| {
        *max = (*max).max(range.end());
        Some(*max)
      })
      .collect();

    let mut scopes = map.scopes.iter().map(|scope| scope.id).collect::<Vec<_>>();
    scopes.sort_unstable_by_key(|id| {
      let range = map.scopes[id.index()].range;
      (range.start(), std::cmp::Reverse(range.end()), *id)
    });
    let mut scopes_containing = Vec::with_capacity(scopes.len());
    let mut stack: Vec<(usize, TextSize)> = Vec::new();
    for (index, id) in scopes.iter().enumerate() {
      let end = map.scopes[id.index()].range.end();
      while stack.last().is_some_and(|(_, top)| *top < end) {
        stack.pop();
      }
      scopes_containing.push(
        stack
          .last()
          .and_then(|(parent, _)| u32::try_from(*parent).ok()),
      );
      stack.push((index, end));
    }

    let mut scopes_by_node = HashMap::new();
    for scope in &map.scopes {
      scopes_by_node.entry(scope.node.get()).or_insert(scope.id);
    }

    let mut references_by_name = HashMap::<Box<str>, Vec<ReferenceId>>::new();
    for reference in &map.references {
      references_by_name
        .entry(reference.name.clone())
        .or_default()
        .push(reference.id);
    }

    Self {
      references_by_element,
      sites,
      sites_max_end,
      scopes,
      scopes_containing,
      scopes_by_node,
      references_by_name,
    }
  }
}

fn cast_entry<'doc, 'src>(node: Node<'doc, 'src>) -> Option<AttributeEntry<'doc, 'src>> {
  Binding::cast(node)
    .map(AttributeEntry::Binding)
    .or_else(|| Inherit::cast(node).map(AttributeEntry::Inherit))
}
