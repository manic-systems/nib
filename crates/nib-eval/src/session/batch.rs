//! Queries answered together in one process.

use std::{collections::VecDeque, sync::mpsc};

use super::{Event, Job, JobKey, Query, Shared};
use crate::{
  Digest,
  EvalError,
  EvalFailure,
  Run,
  eval::BATCH_SIZE,
  lock,
  query::{MAX_RETRIES, Script, values::ValueQuery},
};

/// One query of a batch.
pub(crate) trait Part: Send {
  fn is_fresh(&self, shared: &Shared, depends: Digest) -> bool;

  /// Returns a Nix function of `{ target }` that selects this part's sub-target
  /// and runs the query.
  fn function(&self, target: &str) -> String;

  fn accept(
    &self,
    shared: &Shared,
    depends: Digest,
    value: serde_json::Value,
    run: &Run,
  ) -> Result<(), EvalError>;

  fn recover(&mut self, failure: &EvalFailure) -> bool;

  /// Stores a final evaluation failure as this part's answer when supported.
  /// Returns whether it did.
  fn fail(
    &mut self,
    _shared: &Shared,
    _depends: Digest,
    _failure: &EvalFailure,
    _run: &Run,
  ) -> Result<bool, EvalError> {
    Ok(false)
  }

  fn event(&self, error: Option<String>) -> Event;
}

impl<Q: Script> Part for Q {
  fn is_fresh(&self, shared: &Shared, depends: Digest) -> bool {
    shared
      .load(self)
      .is_some_and(|answer| answer.depends == depends)
  }

  fn function(&self, target: &str) -> String {
    Script::function(self, target)
  }

  fn accept(
    &self,
    shared: &Shared,
    depends: Digest,
    value: serde_json::Value,
    run: &Run,
  ) -> Result<(), EvalError> {
    let value = self.decode(value)?;
    shared.publish(self, depends, value, run).map(|_| ())
  }

  fn recover(&mut self, failure: &EvalFailure) -> bool {
    Script::recover(self, failure)
  }

  fn event(&self, error: Option<String>) -> Event {
    Event {
      kind: Q::KIND,
      identity: self.identity(),
      error,
    }
  }
}

impl Part for ValueQuery {
  fn is_fresh(&self, shared: &Shared, depends: Digest) -> bool {
    shared
      .load(self)
      .is_some_and(|answer| answer.depends == depends)
  }

  fn function(&self, target: &str) -> String {
    Self::function(self, target)
  }

  fn accept(
    &self,
    shared: &Shared,
    depends: Digest,
    value: serde_json::Value,
    run: &Run,
  ) -> Result<(), EvalError> {
    let value = Self::decode(value)?;
    shared.publish(self, depends, value, run).map(|_| ())
  }

  fn recover(&mut self, _failure: &EvalFailure) -> bool {
    self.drop_text()
  }

  fn fail(
    &mut self,
    shared: &Shared,
    depends: Digest,
    failure: &EvalFailure,
    run: &Run,
  ) -> Result<bool, EvalError> {
    shared.publish(self, depends, Err(failure.clone()), run)?;
    Ok(true)
  }

  fn event(&self, error: Option<String>) -> Event {
    Event {
      kind: Self::KIND,
      identity: self.identity(),
      error,
    }
  }
}

/// Queries evaluated together in a single Nix process.
pub(crate) struct Batch {
  /// A later batch of the same name replaces it.
  pub(super) name:  String,
  /// Shared Nix expression evaluated once for all parts.
  target:           String,
  /// Remaining queries paired with the sub-target selector applied to `target`.
  pub(super) parts: VecDeque<(String, Box<dyn Part>)>,
  // Whether interactive requests run this batch ahead of background work.
  urgent:           bool,
  // Number of retries for the front part.
  retries:          usize,
}

impl Batch {
  pub(crate) fn new(
    name: String,
    target: String,
    parts: Vec<(String, Box<dyn Part>)>,
    urgent: bool,
  ) -> Self {
    Self {
      name,
      target,
      parts: parts.into(),
      urgent,
      retries: 0,
    }
  }

  pub(super) fn job(
    self,
    key: JobKey,
    depends: Digest,
    failed: Option<mpsc::Sender<Event>>,
  ) -> Job {
    let urgent = self.urgent;
    Job {
      key: key.clone(),
      depends,
      kind: BATCH,
      id: String::new(),
      urgent,
      task: Box::new(move |shared, run| {
        self.step(shared, run, key, depends, failed);
        None
      }),
    }
  }

  // Runs one Nix process for up to BATCH_SIZE parts and re-queues any remaining
  // or retried parts so other jobs can run between attempts.
  fn step(
    mut self,
    shared: &Shared,
    run: &Run,
    key: JobKey,
    depends: Digest,
    failed: Option<mpsc::Sender<Event>>,
  ) {
    let report = |part: &dyn Part, error: Option<EvalError>| {
      if run.cancel.is_cancelled() {
        return;
      }
      let event = part.event(error.as_ref().map(|error| crate::error_chain(error)));
      if let Some(failed) = &failed
        && event.error.is_some()
      {
        let _ = failed.send(event.clone());
      }
      let _ = shared.events.send(event);
    };
    let functions = self
      .parts
      .iter()
      .take(BATCH_SIZE)
      .map(|(target, part)| part.function(target))
      .collect::<Vec<_>>();
    let Self {
      target,
      parts,
      retries,
      ..
    } = &mut self;
    let result = shared.backend.eval_each(
      target,
      &functions,
      &shared.workspace.context,
      run,
      &mut |value| {
        *retries = 0;
        if let Some((_, part)) = parts.pop_front() {
          let accepted = part.accept(shared, depends, value, run);
          report(&*part, accepted.err());
        }
      },
    );
    if let Err(error) = result
      && let Some((_, part)) = parts.front_mut()
    {
      let recovered = *retries < MAX_RETRIES
        && matches!(&error, EvalError::Evaluation(failure) if part.recover(failure));
      if recovered {
        *retries += 1;
      } else {
        let answered = match &error {
          EvalError::Evaluation(failure) => part.fail(shared, depends, failure, run),
          _ => Ok(false),
        };
        match answered {
          Ok(true) => report(&**part, None),
          Ok(false) | Err(_) => report(&**part, Some(error)),
        }
        parts.pop_front();
        *retries = 0;
      }
    }
    if parts.is_empty() {
      return;
    }
    let mut state = lock(&shared.state);
    // Cancelling happens under this lock, so nothing superseded is queued.
    if !state.stop && !run.cancel.is_cancelled() {
      state.pending.push_front(self.job(key, depends, failed));
    }
  }
}

pub(super) const BATCH: &str = "batch";
