//! Configuration data shared by the editor and `nib check --eval`.

mod answers;
mod problems;
mod workspace;

use std::{
  collections::{BTreeMap, HashMap},
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_analysis::{
  module::Segment,
  types::{
    Field,
    Inline,
    Lazy,
    ModuleArguments,
    Name,
    Problem,
    Root,
    Scope,
    ScopeId,
    ScopeRoot,
    Submodule,
    Type,
    source_hash,
  },
};

use self::problems::place;
pub use self::{
  answers::{Answers, cached, concerns, feeds, refresh, refresh_found, run},
  workspace::WorkspaceEvaluation,
};
use crate::{
  cache::short_hash,
  query::{
    graph::ModuleGraph,
    options::{OptionInfo, Status, TypeShape, is_placeholder},
    packages::PackageNames,
  },
  session::Cached,
  target::{Configuration, Instance, Origin, Target},
  workspace::Workspace,
};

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
  configuration: Configuration,
  // Workspace root this configuration belongs to.
  root:          Option<PathBuf>,
  entry:         Option<PathBuf>,
  // Root scope first, followed by nested child scopes in parent-before-child
  // order.
  views:         Vec<View>,
  problems:      Arc<HashMap<PathBuf, Vec<Problem>>>,
}

impl EvalSnapshot {
  /// Builds the evaluation of a configuration of the workspace `root` from
  /// partial answers.
  #[must_use]
  pub fn new(root: Option<&Path>, configuration: Configuration, answers: Answers) -> Self {
    let mut evaluation = Self {
      entry: configuration.entry_file(root),
      root: root.map(Path::to_owned),
      configuration,
      views: vec![View::default()],
      problems: Arc::default(),
    };
    evaluation.update(answers);
    evaluation
  }

  /// Builds an evaluation snapshot for `target` from its available answers.
  #[must_use]
  pub fn for_target(workspace: &Workspace, target: &Target, answers: Answers) -> Self {
    Self::new(
      workspace.root.as_deref(),
      target.configuration.clone(),
      answers,
    )
  }

  /// Replaces the answers, retaining indexes and types for those that didn't
  /// change.
  pub fn update(&mut self, answers: Answers) {
    let previous = self
      .root()
      .answers
      .diagnostics
      .as_ref()
      .filter(|cached| cached.fresh);
    let current = answers.diagnostics.as_ref().filter(|cached| cached.fresh);
    if !unchanged(previous, current) {
      self.problems = Arc::new(current.map_or_else(HashMap::new, |diagnostics| {
        place(
          &diagnostics.value,
          self.root.as_deref(),
          self.entry.as_deref(),
        )
      }));
    }
    let id = ScopeId(short_hash(&(&self.root, &self.configuration)));
    let mut old = std::mem::take(&mut self.views);
    flatten(answers, id, &[], &[], &mut old, &mut self.views);
  }

  /// Returns the configuration.
  #[must_use]
  pub const fn configuration(&self) -> &Configuration {
    &self.configuration
  }

  /// Returns the [entry file](Configuration::entry_file) of the
  /// configuration.
  #[must_use]
  pub fn entry(&self) -> Option<&Path> {
    self.entry.as_deref()
  }

  /// Returns the scope of the configuration.
  #[must_use]
  pub fn scope_id(&self) -> ScopeId {
    self.root().id
  }

  fn root(&self) -> &View {
    &self.views[0]
  }

  fn view(&self, id: u64) -> Option<&View> {
    self.views.iter().find(|view| view.id.0 == id)
  }

  fn scope_view(&self, root: ScopeRoot) -> Option<&View> {
    match root {
      ScopeRoot::Options(id) | ScopeRoot::Packages(id) => self.view(id.0),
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
  pub fn has(&self, root: ScopeRoot) -> bool {
    self.scope_view(root).is_some()
  }

  /// Returns the nested configurations that lead to `root`, outermost first.
  #[must_use]
  pub fn instances(&self, root: ScopeRoot) -> &[Instance] {
    self
      .scope_view(root)
      .map_or(&[], |view| view.instances.as_slice())
  }

  /// Returns the option at `path` below `root`, placeholders matching any
  /// name.
  #[must_use]
  pub fn option(&self, root: ScopeRoot, path: &[String]) -> Option<&OptionInfo> {
    let ScopeRoot::Options(id) = root else {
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
      ScopeId(source_hash(key.as_bytes())),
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
        foreign |= any_submodule(&info.shape, |_, class| class)
          || matches!(value_shape(&info.shape), TypeShape::DeferredModule);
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
      TypeShape::DeferredModule
      | TypeShape::Function
      | TypeShape::Anything
      | TypeShape::Unknown { .. } => Type::Unknown,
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

impl EvalSnapshot {
  /// Returns the type of the value at `path` below `root`.
  #[must_use]
  pub fn type_at(&self, root: ScopeRoot, path: &[String]) -> Option<Type> {
    let view = self.scope_view(root)?;
    match root {
      ScopeRoot::Options(_) => view.config_type(path),
      ScopeRoot::Packages(_) => view.packages_type(path),
    }
  }

  /// Looks up a name below `root`.
  #[must_use]
  pub fn name(&self, root: ScopeRoot, path: &[String]) -> Option<Name> {
    let view = self.scope_view(root)?;
    match root {
      ScopeRoot::Options(_) => view.option_name(path),
      ScopeRoot::Packages(_) => view.package_name(path),
    }
  }

  /// Returns direct child names below `path`.
  #[must_use]
  pub fn names(&self, root: ScopeRoot, path: &[String]) -> Option<Arc<[String]>> {
    let view = self.scope_view(root)?;
    if matches!(root, ScopeRoot::Packages(_)) {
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
  pub fn submodule(&self, root: ScopeRoot, path: &[String]) -> Option<Submodule> {
    let ScopeRoot::Options(id) = root else {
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
      TypeShape::DeferredModule => {
        Some(Submodule {
          shorthand_only: false,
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

  // The scopes whose module graphs import `file`, and those with modules
  // written inside it, if there are any.
  fn imports(&self, file: &Path) -> Option<(Vec<ScopeId>, Vec<Inline>)> {
    same_file(file, |file| {
      let modules = self
        .views
        .iter()
        .filter(|view| view.graph().is_some_and(|graph| graph.has_file(file)))
        .map(|view| view.id)
        .collect::<Vec<_>>();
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
        .collect::<Vec<_>>();
      (!modules.is_empty() || !inline.is_empty()).then_some((modules, inline))
    })
  }

  // True when this configuration's module graph is loaded and does not include
  // `file`.
  fn excludes(&self, file: &Path) -> bool {
    let Some(graph @ ModuleGraph::Available { .. }) = self.root().graph() else {
      return false;
    };
    same_file(file, |file| graph.has_inline(file).then_some(())).is_none()
  }

  // The scope of the flake's own modules, if one of them is written inside
  // `file`, as in a call of `mkFlake`.
  fn called(&self, file: &Path) -> Option<ScopeId> {
    let graph = self
      .root()
      .graph()
      .filter(|_| self.configuration.origin == Origin::FlakeParts)?;
    same_file(file, |file| graph.has_inline(file).then(|| self.scope_id()))
  }

  // The first scope with packages, or else that of the configuration itself.
  fn packages(&self) -> ScopeId {
    self
      .views
      .iter()
      .find(|view| package_set(&view.answers).is_some())
      .unwrap_or_else(|| self.root())
      .id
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

#[cfg(test)]
mod tests {
  use super::*;
  use crate::query::diagnostics::{Check, Diagnostics, Toplevel};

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
    let configuration = Configuration {
      origin: Origin::Configured,
      name:   "test".to_owned(),
    };
    let mut evaluation = EvalSnapshot::new(Some(&root), configuration, stale.clone());
    assert_eq!(evaluation.problems(&module), Vec::new());

    // Becoming fresh with the same `Arc<Diagnostics>` populates problems.
    evaluation.update(fresh.clone());
    assert_eq!(evaluation.problems(&module).len(), 2);

    // Becoming stale with the same `Arc<Diagnostics>` clears problems.
    evaluation.update(stale);
    assert_eq!(evaluation.problems(&module), Vec::new());

    // Becoming fresh again restores problems.
    evaluation.update(fresh);
    assert_eq!(evaluation.problems(&module).len(), 2);
  }
}
