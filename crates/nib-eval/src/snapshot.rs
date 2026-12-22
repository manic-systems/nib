//! Configuration data shared by the editor and `nib check --eval`.

use std::{
  collections::{BTreeMap, HashMap},
  path::{Path, PathBuf},
  sync::{Arc, mpsc},
};

use nib_analysis::{
  module::Segment,
  types::{
    Evaluation,
    Field,
    FileScopes,
    Inline,
    Lazy,
    ModuleArguments,
    Name,
    Problem,
    Root,
    Scope,
    ScopeId,
    Severity,
    Submodule,
    Type,
  },
};
use nib_config::EvalSection;

use crate::{
  Cache,
  Cancel,
  Discovery,
  EvalError,
  EvalFailure,
  Limits,
  NixCli,
  eval::json_literal,
  query::{
    ConfigurationsQuery,
    DiagnosticsQuery,
    InstancesQuery,
    ModuleArgumentsQuery,
    ModuleGraphQuery,
    OptionTreeQuery,
    PackageNamesQuery,
    diagnostics::{Check, Diagnostics, mentioned},
    graph::ModuleGraph,
    options::{OptionInfo, OptionTree, Status, TypeShape, is_placeholder},
    packages::PackageNames,
  },
  session::{Batch, Cached, Event, Part, Query, Session},
  target::{Instance, TARGET_NIX, Target, host_name},
  workspace::{Workspace, WorkspaceKind},
};

/// Opens a workspace session and returns its event receiver.
///
/// Plain workspaces use the discovered lookup path.
///
/// # Errors
///
/// Fails if the configured binary cannot be resolved.
///
/// # Panics
///
/// Panics if the session worker cannot start.
pub fn open(
  root: &Path,
  section: &EvalSection,
  inputs: Option<&Discovery>,
  cache: Option<Cache>,
) -> Result<(Session, mpsc::Receiver<Event>), EvalError> {
  let light = Limits::from_config(section);
  let backend = NixCli::new(&section.binary, light)?;
  let workspace = Workspace::open(
    root,
    section,
    inputs.map_or(&[], |d| d.lookup_path.as_slice()),
    inputs.and_then(|d| d.flake.as_ref()),
  );
  Ok(Session::new(
    backend,
    workspace,
    cache,
    light,
    Limits::heavy(section),
  ))
}

/// Selects a configuration using [`crate::target::choose`].
///
/// Returns `None` when nothing matches.
///
/// # Errors
///
/// Fails if listing configurations fails or is cancelled.
pub fn target(
  session: &Session,
  section: &EvalSection,
  cancel: &Cancel,
) -> Result<Option<Target>, EvalError> {
  let query = ConfigurationsQuery {
    configured: section.configuration.clone(),
    host:       host_name(),
    user:       std::env::var("USER").ok(),
  };
  let found = session.run(query, cancel)?;
  Ok(
    found
      .chosen()
      .cloned()
      .map(|configuration| Target::new(session.workspace(), configuration)),
  )
}

/// The answers about one configuration, each fresh or stale, or missing.
#[derive(Clone, Debug, Default)]
pub struct Answers {
  pub graph:       Option<Cached<ModuleGraph>>,
  /// The names passed to modules.
  pub arguments:   Option<Cached<ModuleArguments>>,
  pub packages:    Option<Cached<PackageNames>>,
  pub options:     Option<Cached<OptionTree>>,
  /// What a rebuild reports.
  pub diagnostics: Option<Cached<Diagnostics>>,
  /// The configurations of other module systems inside this one.
  pub instances:   Option<Cached<Vec<Instance>>>,
  /// The answers about each of [`Answers::instances`].
  pub nested:      Vec<Self>,
}

impl Answers {
  fn collect(session: &Session, target: &Target, stale: bool) -> Self {
    fn get<Q: Query>(session: &Session, query: &Q, stale: bool) -> Option<Cached<Q::Output>> {
      session.cached(query).filter(|answer| stale || answer.fresh)
    }
    let instances = get(session, &InstancesQuery::from(target.clone()), stale);
    Self {
      graph: get(session, &ModuleGraphQuery::from(target.clone()), stale),
      arguments: get(session, &ModuleArgumentsQuery::from(target.clone()), stale),
      packages: get(session, &PackageNamesQuery::from(target.clone()), stale),
      options: get(session, &OptionTreeQuery::from(target.clone()), stale),
      diagnostics: get(
        session,
        &DiagnosticsQuery {
          target: target.clone(),
        },
        stale,
      ),
      nested: instances
        .iter()
        .flat_map(|instances| instances.value.iter())
        .map(|instance| Self::collect(session, &target.nested(instance), stale))
        .collect(),
      instances,
    }
  }
}

/// What each query of a [`batch`] asks for, in order. The instances come last,
/// since finding them evaluates the values of options.
const FEEDS: &[&str] = &[
  ModuleGraphQuery::KIND,
  ModuleArgumentsQuery::KIND,
  PackageNamesQuery::KIND,
  OptionTreeQuery::KIND,
  InstancesQuery::KIND,
];

/// Whether a refresh of this query kind can change [`Answers`].
#[must_use]
pub fn feeds(kind: &str) -> bool {
  kind == DiagnosticsQuery::KIND || FEEDS.contains(&kind)
}

// The queries about `target`, which `selector` selects from the expression
// their batch is about.
fn parts(session: &Session, target: &Target, selector: &str) -> Vec<(String, Box<dyn Part>)> {
  let mut options = OptionTreeQuery::from(target.clone());
  // The exclusions of the last tree spare the retries they cost.
  if let Some(stale) = session.cached(&options) {
    options.excluded.clone_from(&stale.value.excluded);
  }
  let parts: [Box<dyn Part>; 5] = [
    Box::new(ModuleGraphQuery::from(target.clone())),
    Box::new(ModuleArgumentsQuery::from(target.clone())),
    Box::new(PackageNamesQuery::from(target.clone())),
    Box::new(options),
    Box::new(InstancesQuery::from(target.clone())),
  ];
  parts.map(|part| (selector.to_owned(), part)).into()
}

fn batch(session: &Session, target: &Target) -> Batch {
  Batch::new(
    target.id(),
    target.expression.clone(),
    parts(session, target, "target"),
  )
}

// Builds batched queries for all nested configurations under `target`
// (evaluating `target` once); returns `None` until a fresh instance list is
// available.
fn nested_batch(session: &Session, target: &Target) -> Option<(Batch, Vec<Target>)> {
  let instances = session
    .cached(&InstancesQuery::from(target.clone()))
    .filter(|instances| instances.fresh && !instances.value.is_empty())?
    .value;
  let targets = instances
    .iter()
    .map(|instance| target.nested(instance))
    .collect::<Vec<_>>();
  let parts = targets
    .iter()
    .enumerate()
    .flat_map(|(index, nested)| {
      parts(
        session,
        nested,
        &format!("(builtins.elemAt target {index})"),
      )
    })
    .collect();
  let expression = format!(
    "let parent = {}; in builtins.map (instance: ({TARGET_NIX}).child parent instance) {}",
    target.expression,
    json_literal(&instances),
  );
  let batch = Batch::new(format!("nested in {}", target.id()), expression, parts);
  Some((batch, targets))
}

/// Returns the answers stored for `target`, without evaluating.
#[must_use]
pub fn cached(session: &Session, target: &Target) -> Answers {
  Answers::collect(session, target, true)
}

/// Queues stale or missing answers, including diagnostics only for `rebuild`.
///
/// Nested configurations are queued once the instance list finishes
/// ([`refresh_found`]).
pub fn refresh(session: &Session, target: &Target, rebuild: bool) {
  session.refresh_batch(batch(session, target));
  refresh_nested(session, target);
  if rebuild {
    session.refresh(DiagnosticsQuery {
      target: target.clone(),
    });
  }
}

fn refresh_nested(session: &Session, target: &Target) {
  if let Some((batch, targets)) = nested_batch(session, target) {
    session.refresh_batch(batch);
    for nested in &targets {
      refresh_nested(session, nested);
    }
  }
}

/// Whether `event` can be about `target` or a configuration nested in it.
#[must_use]
pub fn concerns(target: &Target, event: &Event) -> bool {
  event
    .identity
    .strip_prefix(&target.id())
    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Continues [`refresh`] for `target` after `event` completes, queueing nested
/// configurations once their instances are discovered.
pub fn refresh_found(session: &Session, target: &Target, event: &Event) {
  if event.kind != InstancesQuery::KIND || event.error.is_some() {
    return;
  }
  if event.identity == target.id() {
    refresh_nested(session, target);
    return;
  }
  let instances = session.cached(&InstancesQuery::from(target.clone()));
  for instance in instances.iter().flat_map(|instances| &*instances.value) {
    refresh_found(session, &target.nested(instance), event);
  }
}

/// Collects answers other than rebuild diagnostics and reports each failure.
#[must_use]
pub fn run(session: &Session, target: &Target) -> (Answers, Vec<String>) {
  fn nested(session: &Session, target: &Target, failed: &mut Vec<Event>) {
    if let Some((batch, targets)) = nested_batch(session, target) {
      failed.extend(session.run_batch(batch));
      for target in &targets {
        nested(session, target, failed);
      }
    }
  }
  let mut failed = session.run_batch(batch(session, target));
  nested(session, target, &mut failed);
  let errors = failed
    .iter()
    .map(|event| {
      let what = event.kind;
      let error = event.error.as_deref().unwrap_or_default();
      if event.identity == target.id() {
        format!("{what}: {error}")
      } else {
        format!("{what} of {}: {error}", event.identity)
      }
    })
    .collect();
  (Answers::collect(session, target, false), errors)
}

#[derive(Debug, Default)]
struct Node {
  // Index into the option tree.
  option:   Option<usize>,
  children: BTreeMap<String, Self>,
}

impl Node {
  fn child(&self, segment: &str) -> Option<&Self> {
    self
      .children
      .get(segment)
      .or_else(|| self.placeholder().map(|(_, child)| child))
  }

  fn placeholder(&self) -> Option<(&String, &Self)> {
    self.children.iter().find(|(name, _)| is_placeholder(name))
  }

  fn names(&self) -> impl Iterator<Item = &String> {
    self.children.keys().filter(|name| !is_placeholder(name))
  }
}

enum Step<'a> {
  // With the type of the value there, when an option declares it.
  Node(&'a Node, Option<&'a TypeShape>),
  // The remaining path is inside a value whose attributes are unchecked.
  Unchecked,
  Missing,
}

// A refresh can change freshness independently of the actual data.
fn unchanged<T: PartialEq>(old: Option<&Cached<T>>, new: Option<&Cached<T>>) -> bool {
  match (old, new) {
    (Some(a), Some(b)) => Arc::ptr_eq(&a.value, &b.value) || a.value == b.value,
    (None, None) => true,
    _ => false,
  }
}

// One configuration, or one nested in it.
#[derive(Clone, Default)]
struct View {
  id:        ScopeId,
  // Those around it, the innermost last.
  parents:   Vec<ScopeId>,
  // The nested configurations leading to it.
  instances: Vec<Instance>,
  answers:   Answers,
  options:   Arc<Node>,
  packages:  Option<Type>,
}

/// The evaluation of one configuration and those nested in it.
#[derive(Clone)]
pub struct EvalSnapshot {
  // Unique label distinguishing this configuration from others in the same
  // workspace.
  name:     String,
  // Whether it is the flake's own modules, which are no guess for others.
  own:      bool,
  // Root scope first, followed by nested child scopes in parent-before-child
  // order.
  views:    Vec<View>,
  problems: Arc<HashMap<PathBuf, Vec<Problem>>>,
}

// The scope of the configuration `name` of the workspace `root`.
fn scope_id(root: &Path, name: &str) -> ScopeId {
  let mut key = root.as_os_str().as_encoded_bytes().to_vec();
  if !name.is_empty() {
    key.push(0);
    key.extend(name.as_bytes());
  }
  ScopeId(nib_analysis::types::source_hash(&key))
}

impl EvalSnapshot {
  /// Builds an evaluation from partial answers, using `entry` for unplaced
  /// reports.
  #[must_use]
  pub fn new(
    name: impl Into<String>,
    own: bool,
    answers: Answers,
    root: &Path,
    entry: &Path,
  ) -> Self {
    let mut evaluation = Self {
      name: name.into(),
      own,
      views: vec![View::default()],
      problems: Arc::default(),
    };
    evaluation.update(answers, root, entry);
    evaluation
  }

  /// Refreshes the same workspace and entry, retaining indexes and types
  /// for answers that did not change.
  ///
  /// `root` is the workspace.
  pub fn update(&mut self, answers: Answers, root: &Path, entry: &Path) {
    let previous = self
      .root()
      .answers
      .diagnostics
      .as_ref()
      .filter(|cached| cached.fresh);
    let current = answers.diagnostics.as_ref().filter(|cached| cached.fresh);
    if !unchanged(previous, current) {
      self.problems = Arc::new(current.map_or_else(HashMap::new, |diagnostics| {
        place(&diagnostics.value, root, entry)
      }));
    }
    let id = scope_id(root, &self.name);
    let mut old = std::mem::take(&mut self.views);
    flatten(answers, id, &[], &[], &mut old, &mut self.views);
  }

  fn root(&self) -> &View {
    &self.views[0]
  }

  fn view(&self, id: u64) -> Option<&View> {
    self.views.iter().find(|view| view.id.0 == id)
  }

  fn scope_view(&self, root: Root) -> Option<&View> {
    match root {
      Root::Options(id) | Root::Packages(id) => self.view(id.0),
    }
  }

  /// Returns the answers about the configuration itself.
  #[must_use]
  pub fn answers(&self) -> &Answers {
    &self.root().answers
  }

  /// Returns the scopes of this evaluation with the nested configurations that
  /// lead to each, the configuration itself first.
  pub fn scopes(&self) -> impl Iterator<Item = (ScopeId, &[Instance])> {
    self
      .views
      .iter()
      .map(|view| (view.id, view.instances.as_slice()))
  }

  /// Whether `root` is one of this evaluation.
  #[must_use]
  pub fn has(&self, root: Root) -> bool {
    self.scope_view(root).is_some()
  }

  /// Returns the nested configurations that lead to `root`, outermost first.
  #[must_use]
  pub fn instances(&self, root: Root) -> &[Instance] {
    self
      .scope_view(root)
      .map_or(&[], |view| view.instances.as_slice())
  }

  /// Returns the option at `path` below `root`, placeholders matching any
  /// name.
  #[must_use]
  pub fn option(&self, root: Root, path: &[String]) -> Option<&OptionInfo> {
    let Root::Options(id) = root else {
      return None;
    };
    self.view(id.0)?.option(path)
  }

  // Nested scopes without their own `pkgs` inherit the enclosing
  // configuration's package set.
  fn package_set_of(&self, view: &View) -> ScopeId {
    let empty = |id: &ScopeId| {
      self
        .view(id.0)
        .and_then(|view| view.answers.packages.as_ref())
        .is_some_and(|packages| packages.value.names.is_empty())
    };
    std::iter::once(&view.id)
      .chain(view.parents.iter().rev())
      .find(|id| !empty(id))
      .copied()
      .unwrap_or_else(|| self.root().id)
  }
}

// Lists `answers` and those nested in them, reusing the indexes of `old`.
fn flatten(
  mut answers: Answers,
  id: ScopeId,
  parents: &[ScopeId],
  instances: &[Instance],
  old: &mut Vec<View>,
  views: &mut Vec<View>,
) {
  let found = answers.instances.clone();
  let nested = std::mem::take(&mut answers.nested);
  let previous = old
    .iter()
    .position(|view| view.id == id)
    .map(|index| old.swap_remove(index));
  let mut view = previous.unwrap_or_default();
  view.id = id;
  view.parents = parents.to_vec();
  view.instances = instances.to_vec();
  view.update(answers);
  views.push(view);
  let parents = [parents, &[id]].concat();
  for (instance, answers) in found
    .iter()
    .flat_map(|instances| &*instances.value)
    .zip(nested)
  {
    let key = format!("{}\0{}", id.0, instance.path().join("\0"));
    let instances = [instances, std::slice::from_ref(instance)].concat();
    flatten(
      answers,
      ScopeId(nib_analysis::types::source_hash(key.as_bytes())),
      &parents,
      &instances,
      old,
      views,
    );
  }
}

impl View {
  fn update(&mut self, answers: Answers) {
    if !unchanged(self.answers.options.as_ref(), answers.options.as_ref()) {
      let mut root = Node::default();
      if let Some(tree) = &answers.options {
        for (i, option) in tree.value.options.iter().enumerate() {
          let mut node = &mut root;
          for segment in &option.path {
            node = node.children.entry(segment.clone()).or_default();
          }
          node.option = Some(i);
        }
      }
      self.options = Arc::new(root);
    }
    if !unchanged(self.answers.packages.as_ref(), answers.packages.as_ref()) {
      self.packages = package_set(&answers).map(|packages| {
        Type::attrs(
          packages.value.names.iter().map(|package| {
            let lazy = Lazy::Eval(Root::Packages(self.id), Arc::from([package.name.clone()]));
            (package.name.clone(), Field::of(lazy))
          }),
          true,
        )
      });
    }
    self.answers = answers;
  }

  fn option(&self, path: &[String]) -> Option<&OptionInfo> {
    match self.find(path) {
      Step::Node(node, _) => self.info(node.option?),
      Step::Unchecked | Step::Missing => None,
    }
  }

  fn info(&self, index: usize) -> Option<&OptionInfo> {
    self.answers.options.as_ref()?.value.options.get(index)
  }

  // Whether `file` contains inline modules belonging to this nested scope under
  // its parent.
  fn is_inline(&self, test: impl Fn(&ModuleGraph) -> bool) -> bool {
    !self.instances.is_empty() && self.graph().is_some_and(test)
  }

  fn graph(&self) -> Option<&ModuleGraph> {
    self.answers.graph.as_ref().map(|graph| &*graph.value)
  }

  fn find(&self, path: &[String]) -> Step<'_> {
    let mut node = &*self.options;
    let mut shape = None;
    let mut open = false;
    // The options of an instance of another module system can differ from the
    // template's, by what its own modules declare.
    let mut foreign = false;
    for segment in path {
      if let Some(info) = node.option.and_then(|index| self.info(index)) {
        if node.children.is_empty()
          || info.truncated
          || info.incomplete
          || info.status != Status::Current
        {
          return Step::Unchecked;
        }
        open = any_submodule(&info.shape, |freeform, _| freeform);
        foreign |= any_submodule(&info.shape, |_, class| class);
      }
      match node.child(segment) {
        Some(child) => node = child,
        None if open || foreign => return Step::Unchecked,
        None => return Step::Missing,
      }
      shape = self.shape(node, shape);
    }
    Step::Node(node, shape)
  }

  // The type of the value at `node`, directly below a value of type `parent`.
  fn shape<'a>(&'a self, node: &Node, parent: Option<&'a TypeShape>) -> Option<&'a TypeShape> {
    if let Some(info) = node.option.and_then(|index| self.info(index)) {
      return Some(&info.shape);
    }
    match value_shape(parent?) {
      TypeShape::ListOf { element } | TypeShape::AttrsOf { element } => Some(element),
      _ => None,
    }
  }

  fn config_type(&self, path: &[String]) -> Option<Type> {
    let Step::Node(node, _) = self.find(path) else {
      return None;
    };
    let Some(info) = node.option.and_then(|index| self.info(index)) else {
      return Some(self.set_type(path, node));
    };
    Some(self.value_type(path, node, &info.shape))
  }

  fn set_type(&self, path: &[String], node: &Node) -> Type {
    let fields = node.names().map(|name| {
      let child = node.children.get(name);
      let mut field = Field::of(Lazy::Eval(
        Root::Options(self.id),
        path.iter().chain([name]).cloned().collect(),
      ));
      field.doc = child
        .and_then(|child| self.info(child.option?))
        .map(|info| nib_analysis::types::Doc::Text(option_doc(info).into()));
      (name.clone(), field)
    });
    // Open, so that a stale tree never makes a set look closed.
    Type::attrs(fields, true)
  }

  fn value_type(&self, path: &[String], node: &Node, shape: &TypeShape) -> Type {
    // The values of a list or set are described below its placeholder,
    // nested again for a list or set of them.
    let element_type = |element: &TypeShape| {
      node.placeholder().map_or_else(
        || self.value_type(path, node, element),
        |(placeholder, child)| {
          let mut inner = path.to_vec();
          inner.push(placeholder.clone());
          self.value_type(&inner, child, element)
        },
      )
    };
    match shape {
      TypeShape::Bool => Type::Bool,
      TypeShape::Int => Type::Int,
      TypeShape::Float => Type::number(),
      TypeShape::String => Type::String,
      TypeShape::Path => Type::union([Type::Path, Type::String]),
      TypeShape::Package => Type::any_attrs(),
      TypeShape::Enum { values } => {
        Type::union(values.iter().map(|value| {
          match value {
            serde_json::Value::String(_) => Type::String,
            serde_json::Value::Bool(_) => Type::Bool,
            serde_json::Value::Number(number) if number.is_f64() => Type::Float,
            serde_json::Value::Number(_) => Type::Int,
            serde_json::Value::Null => Type::Null,
            _ => Type::Unknown,
          }
        }))
      },
      TypeShape::ListOf { element } => Type::List(Arc::new(element_type(element))),
      TypeShape::AttrsOf { element } => {
        Type::Attrs(Arc::new(nib_analysis::types::Attrs {
          fields: BTreeMap::new(),
          rest:   nib_analysis::types::Rest::Values(element_type(element)),
        }))
      },
      TypeShape::NullOr { element } => {
        Type::union([Type::Null, self.value_type(path, node, element)])
      },
      TypeShape::Either { alternatives } => {
        Type::union(
          alternatives
            .iter()
            .map(|alternative| self.value_type(path, node, alternative)),
        )
      },
      TypeShape::Submodule { .. } => self.set_type(path, node),
      TypeShape::Function | TypeShape::Anything | TypeShape::Unknown { .. } => Type::Unknown,
    }
  }

  fn packages_type(&self, path: &[String]) -> Option<Type> {
    let packages = self.packages.as_ref()?;
    match path {
      [] => Some(packages.clone()),
      [name] => self.package(name).is_some().then(Type::any_attrs),
      _ => None,
    }
  }

  fn package(&self, name: &str) -> Option<&crate::query::packages::PackageName> {
    let packages = &package_set(&self.answers)?.value.names;
    let index = packages
      .binary_search_by(|package| package.name.as_str().cmp(name))
      .ok()?;
    packages.get(index)
  }

  fn option_name(&self, path: &[String]) -> Option<Name> {
    let tree = self.answers.options.as_ref()?;
    let node = match self.find(path) {
      Step::Node(node, _) => node,
      Step::Unchecked => return Some(Name::Unchecked),
      Step::Missing => return tree.fresh.then_some(Name::Missing),
    };
    let Some(info) = node.option.and_then(|index| self.info(index)) else {
      return Some(Name::Namespace);
    };
    let (renamed_to, removed) = match &info.status {
      Status::Current => (None, None),
      Status::Renamed { to } => (Some(to.clone()), None),
      Status::Removed { message } => (None, Some(message.clone())),
    };
    Some(Name::Option {
      renamed_to,
      removed,
    })
  }

  fn resolve(&self, path: &[Segment]) -> Option<Arc<[String]>> {
    let mut node = Some(&*self.options);
    let mut shape = None;
    let mut resolved = Vec::with_capacity(path.len());
    for segment in path {
      let name = match segment {
        Segment::Name(name) => name,
        // Other types than lists also use `*`, as `attrListOf` does for its
        // pairs of a name and a value.
        Segment::Item
          if shape.is_some_and(|shape| !matches!(value_shape(shape), TypeShape::ListOf { .. })) =>
        {
          return None;
        },
        Segment::Dynamic(_) | Segment::Item => node?.placeholder()?.0,
      };
      resolved.push(name.clone());
      node = node.and_then(|node| node.child(name));
      shape = node.and_then(|node| self.shape(node, shape));
    }
    Some(resolved.into())
  }

  fn package_name(&self, path: &[String]) -> Option<Name> {
    let packages = package_set(&self.answers)?;
    match path {
      [] => Some(Name::Namespace),
      [name] => {
        self.package(name).map_or_else(
          || packages.fresh.then_some(Name::Missing),
          |package| {
            Some(Name::Package {
              alias:    package.alias == Some(true),
              alias_of: if packages.fresh {
                package.alias_of.clone()
              } else {
                None
              },
            })
          },
        )
      },
      _ => Some(Name::Unchecked),
    }
  }

  fn arguments(&self) -> Option<ModuleArguments> {
    Some(self.answers.arguments.as_ref()?.value.as_ref().clone())
  }
}

/// Everything evaluated in a workspace.
#[derive(Clone, Default)]
pub struct WorkspaceEvaluation {
  /// The canonical root of the workspace.
  pub root:    PathBuf,
  /// The configurations, of which the first is assumed for files that are in
  /// none, but for the flake's own modules.
  pub targets: Vec<Arc<EvalSnapshot>>,
}

impl WorkspaceEvaluation {
  /// Whether `root` is part of it.
  #[must_use]
  pub fn has(&self, root: Root) -> bool {
    self.of(root).is_some()
  }

  fn of(&self, root: Root) -> Option<&EvalSnapshot> {
    self
      .targets
      .iter()
      .find(|target| target.has(root))
      .map(|target| &**target)
  }
}

impl Evaluation for WorkspaceEvaluation {
  fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    self.of(root)?.type_at(root, path)
  }

  fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    self.of(root)?.name(root, path)
  }

  fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    self.of(root)?.names(root, path)
  }

  fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    self.of(root)?.submodule(root, path)
  }

  fn resolve(&self, scope: ScopeId, path: &[Segment]) -> Option<Arc<[String]>> {
    self.of(Root::Options(scope))?.resolve(scope, path)
  }

  fn scope(&self, id: ScopeId) -> Option<Scope> {
    self.of(Root::Options(id))?.scope(id)
  }

  fn file_scopes(&self, file: &Path) -> FileScopes {
    self
      .targets
      .first()
      .map_or_else(FileScopes::default, |target| target.file_scopes(file))
  }

  fn packages(&self, file: &Path) -> Option<ScopeId> {
    let with_packages = |target: &&Arc<EvalSnapshot>| package_set(&target.root().answers).is_some();
    let target = self
      .targets
      .iter()
      .find(|target| !target.own)
      .or_else(|| self.targets.iter().find(with_packages))
      .or_else(|| self.targets.first())?;
    target.packages(file)
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    let mut problems = Vec::new();
    for problem in self.targets.iter().flat_map(|target| target.problems(file)) {
      // Configurations that share a module report the same about it.
      if !problems.contains(&problem) {
        problems.push(problem);
      }
    }
    problems
  }
}

impl EvalSnapshot {
  /// Returns the type of the value at `path` below `root`.
  #[must_use]
  pub fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    let view = self.scope_view(root)?;
    match root {
      Root::Options(_) => view.config_type(path),
      Root::Packages(_) => view.packages_type(path),
    }
  }

  /// Looks up a name below `root`.
  #[must_use]
  pub fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    let view = self.scope_view(root)?;
    match root {
      Root::Options(_) => view.option_name(path),
      Root::Packages(_) => view.package_name(path),
    }
  }

  /// Returns direct child names below `path`.
  #[must_use]
  pub fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    let view = self.scope_view(root)?;
    if !matches!(root, Root::Options(_)) {
      if !path.is_empty() {
        return None;
      }
      let Type::Attrs(attrs) = view.packages.as_ref()? else {
        return None;
      };
      return Some(attrs.fields.keys().cloned().collect::<Vec<_>>().into());
    }
    match view.find(path) {
      Step::Node(node, _) => Some(node.names().cloned().collect()),
      Step::Unchecked | Step::Missing => None,
    }
  }

  /// Returns the submodule the value at `path` below `root` is.
  #[must_use]
  pub fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    let Root::Options(id) = root else {
      return None;
    };
    let Step::Node(_, Some(shape)) = self.view(id.0)?.find(path) else {
      return None;
    };
    match value_shape(shape) {
      TypeShape::Submodule { shorthand_only, .. } => {
        Some(Submodule {
          shorthand_only: *shorthand_only,
        })
      },
      _ => None,
    }
  }

  /// Returns the option path of `scope` that `path` stands for.
  #[must_use]
  pub fn resolve(&self, scope: ScopeId, path: &[Segment]) -> Option<Arc<[String]>> {
    self.view(scope.0)?.resolve(path)
  }

  /// Returns the scope `id` identifies.
  #[must_use]
  pub fn scope(&self, id: ScopeId) -> Option<Scope> {
    let view = self.view(id.0)?;
    let arguments = view.arguments();
    let mut args = BTreeMap::from([
      ("config".to_owned(), Root::Options(id)),
      ("pkgs".to_owned(), Root::Packages(self.package_set_of(view))),
    ]);
    if let (Some(parent), Some(arguments)) = (view.parents.last(), &arguments) {
      let passed = |name: &str| {
        arguments
          .args
          .iter()
          .chain(&*arguments.special)
          .any(|known| known == name)
      };
      args.extend(
        arguments
          .parent_args
          .iter()
          .filter(|name| passed(name))
          .map(|name| (name.clone(), Root::Options(*parent))),
      );
    }
    Some(Scope { args, arguments })
  }

  /// Returns the scopes `file` has modules of.
  #[must_use]
  pub fn file_scopes(&self, file: &Path) -> FileScopes {
    let scopes_of = |file: &Path| {
      let modules = self
        .views
        .iter()
        .filter(|view| view.graph().is_some_and(|graph| graph.has_file(file)))
        .map(|view| view.id)
        .collect::<Arc<[_]>>();
      let inline = self
        .views
        .iter()
        .filter(|view| view.is_inline(|graph| graph.has_inline(file)))
        .filter_map(|view| {
          let instance = view.instances.last()?;
          Some(Inline {
            scope:  view.id,
            parent: *view.parents.last()?,
            path:   instance
              .place
              .iter()
              .map(|name| name.clone().map_or(Segment::Item, Segment::Name))
              .collect(),
          })
        })
        .collect::<Arc<[_]>>();
      (!modules.is_empty() || !inline.is_empty()).then_some((modules, inline))
    };
    let (modules, inline) = same_file(file, scopes_of).unwrap_or_default();
    let available = matches!(self.root().graph(), Some(ModuleGraph::Available { .. }));
    let inline_root = same_file(file, |file| {
      self
        .root()
        .graph()
        .is_some_and(|graph| graph.has_inline(file))
        .then_some(())
    })
    .is_some();
    let member = if !modules.is_empty() {
      Some(true)
    } else if !inline.is_empty() || inline_root {
      None
    } else if available {
      Some(false)
    } else {
      None
    };
    FileScopes {
      modules,
      inline,
      member,
      ambient: (!self.own).then_some(self.root().id),
    }
  }

  /// Returns the package set to assume for `pkgs`.
  #[must_use]
  pub fn packages(&self, _file: &Path) -> Option<ScopeId> {
    let view = self
      .views
      .iter()
      .find(|view| package_set(&view.answers).is_some())
      .unwrap_or_else(|| self.root());
    Some(view.id)
  }

  /// Returns what the last evaluation reported in `file`.
  #[must_use]
  pub fn problems(&self, file: &Path) -> Vec<Problem> {
    same_file(file, |file| self.problems.get(file).cloned()).unwrap_or_default()
  }
}

// A target without `pkgs` has an empty list, which says nothing about names.
fn package_set(answers: &Answers) -> Option<&Cached<PackageNames>> {
  answers
    .packages
    .as_ref()
    .filter(|packages| !packages.value.names.is_empty())
}

// Editors may open a symlink while Nix reports the canonical path.
fn same_file<T>(file: &Path, find: impl Fn(&Path) -> Option<T>) -> Option<T> {
  find(file).or_else(|| find(&file.canonicalize().ok()?))
}

// Applies `test` to whether each submodule a value can hold is freeform and
// has a class.
fn any_submodule(shape: &TypeShape, test: fn(bool, bool) -> bool) -> bool {
  match shape {
    TypeShape::Submodule {
      freeform, class, ..
    } => test(*freeform, class.is_some()),
    TypeShape::AttrsOf { element }
    | TypeShape::ListOf { element }
    | TypeShape::NullOr { element } => any_submodule(element, test),
    TypeShape::Either { alternatives } => {
      alternatives
        .iter()
        .any(|alternative| any_submodule(alternative, test))
    },
    _ => false,
  }
}

fn value_shape(shape: &TypeShape) -> &TypeShape {
  match shape {
    TypeShape::NullOr { element } => value_shape(element),
    _ => shape,
  }
}

/// Describes an option in Markdown.
#[must_use]
pub fn option_doc(info: &OptionInfo) -> String {
  let mut parts = vec![format!("option `{}`", info.name())];
  if let Some(type_name) = &info.type_name {
    parts.push(format!("option type: {type_name}"));
  }
  match &info.status {
    Status::Current => {},
    Status::Renamed { to } => parts.push(format!("renamed to `{to}`")),
    Status::Removed { message } => parts.push(format!("removed: {message}")),
  }
  if let Some(description) = &info.description {
    parts.push(description.trim().to_owned());
  }
  for declaration in &info.declarations {
    let file = declaration.file.display();
    parts.push(declaration.line.map_or_else(
      || format!("declared in `{file}`"),
      |line| format!("declared in `{file}:{line}`"),
    ));
  }
  parts.join("\n\n")
}

/// Returns the fallback diagnostic location, `flake.nix` or the configured
/// file.
#[must_use]
pub fn entry_file(workspace: &Workspace, target: &Target) -> PathBuf {
  match &workspace.kind {
    WorkspaceKind::Flake(_) => workspace.root.join("flake.nix"),
    WorkspaceKind::Plain => {
      let file = workspace.root.join(&target.configuration.name);
      if file.is_file() {
        file
      } else {
        workspace.root.join("default.nix")
      }
    },
  }
}

fn place(diagnostics: &Diagnostics, root: &Path, entry: &Path) -> HashMap<PathBuf, Vec<Problem>> {
  let mut placed: HashMap<PathBuf, Vec<Problem>> = HashMap::new();
  let mut add = |files: Vec<PathBuf>, problem: Problem| {
    let files = if files.is_empty() {
      vec![entry.to_owned()]
    } else {
      files
    };
    for file in files {
      placed.entry(file).or_default().push(problem.clone());
    }
  };
  for failure in diagnostics.failures() {
    let (files, position) = failure_place(failure, root);
    // A syntax error in the workspace is the `syntax` rule's, which reads
    // the text as it is now rather than as it was saved.
    if position.is_some() && failure.message.starts_with("syntax error") {
      continue;
    }
    let source = position.and_then(|_| diagnostics.sources.get(files.first()?).copied());
    add(files, Problem {
      severity: Severity::Error,
      message: failure.message.clone(),
      position,
      source,
    });
  }
  let checks = diagnostics
    .assertions
    .iter()
    .map(|check| (check, Severity::Error))
    .chain(
      diagnostics
        .warnings
        .iter()
        .map(|check| (check, Severity::Warning)),
    );
  for (check, severity) in checks {
    add(check_files(check, root), Problem {
      severity,
      message: check.message.trim().to_owned(),
      position: None,
      source: None,
    });
  }
  placed
}

// Prefer the innermost workspace position over files named in the message.
fn failure_place(failure: &EvalFailure, root: &Path) -> (Vec<PathBuf>, Option<(u32, u32)>) {
  let inside = failure
    .position
    .iter()
    .chain(
      failure
        .trace
        .iter()
        .filter_map(|frame| frame.position.as_ref()),
    )
    .find(|position| position.file.starts_with(root));
  if let Some(position) = inside {
    return (
      vec![position.file.clone()],
      Some((position.line, position.column)),
    );
  }
  (mentioned(&failure.message, root), None)
}

// A defining module in the workspace takes priority over mentioned files.
fn check_files(check: &Check, root: &Path) -> Vec<PathBuf> {
  match &check.file {
    Some(file) if file.starts_with(root) => vec![file.clone()],
    _ => check.mentioned.clone(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::query::diagnostics::Toplevel;

  fn sample_diagnostics(file: &Path) -> Arc<Diagnostics> {
    Arc::new(Diagnostics {
      assertions: vec![Check {
        message:   "assertion failed".to_owned(),
        file:      Some(file.to_owned()),
        mentioned: Vec::new(),
      }],
      warnings:   vec![Check {
        message:   "deprecated option".to_owned(),
        file:      Some(file.to_owned()),
        mentioned: Vec::new(),
      }],
      checks:     None,
      toplevel:   Toplevel::Skipped,
      sources:    BTreeMap::new(),
    })
  }

  #[test]
  fn stale_diagnostics_are_withheld() {
    let root = PathBuf::from("/workspace");
    let entry = root.join("flake.nix");
    let module = root.join("configuration.nix");
    let value = sample_diagnostics(&module);

    let stale = Answers {
      diagnostics: Some(Cached {
        value: Arc::clone(&value),
        fresh: false,
      }),
      ..Answers::default()
    };
    let fresh = Answers {
      diagnostics: Some(Cached {
        value: Arc::clone(&value),
        fresh: true,
      }),
      ..Answers::default()
    };

    // Starting from a stale cache entry must not report problems.
    let mut evaluation = EvalSnapshot::new("test", false, stale.clone(), &root, &entry);
    assert_eq!(evaluation.problems(&module), Vec::new());

    // Becoming fresh with the same `Arc<Diagnostics>` populates problems.
    evaluation.update(fresh.clone(), &root, &entry);
    assert_eq!(evaluation.problems(&module).len(), 2);

    // Becoming stale with the same `Arc<Diagnostics>` clears problems.
    evaluation.update(stale, &root, &entry);
    assert_eq!(evaluation.problems(&module), Vec::new());

    // Becoming fresh again restores problems.
    evaluation.update(fresh, &root, &entry);
    assert_eq!(evaluation.problems(&module).len(), 2);
  }
}
