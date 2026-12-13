use lsp_server::{ErrorCode, ResponseError};

/// JSON-RPC error returned to the client for a failed request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Error {
  /// The JSON-RPC error code.
  pub code:    i32,
  pub message: String,
}

impl Error {
  /// Creates a request error with the given code and message.
  #[must_use]
  pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
    Self {
      code:    code as i32,
      message: message.into(),
    }
  }

  /// Reports invalid parameters, such as an out-of-bounds position.
  #[must_use]
  pub fn invalid_params(message: impl Into<String>) -> Self {
    Self::new(ErrorCode::InvalidParams, message)
  }

  /// Reports a valid request that failed, such as a formatter error.
  #[must_use]
  pub fn request_failed(message: impl Into<String>) -> Self {
    Self::new(ErrorCode::RequestFailed, message)
  }

  /// Rejects a stale result after a document change.
  #[must_use]
  pub fn content_modified() -> Self {
    Self::new(ErrorCode::ContentModified, "the document changed")
  }

  /// Reports request cancellation.
  #[must_use]
  pub fn cancelled() -> Self {
    Self::new(ErrorCode::RequestCanceled, "the request was cancelled")
  }

  /// Returns whether the code is `ContentModified` or `RequestCanceled`.
  #[must_use]
  pub const fn is_cancellation(&self) -> bool {
    self.code == ErrorCode::ContentModified as i32 || self.code == ErrorCode::RequestCanceled as i32
  }

  /// Reports an internal server failure.
  #[must_use]
  pub fn internal(message: impl Into<String>) -> Self {
    Self::new(ErrorCode::InternalError, message)
  }
}

impl From<Error> for ResponseError {
  fn from(error: Error) -> Self {
    Self {
      code:    error.code,
      message: error.message,
      data:    None,
    }
  }
}

/// Failure during initialisation, transport or shutdown.
#[derive(Debug, flub::Error)]
pub enum ServerError {
  /// The connection broke or the client broke the protocol.
  #[error("protocol error")]
  Protocol(#[from] lsp_server::ProtocolError),
  /// The `initialize` parameters could not be read.
  #[error("reading the initialize parameters")]
  Initialize(#[source] serde_json::Error),
  /// The client sent `exit` without `shutdown` first, or disconnected.
  #[error("the client exited without shutting the server down")]
  NoShutdown,
  /// The stdio threads failed.
  #[error("stdio transport")]
  Io(#[from] std::io::Error),
}
