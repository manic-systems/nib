//! Each folder has a session. Handlers read cached answers immediately
//! and request missing details in the background. Each report updates
//! the evaluation and triggers another lint pass. During refresh, stale
//! answers remain available but cannot establish that a name is missing.

mod folder;
mod folders;

use std::{path::PathBuf, sync::Arc};

use crossbeam_channel::Sender;
use nib_analysis::types::{Evaluation, FileScopes, ScopeId, ScopeRoot};
use nib_config::{Contexts, EvalSection};
use nib_eval::{
  Cancel,
  query::{
    OptionDetailQuery,
    PackageDetailQuery,
    PackageVersionQuery,
    options::{OptionDetail, is_placeholder},
    packages::PackageDetail,
    values::ValueQuery,
  },
  selection::SelectionProblem,
  session::{Cached, Event, Query, Session},
  snapshot::{Answers, EvalSnapshot, WorkspaceEvaluation},
  target::{Configuration, Instance, Origin, Output, Target},
  values::ContextValues,
};

use self::{
  folder::{Folder, FolderSpec, FolderState, Opened},
  folders::Folders,
};
use crate::{
  inputs::Found,
  server,
  worker::{Tagged, Update, start},
};

/// How the server evaluates configurations.
#[derive(Clone, Debug, Default)]
pub enum EvaluationSource {
  /// Evaluate each folder's configuration, unless `NIB_EVAL=0`.
  #[default]
  Evaluate,
  /// Skip evaluation and install no evaluation snapshot.
  Off,
  /// Install the same prepared answers for every folder at startup.
  Given(Arc<GivenEvaluation>),
}

/// Prepared answers for [`EvaluationSource::Given`].
#[derive(Clone, Debug, Default)]
pub struct GivenEvaluation {
  /// Cached configuration results used to build the evaluation.
  pub answers:  Answers,
  /// Option details by dotted path. Those of nested configurations have the
  /// path of the configuration before their own.
  pub options:  std::collections::BTreeMap<String, OptionDetail>,
  /// Package details by dotted path, of every package set.
  pub packages: std::collections::BTreeMap<String, PackageDetail>,
}

pub(crate) enum Report {
  Opened(Tagged<Result<Opened, String>>),
  Answered(Tagged<Event>),
}

#[derive(Clone)]
enum Source {
  Session {
    session: Arc<Session>,
    target:  Arc<Target>,
  },
  Given(Arc<GivenEvaluation>),
}

#[derive(Clone)]
pub(crate) struct Evaluated {
  source:                Source,
  pub(crate) evaluation: Arc<EvalSnapshot>,
}

impl Evaluated {
  /// Formats `root`'s configuration name followed by any nested instance paths.
  /// When `full` is set, uses [`Configuration::id`] instead of the short name.
  #[must_use]
  pub(crate) fn label(&self, root: ScopeRoot, full: bool) -> String {
    let configuration = self.evaluation.configuration();
    let name = if full {
      configuration.id()
    } else {
      configuration.name.clone()
    };
    let instances = self.evaluation.instances(root).iter();
    std::iter::once(name)
      .chain(instances.map(|instance| instance.path().join(".")))
      .collect::<Vec<_>>()
      .join(" ")
  }

  // The configuration `root` belongs to, which can be nested in `target`.
  fn target(&self, target: &Target, root: ScopeRoot) -> Target {
    self
      .evaluation
      .instances(root)
      .iter()
      .fold(target.clone(), |target, instance| target.nested(instance))
  }

  /// Returns the stored detail of the option at `path` below `root`, asking
  /// for a fresh one in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn option_detail(
    &self,
    root: ScopeRoot,
    path: &[String],
  ) -> Option<Cached<OptionDetail>> {
    let template_path = self
      .evaluation
      .option(root, path)
      .map_or_else(|| path.to_vec(), |info| info.path.clone());
    // An attribute literally called `"*"` is a name where the template has
    // another placeholder, such as `<name>`.
    let is_instance = !path
      .iter()
      .zip(&template_path)
      .any(|(segment, template)| segment == template && is_placeholder(template));
    let instance_path = is_instance.then(|| path.to_vec());
    let prefix = self
      .evaluation
      .instances(root)
      .iter()
      .flat_map(Instance::path)
      .collect::<Vec<_>>();
    let key = [&prefix, path].concat().join(".");
    let template_key = [prefix, template_path.clone()].concat().join(".");
    self.detail(
      root,
      true,
      |target| {
        OptionDetailQuery {
          target,
          template_path,
          instance_path,
        }
      },
      |given| {
        given
          .options
          .get(&key)
          .or_else(|| given.options.get(&template_key))
      },
    )
  }

  /// Returns the stored detail of the package at `path` of the set `root`,
  /// asking for a fresh one in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn package_detail(
    &self,
    root: ScopeRoot,
    path: &[String],
  ) -> Option<Cached<PackageDetail>> {
    self.lookup_package(root, path, true)
  }

  /// Completion must never enqueue a query for every candidate.
  pub(crate) fn lookup_package(
    &self,
    root: ScopeRoot,
    path: &[String],
    refresh: bool,
  ) -> Option<Cached<PackageDetail>> {
    self.detail(
      root,
      refresh,
      |target| {
        PackageDetailQuery {
          target,
          path: path.to_vec(),
        }
      },
      |given| given.packages.get(&path.join(".")),
    )
  }

  #[must_use]
  pub(crate) fn package_versions(
    &self,
    root: ScopeRoot,
    paths: &[Arc<[String]>],
  ) -> Vec<Option<String>> {
    match &self.source {
      Source::Session { session, target } => {
        let target = self.target(target, root);
        let queries = paths
          .iter()
          .map(|path| {
            PackageVersionQuery {
              target: target.clone(),
              path:   path.to_vec(),
            }
          })
          .collect::<Vec<_>>();
        let versions = queries
          .iter()
          .map(|query| {
            session
              .cached(query)
              .and_then(|cached| cached.value.as_ref().clone())
          })
          .collect();
        session.refresh_versions(queries);
        versions
      },
      Source::Given(prepared) => {
        paths
          .iter()
          .map(|path| {
            let detail = prepared.packages.get(&path.join("."))?;
            detail.value.as_ref().ok()?.version.clone()
          })
          .collect()
      },
    }
  }

  /// Returns the cached answer for `ask` on `root`'s configuration, queueing a
  /// background refresh when missing or stale (or returning fixture data via
  /// `given`).
  fn detail<Q: Query>(
    &self,
    root: ScopeRoot,
    refresh: bool,
    ask: impl FnOnce(Target) -> Q,
    given: impl FnOnce(&GivenEvaluation) -> Option<&Q::Output>,
  ) -> Option<Cached<Q::Output>> {
    match &self.source {
      Source::Session { session, target } => {
        let query = ask(self.target(target, root));
        let cached = session.cached(&query);
        if refresh && !cached.as_ref().is_some_and(|cached| cached.fresh) {
          session.refresh(query);
        }
        cached
      },
      Source::Given(prepared) => {
        given(prepared).map(|detail| {
          Cached {
            value: Arc::new(detail.clone()),
            fresh: true,
          }
        })
      },
    }
  }
}

/// Whether package argument completion can still gain a live answer.
#[derive(Clone)]
pub(crate) enum SessionState {
  Opening,
  Ready(Arc<Session>),
  Unavailable,
}

pub(crate) struct Evaluations {
  source:     EvaluationSource,
  generation: u64,
  folders:    Vec<Folder>,
  current:    Arc<[Evaluated]>,
  values:     Arc<[ContextValues]>,
  /// Reuse the database view of `current` to avoid invalidating unchanged
  /// inputs.
  evaluation: Option<Arc<dyn Evaluation>>,
}

impl Evaluations {
  #[must_use]
  pub(crate) fn new(source: EvaluationSource) -> Self {
    Self {
      source,
      generation: 0,
      folders: Vec::new(),
      current: Arc::default(),
      values: Arc::default(),
      evaluation: None,
    }
  }

  /// The values the context files of each folder give.
  #[must_use]
  pub(crate) fn values(&self) -> Arc<[ContextValues]> {
    Arc::clone(&self.values)
  }

  #[must_use]
  pub(crate) fn current(&self) -> Arc<[Evaluated]> {
    Arc::clone(&self.current)
  }

  /// Package queries import their own Nixpkgs and all folders share the
  /// same evaluator settings. Use one queue even across workspace roots.
  pub(crate) fn signatures(&self) -> SessionState {
    let mut state = SessionState::Unavailable;
    for folder in &self.folders {
      match &folder.state {
        FolderState::Ready(active) => return SessionState::Ready(Arc::clone(active.session())),
        FolderState::Opening { .. } => state = SessionState::Opening,
        FolderState::Unavailable => {},
      }
    }
    state
  }

  /// Replaces sessions when the root, `[eval]`, context files, lookup path or
  /// lock contents change. Stops the sessions of removed folders.
  pub(crate) fn sync(
    &mut self,
    contexts: Vec<Contexts>,
    found: &Found,
    section: &EvalSection,
    sender: &Sender<server::Event>,
  ) -> Update {
    let mut update = Update::default();
    match &self.source {
      EvaluationSource::Off => return update,
      EvaluationSource::Given(given) => {
        if self.current.is_empty() {
          let root = contexts
            .into_iter()
            .next()
            .and_then(|contexts| contexts.root);
          let configuration = Configuration {
            origin: Origin::Flake {
              output: Output::NixosConfigurations,
            },
            name:   "given".to_owned(),
          };
          let evaluation = Arc::new(EvalSnapshot::new(
            root.as_deref(),
            configuration,
            given.answers.clone(),
          ));
          let view = Evaluated {
            source:     Source::Given(Arc::clone(given)),
            evaluation: Arc::clone(&evaluation),
          };
          self.current = Arc::from([view]);
          self.set_evaluation(vec![(
            root,
            WorkspaceEvaluation::new(vec![evaluation], Arc::default(), None),
          )]);
          update.changed = true;
          update.hints = true;
        }
        return update;
      },
      EvaluationSource::Evaluate if !nib_eval::enabled() => {
        if !self.folders.is_empty() {
          self.stop_folders();
          self.rebuild();
          update.changed = true;
          update.hints = true;
        }
        return update;
      },
      EvaluationSource::Evaluate => {},
    }
    // Wait for input discovery before opening a folder session; rootless
    // sessions have none.
    let wanted = contexts
      .into_iter()
      .filter_map(|contexts| {
        let inputs = match &contexts.root {
          Some(root) => Some(found.iter().position(|(folder, _)| folder == root)?),
          None => None,
        };
        let discovery = inputs.map(|index| &found[index].1);
        Some((FolderSpec::new(contexts, section, discovery), inputs))
      })
      .collect::<Vec<_>>();
    let before = self.folders.len();
    self.folders.retain(|folder| {
      let kept = wanted.iter().any(|(spec, _)| *spec == folder.spec);
      if !kept {
        folder.stop();
      }
      kept
    });
    let mut changed = self.folders.len() != before;
    for (spec, inputs) in wanted {
      if self.folders.iter().any(|folder| folder.spec == spec) {
        continue;
      }
      changed = true;
      self.generation += 1;
      let generation = self.generation;
      let cancel = Cancel::new();
      let work = {
        let (spec, found, events, cancel) = (
          spec.clone(),
          Arc::clone(found),
          sender.clone(),
          cancel.clone(),
        );
        move || {
          let inputs = inputs.map(|index| &found[index].1);
          spec.open(inputs, generation, &events, &cancel)
        }
      };
      let started = start("evaluation", generation, work, sender, |opened| {
        server::Event::Evaluation(Report::Opened(opened))
      });
      let state = if started.messages.is_empty() {
        FolderState::Opening {
          cancel,
          pending: None,
        }
      } else {
        FolderState::Unavailable
      };
      update.messages.extend(started.messages);
      self.folders.push(Folder {
        spec,
        generation,
        state,
      });
    }
    if changed {
      self.rebuild();
      update.changed = true;
    }
    update
  }

  fn folder(&mut self, generation: u64) -> Option<&mut Folder> {
    self
      .folders
      .iter_mut()
      .find(|folder| folder.generation == generation)
  }

  pub(crate) fn report(&mut self, report: Report) -> Update {
    match report {
      Report::Opened(Tagged { generation, value }) => self.opened(generation, value),
      Report::Answered(Tagged { generation, value }) => self.answered(generation, &value),
    }
  }

  fn opened(&mut self, generation: u64, opened: Result<Opened, String>) -> Update {
    let mut update = Update::default();
    let Some(folder) = self.folder(generation) else {
      return update;
    };
    let place = folder.spec.place();
    match opened {
      Ok(opened) => {
        let targets = opened.targets();
        update
          .messages
          .extend(targets.map(|target| format!("evaluating {} of {place}", target.id())));
        update.messages.extend(messages(&place, opened.problems()));
        folder.activate(opened);
        self.rebuild();
        update.changed = true;
        update.hints = true;
      },
      Err(message) => {
        folder.state = FolderState::Unavailable;
        update
          .messages
          .push(format!("evaluating {place} failed: {message}"));
      },
    }
    update
  }

  fn answered(&mut self, generation: u64, event: &Event) -> Update {
    let mut update = Update::default();
    let Some(folder) = self.folder(generation) else {
      return update;
    };
    let place = folder.spec.place();
    if let Some(error) = &event.error {
      update.messages.push(format!(
        "evaluating the {} of {place} failed: {error}",
        event.kind
      ));
    }
    let FolderState::Ready(active) = &mut folder.state else {
      return update;
    };
    if let Some(problems) = active.answered(&folder.spec.section, event) {
      update.messages.extend(messages(&place, &problems));
      self.rebuild();
      update.changed = true;
      update.hints = true;
    }
    // Type inference depends on probed values, so a newly resolved value may
    // change inferred types. Partial answers before a failure count too.
    if event.kind == ValueQuery::KIND {
      self.rebuild();
      update.changed = true;
    }
    if event.kind == PackageVersionQuery::KIND && event.error.is_none() {
      update.hints = true;
    }
    update
  }

  /// Refreshes each affected folder once. A save also requests rebuild
  /// diagnostics.
  pub(crate) fn changed(&mut self, paths: &[PathBuf], rebuild: bool) -> Update {
    let mut update = Update::default();
    for folder in &mut self.folders {
      let is_affected = paths.iter().any(|path| folder.spec.reads(path));
      match &mut folder.state {
        FolderState::Opening { pending, .. } if is_affected => {
          *pending.get_or_insert(false) |= rebuild;
        },
        FolderState::Ready(active) => {
          active.session().invalidate_parameters();
          if is_affected {
            active.refresh(&folder.spec.section, rebuild);
            update.changed = true;
          }
        },
        FolderState::Opening { .. } | FolderState::Unavailable => {},
      }
    }
    if update.changed {
      self.rebuild();
    }
    update
  }

  /// Stop all sessions on shutdown.
  pub(crate) fn stop(&mut self) {
    self.source = EvaluationSource::Off;
    self.stop_folders();
    self.rebuild();
  }

  fn stop_folders(&mut self) {
    for folder in self.folders.drain(..) {
      folder.stop();
    }
  }

  #[must_use]
  pub(crate) fn evaluation(&self) -> Option<Arc<dyn Evaluation>> {
    self.evaluation.clone()
  }

  fn set_evaluation(&mut self, folders: Vec<(Option<PathBuf>, WorkspaceEvaluation)>) {
    self.evaluation =
      (!folders.is_empty()).then(|| Arc::new(Folders(folders)) as Arc<dyn Evaluation>);
  }

  fn rebuild(&mut self) {
    let active = || {
      self.folders.iter().filter_map(|folder| {
        match &folder.state {
          FolderState::Ready(active) => Some((&folder.spec, active)),
          _ => None,
        }
      })
    };
    let values = active()
      .map(|(_, active)| active.values().clone())
      .collect();
    let current = active().flat_map(|(_, active)| active.views()).collect();
    let evaluations = active()
      .map(|(spec, active)| (spec.root().cloned(), active.evaluation()))
      .collect();
    self.current = current;
    self.values = values;
    self.set_evaluation(evaluations);
  }
}

fn messages(place: &str, problems: &[SelectionProblem]) -> impl Iterator<Item = String> {
  problems
    .iter()
    .map(move |problem| format!("evaluating {place}: {problem}"))
}

/// Returns the view `root` is part of.
#[must_use]
pub(crate) fn view_of(views: &[Evaluated], root: ScopeRoot) -> Option<&Evaluated> {
  views.iter().find(|view| view.evaluation.has(root))
}

/// Returns every matching scope for the same module system across all
/// configurations importing `file`, including `root` itself.
#[must_use]
pub(crate) fn peers<'a>(
  views: &'a [Evaluated],
  file: &FileScopes,
  root: ScopeRoot,
) -> Vec<(&'a Evaluated, ScopeRoot)> {
  fn systems(instances: &[Instance]) -> impl Iterator<Item = &[String]> {
    instances.iter().map(|instance| instance.option.as_slice())
  }
  let Some(own) = view_of(views, root) else {
    return Vec::new();
  };
  let holds = |scope: ScopeId| {
    file.modules.contains(&scope) || file.inline.iter().any(|inline| inline.scope == scope)
  };
  // Otherwise `root` refers to an enclosing parent configuration (such as via
  // `osConfig`).
  let is_held = matches!(root, ScopeRoot::Options(scope) if holds(scope));
  let instances = own.evaluation.instances(root);
  let mut found = Vec::new();
  for view in views {
    if !view.evaluation.scopes().any(|(scope, _)| holds(scope)) {
      continue;
    }
    let same = view.evaluation.scopes().filter(|(scope, others)| {
      (!is_held || holds(*scope)) && systems(others).eq(systems(instances))
    });
    found.extend(same.map(|(scope, _)| (view, ScopeRoot::Options(scope))));
  }
  if !found.iter().any(|(_, peer)| *peer == root) {
    return vec![(own, root)];
  }
  found
}
