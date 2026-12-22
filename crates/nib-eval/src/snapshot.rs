//! Configuration data shared by the editor and `nib check --eval`.

use std::{
  collections::{BTreeMap, HashMap},
  path::{Path, PathBuf},
  sync::{Arc, Mutex, mpsc},
};

use nib_analysis::{
  module::Segment,
  types::{
    Evaluation,
    Field,
    Lazy,
    ModuleArguments,
    Name,
    Problem,
    Root,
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
  lock,
  query::{
    ConfigurationsQuery,
    DiagnosticsQuery,
    ModuleArgumentsQuery,
    ModuleGraphQuery,
    OptionTreeQuery,
    PackageNamesQuery,
    arguments::ModuleArguments as ModuleArgumentNames,
    diagnostics::{Check, Diagnostics, mentioned},
    graph::ModuleGraph,
    options::{OptionInfo, OptionTree, Status, TypeShape, is_placeholder},
    packages::PackageNames,
  },
  session::{Batch, Cached, Event, Part, Query, Session},
  target::{Target, host_name},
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
  pub arguments:   Option<Cached<ModuleArgumentNames>>,
  pub packages:    Option<Cached<PackageNames>>,
  pub options:     Option<Cached<OptionTree>>,
  /// What a rebuild reports.
  pub diagnostics: Option<Cached<Diagnostics>>,
}

impl Answers {
  fn collect(session: &Session, target: &Target, stale: bool) -> Self {
    fn get<Q: Query>(session: &Session, query: &Q, stale: bool) -> Option<Cached<Q::Output>> {
      session.cached(query).filter(|answer| stale || answer.fresh)
    }
    Self {
      graph:       get(session, &ModuleGraphQuery::from(target.clone()), stale),
      arguments:   get(session, &ModuleArgumentsQuery::from(target.clone()), stale),
      packages:    get(session, &PackageNamesQuery::from(target.clone()), stale),
      options:     get(session, &OptionTreeQuery::from(target.clone()), stale),
      diagnostics: get(
        session,
        &DiagnosticsQuery {
          target: target.clone(),
        },
        stale,
      ),
    }
  }

  /// Marks a missing graph unavailable so analysis can recognise modules by
  /// shape.
  ///
  /// Preserves an existing graph, even if stale.
  pub fn graph_failed(&mut self) {
    if self.graph.is_none() {
      self.graph = Some(Cached {
        value: Arc::new(ModuleGraph::Unavailable),
        fresh: false,
      });
    }
  }
}

/// What each query of a [`batch`] asks for, in order.
const FEEDS: &[(&str, &str)] = &[
  (ModuleGraphQuery::KIND, "the module graph"),
  (ModuleArgumentsQuery::KIND, "the module arguments"),
  (PackageNamesQuery::KIND, "the package names"),
  (OptionTreeQuery::KIND, "the option tree"),
];

/// Whether a refresh of this query kind can change [`Answers`].
#[must_use]
pub fn feeds(kind: &str) -> bool {
  kind == DiagnosticsQuery::KIND || FEEDS.iter().any(|(feed, _)| *feed == kind)
}

// The queries about `target`, which `selector` selects from the expression
// their batch is about.
fn parts(session: &Session, target: &Target, selector: &str) -> Vec<(String, Box<dyn Part>)> {
  let mut options = OptionTreeQuery::from(target.clone());
  // The exclusions of the last tree spare the retries they cost.
  if let Some(stale) = session.cached(&options) {
    options.excluded.clone_from(&stale.value.excluded);
  }
  let parts: [Box<dyn Part>; 4] = [
    Box::new(ModuleGraphQuery::from(target.clone())),
    Box::new(ModuleArgumentsQuery::from(target.clone())),
    Box::new(PackageNamesQuery::from(target.clone())),
    Box::new(options),
  ];
  parts.map(|part| (selector.to_owned(), part)).into()
}

fn batch(session: &Session, target: &Target) -> Batch {
  Batch::new(
    target.configuration.id(),
    target.expression.clone(),
    parts(session, target, "target"),
  )
}

/// Returns the answers stored for `target`, without evaluating.
#[must_use]
pub fn cached(session: &Session, target: &Target) -> Answers {
  Answers::collect(session, target, true)
}

/// Queues stale or missing answers, including diagnostics only for `rebuild`.
pub fn refresh(session: &Session, target: &Target, rebuild: bool) {
  session.refresh_batch(batch(session, target));
  if rebuild {
    session.refresh(DiagnosticsQuery {
      target: target.clone(),
    });
  }
}

/// Collects answers other than rebuild diagnostics and reports each failure.
#[must_use]
pub fn run(session: &Session, target: &Target) -> (Answers, Vec<String>) {
  let failed = session.run_batch(batch(session, target));
  let errors = failed
    .iter()
    .map(|event| {
      let what = FEEDS
        .iter()
        .find(|(kind, _)| *kind == event.kind)
        .map_or(event.kind, |(_, what)| what);
      format!("{}: {}", what, event.error.as_deref().unwrap_or_default())
    })
    .collect();
  let mut answers = Answers::collect(session, target, false);
  // Only a failure leaves the graph out.
  answers.graph_failed();
  (answers, errors)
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

#[derive(Default)]
struct Index<T> {
  data:  T,
  types: Mutex<HashMap<Vec<String>, Option<Type>>>,
}

// A refresh can change freshness independently of the actual data.
fn unchanged<T: PartialEq>(old: Option<&Cached<T>>, new: Option<&Cached<T>>) -> bool {
  match (old, new) {
    (Some(a), Some(b)) => Arc::ptr_eq(&a.value, &b.value) || a.value == b.value,
    (None, None) => true,
    _ => false,
  }
}

/// The evaluation of one configuration.
#[derive(Clone, Default)]
pub struct EvalSnapshot {
  answers:  Answers,
  options:  Arc<Index<Node>>,
  problems: Arc<HashMap<PathBuf, Vec<Problem>>>,
  packages: Arc<Index<Option<Arc<[String]>>>>,
}

impl EvalSnapshot {
  /// Builds an evaluation from partial answers, using `entry` for unplaced
  /// reports.
  #[must_use]
  pub fn new(answers: Answers, root: &Path, entry: &Path) -> Self {
    let mut evaluation = Self::default();
    evaluation.update(answers, root, entry);
    evaluation
  }

  /// Refreshes the same workspace and entry, retaining indexes and types
  /// for answers that did not change.
  pub fn update(&mut self, answers: Answers, root: &Path, entry: &Path) {
    if !unchanged(self.answers.options.as_ref(), answers.options.as_ref()) {
      let mut index = Index::<Node>::default();
      if let Some(tree) = &answers.options {
        for (i, option) in tree.value.options.iter().enumerate() {
          let mut node = &mut index.data;
          for segment in &option.path {
            node = node.children.entry(segment.clone()).or_default();
          }
          node.option = Some(i);
        }
      }
      self.options = Arc::new(index);
    }
    let previous = self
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
    if !unchanged(self.answers.packages.as_ref(), answers.packages.as_ref()) {
      let names = package_set(&answers).map(|packages| {
        packages
          .value
          .names
          .iter()
          .map(|package| package.name.clone())
          .collect()
      });
      self.packages = Arc::new(Index {
        data: names,
        ..Index::default()
      });
    }
    self.answers = answers;
  }

  /// Returns the answers it was built from.
  #[must_use]
  pub const fn answers(&self) -> &Answers {
    &self.answers
  }

  /// Returns the option at `path` of the tree, placeholders matching any
  /// name.
  #[must_use]
  pub fn option(&self, path: &[String]) -> Option<&OptionInfo> {
    match self.find(path) {
      Step::Node(node, _) => self.info(node.option?),
      Step::Unchecked | Step::Missing => None,
    }
  }

  fn info(&self, index: usize) -> Option<&OptionInfo> {
    self.answers.options.as_ref()?.value.options.get(index)
  }

  fn find(&self, path: &[String]) -> Step<'_> {
    let mut node = &self.options.data;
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
        Root::Config,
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
    let names = self.packages.data.as_ref()?;
    match path {
      [] => {
        Some(Type::attrs(
          names.iter().map(|name| {
            let lazy = Lazy::Eval(Root::Packages, Arc::from([name.clone()]));
            (name.clone(), Field::of(lazy))
          }),
          true,
        ))
      },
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
}

impl Evaluation for EvalSnapshot {
  fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    let types = match root {
      Root::Config => &self.options.types,
      Root::Packages => &self.packages.types,
    };
    if let Some(known) = lock(types).get(path) {
      return known.clone();
    }
    let ty = match root {
      Root::Config => self.config_type(path),
      Root::Packages => self.packages_type(path),
    };
    lock(types).insert(path.to_vec(), ty.clone());
    ty
  }

  fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    match root {
      Root::Config => {
        let tree = self.answers.options.as_ref()?;
        match self.find(path) {
          Step::Node(node, _) => {
            let Some(info) = node.option.and_then(|index| self.info(index)) else {
              return Some(Name::Namespace);
            };
            Some(match &info.status {
              Status::Current => {
                Name::Option {
                  renamed_to: None,
                  removed:    None,
                }
              },
              Status::Renamed { to } => {
                Name::Option {
                  renamed_to: Some(to.clone()),
                  removed:    None,
                }
              },
              Status::Removed { message } => {
                Name::Option {
                  renamed_to: None,
                  removed:    Some(message.clone()),
                }
              },
            })
          },
          Step::Unchecked => Some(Name::Unchecked),
          Step::Missing => tree.fresh.then_some(Name::Missing),
        }
      },
      Root::Packages => {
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
      },
    }
  }

  fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    match root {
      Root::Config => {
        match self.find(path) {
          Step::Node(node, _) => Some(node.names().cloned().collect()),
          Step::Unchecked | Step::Missing => None,
        }
      },
      Root::Packages => path.is_empty().then(|| self.packages.data.clone())?,
    }
  }

  fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    if root != Root::Config {
      return None;
    }
    let Step::Node(_, Some(shape)) = self.find(path) else {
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

  fn resolve(&self, root: Root, path: &[Segment]) -> Option<Arc<[String]>> {
    if root != Root::Config {
      return None;
    }
    let mut node = Some(&self.options.data);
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

  fn in_module_graph(&self, file: &Path) -> Option<bool> {
    // Wait for the first graph result before checking options.
    self
      .answers
      .graph
      .as_ref()
      .map_or(Some(false), |graph| graph.value.membership(file))
  }

  fn module_arguments(&self, _file: &Path) -> Option<ModuleArguments> {
    let arguments = &self.answers.arguments.as_ref()?.value;
    Some(ModuleArguments {
      args:    arguments.args.iter().cloned().collect(),
      special: arguments.special.iter().cloned().collect(),
    })
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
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
    let mut evaluation = EvalSnapshot::new(stale.clone(), &root, &entry);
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
