//! Workers tag results with a generation. The main loop applies only
//! the newest generation, even if older jobs finish later.

use std::{io, thread};

use crossbeam_channel::Sender;
use gen_lsp_types as lsp;
use nib_config::EvalSection;

use crate::server;

#[derive(Default)]
pub(crate) struct Update {
  /// Re-lint open documents when analysis inputs change.
  pub changed:   bool,
  /// Refresh inlay hints although analysis inputs stay the same.
  pub hints:     bool,
  pub messages:  Vec<String>,
  /// Warnings shown to the user, each once.
  pub warnings:  Vec<String>,
  /// The caller decides when to repeat a prompt.
  pub questions: Vec<Question>,
}

/// A message whose answers run commands, asked with
/// `window/showMessageRequest`, or shown without them when the client
/// cannot answer.
pub(crate) struct Question {
  pub message: String,
  /// What the user may choose, by [`lsp::Command::title`].
  pub actions: Vec<lsp::Command>,
}

#[derive(Default)]
pub(crate) struct Requests {
  /// The `[eval]` table the newest request was made for.
  section:    Option<EvalSection>,
  generation: u64,
}

impl Requests {
  /// Returns the number of a new request for `section`, or `None` when
  /// the newest was made for it already, unless `force`.
  pub(crate) fn start(&mut self, section: &EvalSection, force: bool) -> Option<u64> {
    if !force && self.section.as_ref() == Some(section) {
      return None;
    }
    self.section = Some(section.clone());
    self.generation += 1;
    Some(self.generation)
  }

  pub(crate) const fn is_newest<T>(&self, answer: &Tagged<T>) -> bool {
    answer.generation == self.generation
  }
}

#[derive(Debug)]
pub(crate) struct Tagged<T> {
  /// Discard replies from earlier generations.
  pub generation: u64,
  pub value:      T,
}

pub(crate) fn spawn<T: Send + 'static>(
  name: &str,
  generation: u64,
  work: impl FnOnce() -> T + Send + 'static,
  deliver: impl FnOnce(Tagged<T>) + Send + 'static,
) -> io::Result<()> {
  thread::Builder::new()
    .name(format!("nib: {name}"))
    .spawn(move || {
      let value = work();
      deliver(Tagged { generation, value });
    })
    .map(drop)
}

/// Forwards the result to the main loop as an event. If the thread
/// cannot start, the returned update logs the error.
pub(crate) fn start<T: Send + 'static>(
  name: &str,
  generation: u64,
  work: impl FnOnce() -> T + Send + 'static,
  sender: &Sender<server::Event>,
  event: impl FnOnce(Tagged<T>) -> server::Event + Send + 'static,
) -> Update {
  let sender = sender.clone();
  let spawned = spawn(name, generation, work, move |answer| {
    let _ = sender.send(event(answer));
  });
  Update {
    messages: spawned
      .err()
      .map(|error| format!("starting the {name} worker: {error}"))
      .into_iter()
      .collect(),
    ..Update::default()
  }
}
