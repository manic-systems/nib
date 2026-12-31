//! Dynamic `workspace/didChangeWatchedFiles` registrations.

use std::path::{Path, PathBuf};

use gen_lsp_types::{self as lsp, Notification as _};

use crate::{convert::path_to_uri, snapshot::Outbox};

/// Registration id of the workspace file watchers.
const WORKSPACE_WATCH_ID: &str = "nib-watch-workspace";

/// Registers watchers for workspace inputs and configuration files.
pub(crate) fn register_workspace(outbox: &Outbox) {
  let patterns = nib_eval::fingerprint::INPUT_EXTENSIONS
    .iter()
    .map(|extension| format!("**/*.{extension}"))
    .chain(
      nib_eval::inputs::watched_files()
        .filter(|name| !nib_eval::fingerprint::is_input(Path::new(name)))
        .map(|name| format!("**/{name}")),
    );
  let watchers = patterns
    .map(|pattern| {
      lsp::FileSystemWatcher {
        glob_pattern: lsp::GlobPattern::Pattern(pattern),
        kind:         None,
      }
    })
    .collect::<Vec<_>>();
  register_set(outbox, WORKSPACE_WATCH_ID.to_owned(), watchers);
}

/// Keeps dynamic watchers for configuration files outside the workspace in
/// sync with the current file list.
#[derive(Default)]
pub(crate) struct ConfigWatchers {
  id:         Option<String>,
  generation: u64,
  files:      Vec<PathBuf>,
}

impl ConfigWatchers {
  /// Updates the registered outside-file watchers if `files` or the existence
  /// of their directories changed.
  ///
  /// Skips files whose directory does not exist. Clients cannot watch a missing
  /// directory, and watching an ancestor instead can make them watch everything
  /// below it, such as all of `/nix`.
  pub(crate) fn sync(&mut self, mut files: Vec<PathBuf>, outbox: &Outbox) {
    files.retain(|file| file.is_absolute() && file.parent().is_some_and(Path::is_dir));
    if files == self.files {
      return;
    }
    if let Some(id) = self.id.take() {
      outbox.request::<lsp::UnregistrationRequest>(lsp::UnregistrationParams {
        unregisterations: vec![lsp::Unregistration {
          id,
          method: lsp::DidChangeWatchedFilesNotification::METHOD
            .as_str()
            .to_owned(),
        }],
      });
    }
    let watchers = files
      .iter()
      .filter_map(|file| {
        let base = file.parent()?;
        let name = file.file_name()?.to_str()?;
        Some(lsp::FileSystemWatcher {
          glob_pattern: lsp::GlobPattern::RelativePattern(lsp::RelativePattern::new(
            path_to_uri(base).into(),
            name.to_owned(),
          )),
          kind:         None,
        })
      })
      .collect::<Vec<_>>();
    self.files = files;
    if watchers.is_empty() {
      return;
    }
    self.generation += 1;
    let id = format!("nib-watch-config-{}", self.generation);
    register_set(outbox, id.clone(), watchers);
    self.id = Some(id);
  }
}

fn register_set(outbox: &Outbox, id: String, watchers: Vec<lsp::FileSystemWatcher>) {
  let options = lsp::DidChangeWatchedFilesRegistrationOptions { watchers };
  let Ok(options) = serde_json::to_value(options) else {
    return;
  };
  outbox.request::<lsp::RegistrationRequest>(lsp::RegistrationParams {
    registrations: vec![lsp::Registration {
      id,
      method: lsp::DidChangeWatchedFilesNotification::METHOD
        .as_str()
        .to_owned(),
      register_options: Some(options),
    }],
  });
}
