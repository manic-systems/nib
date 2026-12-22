use std::{fmt, sync::Arc};

use nib_config::EvalSection;

use crate::{
  Cancel,
  EvalError,
  bindings::{Bindings, BindingsQuery, Unread},
  error_chain,
  query::ConfigurationsQuery,
  session::{Query, Session},
  target::{Configurations, Target, host_name},
};

/// What we can evaluate in a workspace.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Selection {
  /// The configurations [`crate::target::choose`] selects, then those of the
  /// context files.
  pub targets:  Vec<Target>,
  pub bindings: Arc<Bindings>,
}

/// Problems encountered while selecting configurations and context files.
#[derive(Debug)]
pub enum SelectionProblem {
  /// Finding the configurations or reading a context file failed.
  Failed(EvalError),
  /// One entry of a context file cannot be read.
  Unread(Unread),
  /// `[eval] configurations` names no configuration of the workspace.
  Missing(String),
  /// The workspace has neither a configuration nor a context file entry.
  Nothing,
}

impl fmt::Display for SelectionProblem {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Failed(error) => formatter.write_str(&error_chain(error)),
      Self::Unread(Unread {
        file,
        key: Some(key),
        failure,
        ..
      }) => {
        write!(formatter, "{} `{key}`: {failure}", file.display())
      },
      Self::Unread(Unread {
        file,
        key: None,
        failure,
        ..
      }) => {
        write!(formatter, "{}: {failure}", file.display())
      },
      Self::Missing(name) => {
        write!(
          formatter,
          "no configuration `{name}`, which `[eval] configurations` names"
        )
      },
      Self::Nothing => {
        formatter.write_str("no configuration found; set `[eval] configurations` to choose some")
      },
    }
  }
}

/// A [`Selection`] together with any problems found while building it.
#[derive(Debug, Default)]
pub struct Selected {
  pub selection: Selection,
  pub problems:  Vec<SelectionProblem>,
}

impl Selected {
  // `None` indicates that the query has not completed yet.
  fn new(
    session: &Session,
    found: Option<&Configurations>,
    bindings: Option<Arc<Bindings>>,
    failures: Vec<EvalError>,
  ) -> Self {
    let workspace = session.workspace();
    let is_complete = found.is_some() && bindings.is_some() && workspace.root.is_some();
    let bindings = bindings.unwrap_or_default();
    let (chosen, missing) = found.map_or((&[][..], &[][..]), |found| {
      (found.chosen.as_slice(), found.missing.as_slice())
    });
    let targets = chosen
      .iter()
      .cloned()
      .chain(bindings.configurations(workspace))
      .map(|configuration| Target::new(workspace, configuration))
      .collect::<Vec<_>>();
    let mut problems = failures
      .into_iter()
      .map(SelectionProblem::Failed)
      .chain(
        bindings
          .unread
          .iter()
          .cloned()
          .map(SelectionProblem::Unread),
      )
      .chain(missing.iter().cloned().map(SelectionProblem::Missing))
      .collect::<Vec<_>>();
    if is_complete && problems.is_empty() && targets.is_empty() && bindings.entries.is_empty() {
      problems.push(SelectionProblem::Nothing);
    }
    Self {
      selection: Selection { targets, bindings },
      problems,
    }
  }
}

fn configurations_query(section: &EvalSection) -> ConfigurationsQuery {
  ConfigurationsQuery {
    configured: section.configurations.clone(),
    host:       host_name(),
    user:       std::env::var("USER").ok(),
  }
}

/// Synchronously selects targets and context bindings, recording any failures
/// in `problems`.
#[must_use]
pub fn select(session: &Session, section: &EvalSection, cancel: &Cancel) -> Selected {
  let mut failures = Vec::new();
  let found = session
    .run(configurations_query(section), cancel)
    .map_err(|error| failures.push(error))
    .ok();
  let bindings = session
    .run(BindingsQuery, cancel)
    .map_err(|error| failures.push(error))
    .ok();
  Selected::new(session, found.as_deref(), bindings, failures)
}

/// Queues background refreshes for configuration discovery and context
/// bindings.
pub fn refresh(session: &Session, section: &EvalSection) {
  session.refresh(BindingsQuery);
  session.refresh(configurations_query(section));
}

/// Whether a refresh of this query kind can change the [`Selection`].
#[must_use]
pub fn selects(kind: &str) -> bool {
  kind == ConfigurationsQuery::KIND || kind == BindingsQuery::KIND
}

/// Returns the selection from currently stored answers.
#[must_use]
pub fn selected(session: &Session, section: &EvalSection) -> Selected {
  let found = session.stored(&configurations_query(section));
  let bindings = session.stored(&BindingsQuery);
  Selected::new(session, found.as_deref(), bindings, Vec::new())
}
