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
  types::{Evaluation, ModuleArguments, Name, Problem, Root, Submodule, Type},
};
use nib_config::EvalSection;
use nib_eval::{
  Cancel,
  query::{
    ModuleGraphQuery,
    OptionDetailQuery,
    PackageDetailQuery,
    PackageVersionQuery,
    options::{OptionDetail, OptionInfo, is_placeholder},
    packages::PackageDetail,
  },
  session::{Cached, Event, Query, Session},
  snapshot::{Answers, EvalSnapshot, entry_file},
  target::Target,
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
  root:       PathBuf,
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
  pub(crate) fn option(&self, path: &[String]) -> Option<&OptionInfo> {
    self.evaluation.option(path)
  }

  /// Returns the stored detail of the option at `path`, asking for a fresh
  /// one in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn option_detail(&self, path: &[String]) -> Option<Cached<OptionDetail>> {
    let template_path = self
      .evaluation
      .option(path)
      .map_or_else(|| path.to_vec(), |info| info.path.clone());
    // An attribute literally called `"*"` is a name where the template has
    // another placeholder, such as `<name>`.
    let is_instance = !path
      .iter()
      .zip(&template_path)
      .any(|(segment, template)| segment == template && is_placeholder(template));
    let instance_path = is_instance.then(|| path.to_vec());
    let key = path.join(".");
    let template_key = template_path.join(".");
    self.detail(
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

  /// Returns the stored detail of the package at `path`, asking for a
  /// fresh one in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn package_detail(&self, path: &[String]) -> Option<Cached<PackageDetail>> {
    self.lookup_package(path, true)
  }

  /// Completion must never enqueue a query for every candidate.
  pub(crate) fn lookup_package(
    &self,
    path: &[String],
    refresh: bool,
  ) -> Option<Cached<PackageDetail>> {
    self.detail(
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
  pub(crate) fn package_versions(&self, paths: &[Arc<[String]>]) -> Vec<Option<String>> {
    match &self.source {
      Source::Session { session, target } => {
        let queries = paths
          .iter()
          .map(|path| {
            PackageVersionQuery {
              target: target.as_ref().clone(),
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

  /// Returns the stored answer to the query `ask` makes for the
  /// configuration, asking for a fresh one in the background when it is
  /// missing or stale, or the prepared one `given` picks.
  fn detail<Q: Query>(
    &self,
    refresh: bool,
    ask: impl FnOnce(Target) -> Q,
    given: impl FnOnce(&GivenEvaluation) -> Option<&Q::Output>,
  ) -> Option<Cached<Q::Output>> {
    match &self.source {
      Source::Session { session, target } => {
        let query = ask(target.as_ref().clone());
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
  graph_failed:    bool,
}

impl Folder {
  fn refresh_view(&mut self) {
    let Some(view) = &mut self.view else { return };
    let Source::Session { session, target } = &view.source else {
      return;
    };
    let mut answers = nib_eval::snapshot::cached(session, target);
    if self.graph_failed {
      answers.graph_failed();
    }
    Arc::make_mut(&mut view.evaluation).update(answers, &session.workspace().root, &view.entry);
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
          let evaluation = Arc::new(EvalSnapshot::new(
            given.answers.clone(),
            &root,
            &root.join("flake.nix"),
          ));
          let view = Evaluated {
            entry: root.join("flake.nix"),
            root,
            source: Source::Given(Arc::clone(given)),
            evaluation,
          };
          self.set_current(Arc::from([view]));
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
        graph_failed: false,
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
              Evaluated {
                root,
                entry: entry_file(opened.session.workspace(), &target),
                evaluation: Arc::default(),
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
        if event.kind == ModuleGraphQuery::KIND {
          folder.graph_failed = event.error.is_some();
        }
        if let Some(error) = &event.error {
          update.messages.push(format!(
            "evaluating the {} of {} failed: {error}",
            event.kind,
            root.display()
          ));
        }
        // Details are read when asked for; the rest makes the evaluation.
        if nib_eval::snapshot::feeds(event.kind) {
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
    self.evaluation =
      (!current.is_empty()).then(|| Arc::new(Folders(Arc::clone(&current))) as Arc<dyn Evaluation>);
    self.current = current;
  }

  fn rebuild(&mut self) {
    self.set_current(
      self
        .folders
        .iter()
        .filter_map(|folder| folder.view.clone())
        .collect(),
    );
  }
}

/// Use the containing folder for module membership, arguments and
/// problems. The first folder supplies shared types and names.
struct Folders(Arc<[Evaluated]>);

impl Folders {
  fn first(&self) -> Option<&EvalSnapshot> {
    self.0.first().map(|view| &*view.evaluation)
  }

  fn holding(&self, file: &Path) -> Option<&EvalSnapshot> {
    innermost(self.0.iter(), |view| &view.root, file).map(|view| &*view.evaluation)
  }
}

impl Evaluation for Folders {
  fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    self.first()?.type_at(root, path)
  }

  fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    self.first()?.name(root, path)
  }

  fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    self.first()?.names(root, path)
  }

  fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    self.first()?.submodule(root, path)
  }

  fn resolve(&self, root: Root, path: &[Segment]) -> Option<Arc<[String]>> {
    self.first()?.resolve(root, path)
  }

  fn in_module_graph(&self, file: &Path) -> Option<bool> {
    self.holding(file)?.in_module_graph(file)
  }

  fn module_arguments(&self, file: &Path) -> Option<ModuleArguments> {
    self.holding(file)?.module_arguments(file)
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    self
      .holding(file)
      .map_or_else(Vec::new, |evaluation| evaluation.problems(file))
  }
}

/// Returns the view of the folder holding `path`, else the first.
#[must_use]
pub(crate) fn view_for<'a>(views: &'a [Evaluated], path: &Path) -> Option<&'a Evaluated> {
  innermost(views, |view| &view.root, path).or_else(|| views.first())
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

  fn folder(root: &str) -> Evaluated {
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
    Evaluated {
      evaluation: Arc::new(EvalSnapshot::new(answers, &root, &entry)),
      source: Source::Given(Arc::default()),
      root,
      entry,
    }
  }

  #[test]
  fn files_are_answered_by_their_folder() {
    let folders = Folders(Arc::from([folder("/one"), folder("/two")]));
    for root in ["/one", "/two"] {
      let module = Path::new(root).join("module.nix");
      assert_eq!(folders.in_module_graph(&module), Some(true));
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
      folders.in_module_graph(Path::new("/two/other.nix")),
      Some(false)
    );
    assert_eq!(
      folders.in_module_graph(Path::new("/three/module.nix")),
      None
    );
    assert_eq!(folders.problems(Path::new("/three/module.nix")), []);
  }
}
