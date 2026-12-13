//! Nix language server for one client. See [`run_stdio`] and [`run`].
//!
//! The main loop owns the database and applies notifications in order.
//! Each request runs on a worker with a cloned database handle. A write
//! cancels queries and waits for all clones to drop. Workers unwind at
//! the next salsa cancellation check and return `ContentModified`.
//!
//! Client cancellation (`$/cancelRequest`) signals only the named worker.
//! The main loop replies `RequestCancelled` immediately and discards any
//! late result. It cancels queued and running requests before replying
//! to `shutdown`.
//!
//! Open buffers override disk contents until closed. The server loads
//! other files on demand and reloads them on watcher events. It publishes
//! diagnostics only for the current revision and retries if a write to
//! another file interrupted analysis.

mod builtins;
mod config;
pub mod convert;
mod error;
mod evaluation;
mod handlers;
mod ide;
mod index;
mod inputs;
mod registry;
mod server;
mod snapshot;
mod worker;

pub use builtins::{BuiltinsSource, GivenBuiltins};
pub use convert::Lines;
pub use error::{Error, ServerError};
pub use evaluation::{EvaluationSource, GivenEvaluation};
pub use handlers::code_action::FIX_ALL;
pub use inputs::InputsSource;
pub use lsp_server::Connection;
pub(crate) use registry::{Handler, Registry};
pub use server::run;
pub(crate) use snapshot::{Client, Document, Snapshot};

/// Server settings supplied by the caller.
#[derive(Clone, Debug, Default)]
pub struct ServerOptions {
  /// Restrict linting to these rules or categories plus syntax rules.
  /// Overrides the selection in `nib.toml`, like `nib check --only`.
  pub only:        Option<Vec<String>>,
  /// Builtin source. Defaults to the configured Nix binary.
  pub builtins:    BuiltinsSource,
  /// Input source. Defaults to discovery in each workspace folder.
  pub inputs:      InputsSource,
  /// Configuration source. Defaults to per-folder evaluation when enabled.
  pub evaluation:  EvaluationSource,
  /// Fixed time for time-sensitive results such as lock ages.
  /// Defaults to the system clock.
  pub clock:       Option<std::time::SystemTime>,
  /// User configuration files in increasing precedence, below `nib.toml`.
  /// Defaults to none. [`run_stdio`] uses [`nib_analysis::config::user_files`].
  pub user_config: Vec<std::path::PathBuf>,
}

/// Serves one client over stdin and stdout using the user configuration.
///
/// Waits for the transport threads to finish before returning.
///
/// # Errors
///
/// Returns a [`ServerError`] if [`run`] or stdio transport fails.
///
/// # Panics
///
/// Panics if a joined transport thread panicked, a transport thread
/// cannot start, or the handshake loses its outgoing channel while replying.
pub fn run_stdio() -> Result<(), ServerError> {
  let (connection, io_threads) = Connection::stdio();
  let options = ServerOptions {
    user_config: nib_analysis::config::user_files(),
    ..ServerOptions::default()
  };
  let result = run(connection, options);
  // The writer thread flushes the last answers once the connection is
  // dropped by `run`.
  io_threads.join()?;
  result
}
