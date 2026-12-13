//! Drop the snapshot before running Nix so writes can proceed. Client
//! cancellation and shutdown signal the process through the same token.

use std::sync::atomic::{AtomicU64, Ordering};

use gen_lsp_types as lsp;
use serde_json::Value;

use super::code_action::CURSOR_ACTIONS;
use crate::{Client, Error, Handler, Snapshot, snapshot::Outbox};

pub(crate) type Command =
  fn(Snapshot, &[Value], Option<lsp::ProgressToken>) -> Result<Value, Error>;

fn commands() -> impl Iterator<Item = (&'static str, Command)> {
  CURSOR_ACTIONS.iter().filter_map(|action| action.command)
}

pub(crate) struct Commands;

impl Handler for Commands {
  type Request = lsp::ExecuteCommandRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.execute_command_provider = Some(lsp::ExecuteCommandOptions {
      commands:                   commands().map(|(name, _)| name.to_owned()).collect(),
      work_done_progress_options: lsp::WorkDoneProgressOptions {
        work_done_progress: Some(true),
      },
    });
  }

  fn handle(snapshot: Snapshot, params: lsp::ExecuteCommandParams) -> Result<Option<Value>, Error> {
    let Some((_, command)) = commands().find(|(name, _)| *name == params.command) else {
      return Err(Error::invalid_params(format!(
        "nib has no command `{}`",
        params.command
      )));
    };
    command(
      snapshot,
      &params.arguments.unwrap_or_default(),
      params.work_done_progress_params.work_done_token,
    )
    .map(Some)
  }
}

pub(crate) struct Background {
  outbox: Outbox,
  token:  Option<lsp::ProgressToken>,
  cancel: nib_eval::Cancel,
}

impl Background {
  /// Starts reporting progress titled `title`, on the given `token` or
  /// on one nib creates when the client allows it. Only progress on a
  /// given token can be cancelled, because the main loop knows it
  /// (`window/workDoneProgress/cancel`).
  #[must_use]
  pub(crate) fn begin(
    snapshot: &Snapshot,
    token: Option<lsp::ProgressToken>,
    title: String,
  ) -> Self {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let cancellable = token.is_some();
    let outbox = snapshot.outbox.clone();
    let token = token.or_else(|| {
      snapshot.client.work_done_progress.then(|| {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let token = lsp::ProgressToken::String(format!("nib-command-{number}"));
        outbox.request::<lsp::WorkDoneProgressCreateRequest>(lsp::WorkDoneProgressCreateParams {
          token: token.clone(),
        });
        token
      })
    });
    let this = Self {
      outbox,
      token,
      cancel: snapshot.cancel.clone(),
    };
    this.report(lsp::WorkDoneProgressBegin {
      title,
      cancellable: Some(cancellable),
      message: None,
      percentage: None,
    });
    this
  }

  #[must_use]
  pub(crate) const fn cancel(&self) -> &nib_eval::Cancel {
    &self.cancel
  }

  #[must_use]
  pub(crate) const fn outbox(&self) -> &Outbox {
    &self.outbox
  }

  pub(crate) fn progress(&self, message: String) {
    self.report(lsp::WorkDoneProgressReport {
      cancellable: None,
      message:     Some(message),
      percentage:  None,
    });
  }

  pub(crate) fn end(&self, message: String) {
    self.report(lsp::WorkDoneProgressEnd {
      message: Some(message),
    });
  }

  /// Ends progress and reports the error unless the user cancelled the command.
  #[must_use]
  pub(crate) fn fail(&self, message: String) -> Error {
    self.end(format!("failed: {message}"));
    if !self.cancel.is_cancelled() {
      self
        .outbox
        .notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
          kind:    lsp::MessageType::Error,
          message: format!("nib: {message}"),
        });
    }
    Error::request_failed(message)
  }

  fn report(&self, value: impl serde::Serialize) {
    if let Some(token) = &self.token {
      self
        .outbox
        .notify::<lsp::ProgressNotification>(lsp::ProgressParams {
          token: token.clone(),
          value: serde_json::to_value(value).unwrap_or_default(),
        });
    }
  }
}
