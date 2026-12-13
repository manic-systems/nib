use std::{
  collections::HashMap,
  panic::{AssertUnwindSafe, catch_unwind},
};

use gen_lsp_types::{self as lsp, Request};
use serde_json::Value;

use crate::{Error, Snapshot};

/// Each registered handler runs on a worker with its own snapshot.
pub(crate) trait Handler {
  type Request: Request;

  /// Wait for indexing up to the server deadline. After a timeout,
  /// check `Snapshot::indexed` before relying on complete results.
  const NEEDS_INDEX: bool = false;

  fn capabilities(client: &crate::Client, capabilities: &mut lsp::ServerCapabilities);

  /// Returns the response or the error to send to the client. The dispatcher
  /// handles salsa cancellation.
  fn handle(
    snapshot: Snapshot,
    params: <Self::Request as Request>::Params,
  ) -> Result<<Self::Request as Request>::Result, Error>;
}

/// A handler with its types erased to JSON.
type Erased = fn(Snapshot, Value) -> Result<Value, Error>;

#[derive(Clone, Copy)]
pub(crate) struct Route {
  pub handle:      Erased,
  pub needs_index: bool,
}

pub(crate) struct Registry {
  client:       crate::Client,
  handlers:     HashMap<&'static str, Route>,
  capabilities: lsp::ServerCapabilities,
}

impl Registry {
  #[must_use]
  pub(crate) fn new(client: crate::Client) -> Self {
    Self {
      client,
      handlers: HashMap::new(),
      capabilities: lsp::ServerCapabilities::default(),
    }
  }

  pub(crate) fn add<H: Handler>(&mut self) {
    H::capabilities(&self.client, &mut self.capabilities);
    self.handlers.insert(H::Request::METHOD.as_str(), Route {
      handle:      erased::<H>,
      needs_index: H::NEEDS_INDEX,
    });
  }

  #[must_use]
  pub(crate) const fn capabilities(&self) -> &lsp::ServerCapabilities {
    &self.capabilities
  }

  #[must_use]
  pub(crate) fn get(&self, method: &str) -> Option<Route> {
    self.handlers.get(method).copied()
  }
}

fn erased<H: Handler>(snapshot: Snapshot, params: Value) -> Result<Value, Error> {
  let params =
    serde_json::from_value(params).map_err(|error| Error::invalid_params(error.to_string()))?;
  let result = H::handle(snapshot, params)?;
  serde_json::to_value(result).map_err(|error| Error::internal(error.to_string()))
}

/// Maps salsa cancellation to a request error. Isolates other panics as
/// internal errors so the server can keep processing requests.
pub(crate) fn catch_cancellation<T>(task: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
  match catch_unwind(AssertUnwindSafe(task)) {
    Ok(result) => result,
    Err(payload) => {
      match payload.downcast::<salsa::Cancelled>() {
        Ok(cancelled) => {
          match *cancelled {
            salsa::Cancelled::Local => Err(Error::cancelled()),
            _ => Err(Error::content_modified()),
          }
        },
        Err(payload) => {
          let message = payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown cause".to_owned());
          Err(Error::internal(format!("nib panicked: {message}")))
        },
      }
    },
  }
}
