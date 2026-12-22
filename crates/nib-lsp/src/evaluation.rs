//! Each folder has a session. Handlers read cached answers immediately
//! and request missing details in the background. Each report updates
//! the evaluation and triggers another lint pass. During refresh, stale
//! answers remain available but cannot establish that a name is missing.

use std::{
  path::{Path, PathBuf},
  sync::{Arc, mpsc},
  thread,
};

use crossbeam_channel::Sender;
use nib_analysis::{
  module::Segment,
  types::{Evaluation, FileScopes, Name, Problem, Root, Scope, ScopeId, Submodule, Type},
};
use nib_config::EvalSection;
use nib_eval::{
  Cancel,
  query::{
    OptionDetailQuery,
    PackageDetailQuery,
    PackageVersionQuery,
    options::{OptionDetail, OptionInfo, is_placeholder},
    packages::PackageDetail,
  },
  session::{Cached, Event, Query, Session},
  snapshot::{Answers, EvalSnapshot, WorkspaceEvaluation, entry_file},
  target::{Instance, Target},
};

use crate::{
  config::innermost,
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
  /// Option details by dotted path.
  pub options:  std::collections::BTreeMap<String, OptionDetail>,
  /// Package details by dotted path.
  pub packages: std::collections::BTreeMap<String, PackageDetail>,
}

pub(crate) enum Report {
  Opened(Tagged<(PathBuf, Result<Opened, String>)>),
  Answered(Tagged<(PathBuf, Event)>),
}

pub(crate) struct Opened {
  session: Arc<Session>,
  target:  Result<Option<Target>, String>,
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
  entry:      PathBuf,
  source:     Source,
  evaluation: Arc<EvalSnapshot>,
}

impl Evaluated {
  #[must_use]
  pub(crate) fn entry(&self) -> &Path {
    &self.entry
  }

  /// Workspace symbols use the same answers as the evaluation.
  pub(crate) fn answers(&self) -> &Answers {
    self.evaluation.answers()
  }

  #[must_use]
  pub(crate) fn option(&self, root: Root, path: &[String]) -> Option<&OptionInfo> {
    self.evaluation.option(root, path)
  }

  // The configuration `root` belongs to, which can be nested in `target`.
  fn target(&self, target: &Target, root: Root) -> Target {
    self
      .evaluation
      .instances(root)
      .iter()
      .fold(target.clone(), |target, instance| target.nested(instance))
  }

  /// Returns the stored detail of the option at `path` below `root`, asking
  /// for a fresh one in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn option_detail(&self, root: Root, path: &[String]) -> Option<Cached<OptionDetail>> {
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
    root: Root,
    path: &[String],
  ) -> Option<Cached<PackageDetail>> {
    self.lookup_package(root, path, true)
  }

  /// Completion must never enqueue a query for every candidate.
  pub(crate) fn lookup_package(
    &self,
    root: Root,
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
    root: Root,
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
    root: Root,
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

struct Folder {
  root:            PathBuf,
  key:             String,
  /// Ignore reports from earlier worker generations.
  generation:      u64,
  /// Stops the worker choosing the configuration.
  cancel:          Cancel,
  session:         SessionState,
  /// A disk change during target selection, and whether it requested
  /// diagnostics.
  pending_refresh: Option<bool>,
  view:            Option<Evaluated>,
}

impl Folder {
  fn refresh_view(&mut self) {
    let Some(view) = &mut self.view else { return };
    let Source::Session { session, target } = &view.source else {
      return;
    };
    let answers = nib_eval::snapshot::cached(session, target);
    Arc::make_mut(&mut view.evaluation).update(answers, &session.workspace().root, &view.entry);
  }

  fn evaluation(&self) -> WorkspaceEvaluation {
    WorkspaceEvaluation {
      root:    match &self.session {
        SessionState::Ready(session) => session.workspace().root.clone(),
        _ => self.root.clone(),
      },
      targets: self
        .view
        .iter()
        .map(|view| Arc::clone(&view.evaluation))
        .collect(),
    }
  }

  /// Stop the session and any worker still selecting its target.
  fn stop(&self) {
    self.cancel.cancel();
    if let SessionState::Ready(session) = &self.session {
      session.stop();
    }
  }
}

pub(crate) struct Evaluations {
  source:     EvaluationSource,
  generation: u64,
  folders:    Vec<Folder>,
  current:    Arc<[Evaluated]>,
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
      evaluation: None,
    }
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
      match &folder.session {
        SessionState::Ready(_) => return folder.session.clone(),
        SessionState::Opening => state = SessionState::Opening,
        SessionState::Unavailable => {},
      }
    }
    state
  }

  /// Replaces sessions when the root, `[eval]`, lookup path or lock contents
  /// change. Stop sessions for removed folders.
  pub(crate) fn sync(
    &mut self,
    folders: &[PathBuf],
    found: &Found,
    section: &EvalSection,
    sender: &Sender<server::Event>,
  ) -> Update {
    let mut update = Update::default();
    match &self.source {
      EvaluationSource::Off => return update,
      EvaluationSource::Given(given) => {
        if self.current.is_empty() {
          let root = folders.first().cloned().unwrap_or_default();
          let entry = root.join("flake.nix");
          let evaluation = Arc::new(EvalSnapshot::new(
            root.display().to_string(),
            false,
            given.answers.clone(),
            &root,
            &entry,
          ));
          let view = Evaluated {
            entry,
            source: Source::Given(Arc::clone(given)),
            evaluation: Arc::clone(&evaluation),
          };
          self.current = Arc::from([view]);
          self.set_evaluation(vec![(root.clone(), WorkspaceEvaluation {
            root,
            targets: vec![evaluation],
          })]);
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
    // With no workspace root, open a targetless session for package queries.
    let standalone = [PathBuf::new()];
    let folders = if folders.is_empty() {
      &standalone
    } else {
      folders
    };
    let wanted = folders
      .iter()
      .filter_map(|root| {
        let inputs = found.iter().position(|(folder, _)| folder == root);
        let key = if root.as_os_str().is_empty() {
          format!("{section:?}")
        } else {
          let discovery = &found[inputs?].1;
          format!(
            "{section:?}\n{:?}\n{:?}",
            discovery.lookup_path,
            discovery.flake.as_ref().map(|f| f.key)
          )
        };
        Some((root.clone(), key, inputs))
      })
      .collect::<Vec<_>>();
    let before = self.folders.len();
    self.folders.retain(|folder| {
      let kept = wanted
        .iter()
        .any(|(root, key, _)| *root == folder.root && *key == folder.key);
      if !kept {
        folder.stop();
      }
      kept
    });
    let mut changed = self.folders.len() != before;
    for (root, key, inputs) in wanted {
      if self.folders.iter().any(|folder| folder.root == root) {
        continue;
      }
      changed = true;
      self.generation += 1;
      let generation = self.generation;
      let cancel = Cancel::new();
      let mut folder = Folder {
        root: root.clone(),
        key,
        generation,
        cancel: cancel.clone(),
        session: SessionState::Opening,
        pending_refresh: None,
        view: None,
      };
      let section = section.clone();
      let events = sender.clone();
      let found = Arc::clone(found);
      let work = move || {
        let inputs = inputs.map(|i| &found[i].1);
        let opened = open(&root, &section, inputs, generation, &events, &cancel);
        (root, opened)
      };
      let started = start("evaluation", generation, work, sender, |opened| {
        server::Event::Evaluation(Report::Opened(opened))
      });
      if !started.messages.is_empty() {
        folder.session = SessionState::Unavailable;
      }
      update.messages.extend(started.messages);
      self.folders.push(folder);
    }
    if changed {
      self.rebuild();
      update.changed = true;
    }
    update
  }

  pub(crate) fn report(&mut self, report: Report) -> Update {
    let mut update = Update::default();
    match report {
      Report::Opened(Tagged {
        generation,
        value: (root, opened),
      }) => {
        let Some(folder) = self
          .folders
          .iter_mut()
          .find(|folder| folder.root == root && folder.generation == generation)
        else {
          return update;
        };
        match opened {
          Ok(opened) => {
            let pending = folder.pending_refresh.take();
            if pending.is_some() {
              opened.session.invalidate();
            }
            match &opened.target {
              Ok(Some(target)) => {
                update.messages.push(format!(
                  "evaluating {} of {}",
                  target.configuration.id(),
                  root.display()
                ));
                nib_eval::snapshot::refresh(&opened.session, target, pending.unwrap_or(false));
              },
              Err(message) => {
                update
                  .messages
                  .push(format!("evaluating {} failed: {message}", root.display()));
              },
              Ok(None) if root.as_os_str().is_empty() => {},
              Ok(None) => {
                update.messages.push(format!(
                  "{} has no configuration to evaluate; set `[eval] configuration` to choose one",
                  root.display()
                ));
              },
            }
            folder.view = opened.target.ok().flatten().map(|target| {
              let entry = entry_file(opened.session.workspace(), &target);
              let evaluation = Arc::new(EvalSnapshot::new(
                target.configuration.id(),
                false,
                Answers::default(),
                &opened.session.workspace().root,
                &entry,
              ));
              Evaluated {
                entry,
                evaluation,
                source: Source::Session {
                  session: Arc::clone(&opened.session),
                  target:  Arc::new(target),
                },
              }
            });
            folder.session = SessionState::Ready(opened.session);
            folder.refresh_view();
            self.rebuild();
            update.changed = true;
            update.hints = true;
          },
          Err(message) => {
            folder.session = SessionState::Unavailable;
            update
              .messages
              .push(format!("evaluating {} failed: {message}", root.display()));
          },
        }
      },
      Report::Answered(Tagged {
        generation,
        value: (root, event),
      }) => {
        let Some(folder) = self
          .folders
          .iter_mut()
          .find(|folder| folder.root == root && folder.generation == generation)
        else {
          return update;
        };
        if let Some(error) = &event.error {
          update.messages.push(format!(
            "evaluating the {} of {} failed: {error}",
            event.kind,
            root.display()
          ));
        }
        // Details are read when asked for; the rest makes the evaluation.
        if nib_eval::snapshot::feeds(event.kind) {
          if let Some(Source::Session { session, target }) =
            folder.view.as_ref().map(|view| &view.source)
          {
            nib_eval::snapshot::refresh_found(session, target, &event);
          }
          folder.refresh_view();
          self.rebuild();
          update.changed = true;
          update.hints = true;
        }
        if event.kind == PackageVersionQuery::KIND && event.error.is_none() {
          update.hints = true;
        }
      },
    }
    update
  }

  /// Refreshes each affected folder once. A save also requests rebuild
  /// diagnostics.
  pub(crate) fn changed(&mut self, paths: &[PathBuf], rebuild: bool) -> Update {
    let mut update = Update::default();
    for folder in &mut self.folders {
      let affected = paths.iter().any(|path| path.starts_with(&folder.root));
      let SessionState::Ready(session) = &folder.session else {
        if affected && matches!(folder.session, SessionState::Opening) {
          *folder.pending_refresh.get_or_insert(false) |= rebuild;
        }
        continue;
      };
      session.invalidate_parameters();
      if !affected {
        continue;
      }
      session.invalidate();
      if let Some(Source::Session { target, .. }) = folder.view.as_ref().map(|view| &view.source) {
        nib_eval::snapshot::refresh(session, target, rebuild);
        folder.refresh_view();
        update.changed = true;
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
    self.set_current(Arc::default());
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

  fn set_current(&mut self, current: Arc<[Evaluated]>) {
    let evaluations = self
      .folders
      .iter()
      .filter(|folder| matches!(folder.session, SessionState::Ready(_)) && folder.view.is_some())
      .map(|folder| (folder.root.clone(), folder.evaluation()))
      .collect();
    self.set_evaluation(evaluations);
    self.current = current;
  }

  fn set_evaluation(&mut self, folders: Vec<(PathBuf, WorkspaceEvaluation)>) {
    self.evaluation =
      (!folders.is_empty()).then(|| Arc::new(Folders(folders)) as Arc<dyn Evaluation>);
  }

  fn rebuild(&mut self) {
    let current = self
      .folders
      .iter()
      .filter_map(|folder| folder.view.clone())
      .collect();
    self.set_current(current);
  }
}

/// Files belong to the scopes of the folder holding them. Outside modules,
/// files in no folder share the first folder's packages.
struct Folders(Vec<(PathBuf, WorkspaceEvaluation)>);

impl Folders {
  fn of(&self, root: Root) -> Option<&WorkspaceEvaluation> {
    self
      .0
      .iter()
      .map(|(_, evaluation)| evaluation)
      .find(|evaluation| evaluation.has(root))
  }

  fn holding(&self, file: &Path) -> Option<&WorkspaceEvaluation> {
    innermost(self.0.iter(), |(root, _)| root, file).map(|(_, evaluation)| evaluation)
  }

  fn assumed(&self, file: &Path) -> Option<&WorkspaceEvaluation> {
    self
      .holding(file)
      .or_else(|| self.0.first().map(|(_, evaluation)| evaluation))
  }
}

impl Evaluation for Folders {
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
      .holding(file)
      .map_or_else(FileScopes::default, |evaluation| {
        evaluation.file_scopes(file)
      })
  }

  fn packages(&self, file: &Path) -> Option<ScopeId> {
    self.assumed(file)?.packages(file)
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    self
      .holding(file)
      .map_or_else(Vec::new, |evaluation| evaluation.problems(file))
  }
}

/// Returns the view `root` is part of.
#[must_use]
pub(crate) fn view_of(views: &[Evaluated], root: Root) -> Option<&Evaluated> {
  views.iter().find(|view| view.evaluation.has(root))
}

/// Select the configured target, falling back to hostname and then the
/// first available configuration. Cancellation interrupts selection.
fn open(
  root: &Path,
  section: &EvalSection,
  inputs: Option<&nib_eval::Discovery>,
  generation: u64,
  events: &Sender<server::Event>,
  cancel: &Cancel,
) -> Result<Opened, String> {
  let (session, receiver) =
    nib_eval::snapshot::open(root, section, inputs, nib_eval::Cache::user())
      .map_err(|error| nib_eval::error_chain(&error))?;
  forward(root.to_owned(), generation, receiver, events.clone());
  let target = if root.as_os_str().is_empty() {
    Ok(None)
  } else {
    nib_eval::snapshot::target(&session, section, cancel)
      .map_err(|error| nib_eval::error_chain(&error))
  };
  Ok(Opened {
    session: Arc::new(session),
    target,
  })
}

/// Forwards a session's events until it is dropped.
fn forward(
  root: PathBuf,
  generation: u64,
  receiver: mpsc::Receiver<Event>,
  sender: Sender<server::Event>,
) {
  let _ = thread::Builder::new()
    .name("nib: evaluation events".to_owned())
    .spawn(move || {
      for event in receiver {
        let report = Report::Answered(Tagged {
          generation,
          value: (root.clone(), event),
        });
        if sender.send(server::Event::Evaluation(report)).is_err() {
          return;
        }
      }
    });
}

#[cfg(test)]
mod tests {
  use nib_eval::query::{
    diagnostics::{Check, Diagnostics, Toplevel},
    graph::ModuleGraph,
  };

  use super::*;

  fn fresh<T>(value: T) -> Cached<T> {
    Cached {
      value: Arc::new(value),
      fresh: true,
    }
  }

  fn folder(root: &str) -> (PathBuf, WorkspaceEvaluation) {
    let root = PathBuf::from(root);
    let module = root.join("module.nix");
    let answers = Answers {
      graph: Some(fresh(ModuleGraph::Available {
        files:     [module.clone()].into(),
        anonymous: [].into(),
      })),
      diagnostics: Some(fresh(Diagnostics {
        assertions: Vec::new(),
        warnings:   vec![Check {
          message:   format!("warned in {}", root.display()),
          file:      Some(module),
          mentioned: Vec::new(),
        }],
        checks:     None,
        toplevel:   Toplevel::Skipped,
        sources:    std::collections::BTreeMap::new(),
      })),
      ..Answers::default()
    };
    let entry = root.join("flake.nix");
    let evaluation = EvalSnapshot::new(root.display().to_string(), false, answers, &root, &entry);
    (root.clone(), WorkspaceEvaluation {
      root,
      targets: vec![Arc::new(evaluation)],
    })
  }

  #[test]
  fn files_are_answered_by_their_folder() {
    let folders = Folders(vec![folder("/one"), folder("/two")]);
    for root in ["/one", "/two"] {
      let module = Path::new(root).join("module.nix");
      let scopes = folders.file_scopes(&module);
      assert_eq!((scopes.member, scopes.modules.len()), (Some(true), 1));
      let problems = folders.problems(&module);
      assert_eq!(
        problems
          .iter()
          .map(|problem| problem.message.as_str())
          .collect::<Vec<_>>(),
        [format!("warned in {root}")]
      );
    }
    assert_eq!(
      folders.file_scopes(Path::new("/two/other.nix")).member,
      Some(false)
    );
    assert_eq!(
      folders.file_scopes(Path::new("/three/module.nix")),
      FileScopes::default()
    );
    assert_eq!(folders.problems(Path::new("/three/module.nix")), []);
  }
}
