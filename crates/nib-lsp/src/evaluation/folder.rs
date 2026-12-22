//! One workspace folder's session and what it evaluates.

use std::{
  path::{Path, PathBuf},
  sync::{Arc, mpsc},
  thread,
};

use crossbeam_channel::Sender;
use nib_config::{Contexts, EvalSection};
use nib_eval::{
  Cache,
  Cancel,
  Discovery,
  LookupEntry,
  bindings::Bindings,
  selection::{self, Selected, Selection, SelectionProblem},
  session::{Event, Session},
  snapshot::{self, Answers, EvalSnapshot, WorkspaceEvaluation},
  target::Target,
  values::ContextValues,
};

use super::{Evaluated, Report, Source};
use crate::{server, worker::Tagged};

/// Inputs defining an evaluation session; changing any field opens a new
/// session.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct FolderSpec {
  pub(super) section: EvalSection,
  contexts:           Contexts,
  lookup_path:        Vec<LookupEntry>,
  // Identifies the flake and its lock file.
  flake:              Option<u64>,
}

impl FolderSpec {
  pub(super) fn new(contexts: Contexts, section: &EvalSection, inputs: Option<&Discovery>) -> Self {
    Self {
      section: section.clone(),
      contexts,
      lookup_path: inputs.map_or_default(|inputs| inputs.lookup_path.clone()),
      flake: inputs.and_then(|inputs| Some(inputs.flake.as_ref()?.key)),
    }
  }

  /// Returns the root of the project, or `None` when no folder is open.
  pub(super) const fn root(&self) -> Option<&PathBuf> {
    self.contexts.root.as_ref()
  }

  /// Names the folder in messages.
  pub(super) fn place(&self) -> String {
    self.root().map_or_else(
      || "files without a folder".to_owned(),
      |root| root.display().to_string(),
    )
  }

  /// Whether evaluation can read `path`. The user's context files lie outside
  /// every folder.
  pub(super) fn reads(&self, path: &Path) -> bool {
    self.root().is_none_or(|root| path.starts_with(root))
      || self.contexts.files().any(|(_, file)| file == path)
  }

  /// Opens a session and selects targets, forwarding session events tagged with
  /// `generation`. `cancel` interrupts selection.
  pub(super) fn open(
    &self,
    inputs: Option<&Discovery>,
    generation: u64,
    events: &Sender<server::Event>,
    cancel: &Cancel,
  ) -> Result<Opened, String> {
    let (session, receiver) =
      Session::open(self.contexts.clone(), &self.section, inputs, Cache::user())
        .map_err(|error| nib_eval::error_chain(&error))?;
    forward(generation, receiver, events.clone());
    let selected = selection::select(&session, &self.section, cancel);
    Ok(Opened {
      session: Arc::new(session),
      selected,
    })
  }
}

/// Opened session paired with its initial target selection.
pub(crate) struct Opened {
  session:  Arc<Session>,
  selected: Selected,
}

impl Opened {
  pub(super) fn targets(&self) -> impl Iterator<Item = &Target> {
    self.selected.selection.targets.iter()
  }

  pub(super) fn problems(&self) -> &[SelectionProblem] {
    &self.selected.problems
  }
}

pub(super) struct Folder {
  pub(super) spec:       FolderSpec,
  /// Monotonic id used to ignore events from superseded folder sessions.
  pub(super) generation: u64,
  pub(super) state:      FolderState,
}

pub(super) enum FolderState {
  /// Background worker is opening the session and selecting targets.
  Opening {
    cancel:  Cancel,
    /// Pending disk change recorded while opening, and whether it requires
    /// rebuild diagnostics.
    pending: Option<bool>,
  },
  Ready(Active),
  Unavailable,
}

impl Folder {
  pub(super) fn activate(&mut self, opened: Opened) {
    let Opened { session, selected } = opened;
    let pending = match self.state {
      FolderState::Opening { pending, .. } => pending,
      _ => None,
    };
    if pending.is_some() {
      session.invalidate();
      selection::refresh(&session, &self.spec.section);
    }
    let mut active = Active {
      values: ContextValues::new(Arc::clone(&session), &Bindings::default()),
      session,
      selection: Selection::default(),
      views: Vec::new(),
    };
    active.select(selected.selection, pending.unwrap_or(false));
    self.state = FolderState::Ready(active);
  }

  /// Stops the active session or cancels the in-flight opener worker.
  pub(super) fn stop(&self) {
    match &self.state {
      FolderState::Opening { cancel, .. } => cancel.cancel(),
      FolderState::Ready(active) => active.session.stop(),
      FolderState::Unavailable => {},
    }
  }
}

struct View {
  target:     Arc<Target>,
  evaluation: Arc<EvalSnapshot>,
}

/// Running session with its selected targets and snapshots.
pub(super) struct Active {
  session:   Arc<Session>,
  selection: Selection,
  // One for each target of the selection.
  views:     Vec<View>,
  // Lazy value prober for `context.nix` arguments in this selection.
  values:    ContextValues,
}

impl Active {
  pub(super) const fn session(&self) -> &Arc<Session> {
    &self.session
  }

  pub(super) const fn values(&self) -> &ContextValues {
    &self.values
  }

  // Reads the stored answers of each target `wanted` picks.
  fn read(&mut self, wanted: impl Fn(&Target) -> bool) {
    for view in self.views.iter_mut().filter(|view| wanted(&view.target)) {
      let answers = snapshot::cached(&self.session, &view.target);
      Arc::make_mut(&mut view.evaluation).update(answers);
    }
  }

  // Evaluates the targets of `selection`, keeping the views of those evaluated
  // already.
  fn select(&mut self, selection: Selection, rebuild: bool) {
    let mut known = std::mem::take(&mut self.views);
    for target in &selection.targets {
      if let Some(index) = known.iter().position(|view| *view.target == *target) {
        self.views.push(known.swap_remove(index));
        continue;
      }
      snapshot::refresh(&self.session, target, rebuild);
      self.views.push(View {
        target:     Arc::new(target.clone()),
        evaluation: Arc::new(EvalSnapshot::for_target(
          self.session.workspace(),
          target,
          Answers::default(),
        )),
      });
    }
    self.values = ContextValues::new(Arc::clone(&self.session), &selection.bindings);
    self.selection = selection;
    self.read(|_| true);
  }

  /// Refreshes the selection and all targets after a disk change.
  pub(super) fn refresh(&mut self, section: &EvalSection, rebuild: bool) {
    self.session.invalidate();
    for view in &self.views {
      snapshot::refresh(&self.session, &view.target, rebuild);
    }
    selection::refresh(&self.session, section);
    self.read(|_| true);
  }

  /// Applies the completed query in `event`. Returns any problems to report
  /// if that changes the evaluation.
  pub(super) fn answered(
    &mut self,
    section: &EvalSection,
    event: &Event,
  ) -> Option<Vec<SelectionProblem>> {
    if selection::selects(event.kind) {
      if event.error.is_some() {
        return None;
      }
      let Selected {
        selection,
        problems,
      } = selection::selected(&self.session, section);
      return (selection != self.selection).then(|| {
        self.select(selection, false);
        problems
      });
    }
    // Option and package details are fetched on demand; other queries update
    // the snapshot.
    if !snapshot::feeds(event.kind) {
      return None;
    }
    let is_concerned = |target: &Target| snapshot::concerns(target, event);
    for view in self.views.iter().filter(|view| is_concerned(&view.target)) {
      snapshot::refresh_found(&self.session, &view.target, event);
    }
    self.read(is_concerned);
    Some(Vec::new())
  }

  pub(super) fn views(&self) -> impl Iterator<Item = Evaluated> {
    self.views.iter().map(|view| {
      Evaluated {
        source:     Source::Session {
          session: Arc::clone(&self.session),
          target:  Arc::clone(&view.target),
        },
        evaluation: Arc::clone(&view.evaluation),
      }
    })
  }

  pub(super) fn evaluation(&self) -> WorkspaceEvaluation {
    let targets = self.views.iter().map(|view| Arc::clone(&view.evaluation));
    WorkspaceEvaluation::new(
      targets.collect(),
      Arc::clone(&self.selection.bindings),
      Some(self.values.clone()),
    )
  }
}

/// Forwards a session's events until it is dropped.
fn forward(generation: u64, receiver: mpsc::Receiver<Event>, sender: Sender<server::Event>) {
  let _ = thread::Builder::new()
    .name("nib: evaluation events".to_owned())
    .spawn(move || {
      for value in receiver {
        let report = Report::Answered(Tagged { generation, value });
        if sender.send(server::Event::Evaluation(report)).is_err() {
          return;
        }
      }
    });
}
