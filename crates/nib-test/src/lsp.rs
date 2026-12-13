//! Test client for in-process and stdio servers. Each receive has a
//! [`TIMEOUT`] so a silent server cannot hang the test.

use std::{
  collections::{HashMap, VecDeque},
  fs,
  io::{self, BufReader},
  path::{Path, PathBuf},
  process::{Child, Command, Stdio},
  sync::Arc,
  thread::{self, JoinHandle},
  time::{Duration, Instant},
};

use gen_lsp_types as lsp;
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response, ResponseError};
use nib_analysis::{LineIndex, PositionEncoding, nixon::TextSize};
use nib_lsp::{
  BuiltinsSource,
  EvaluationSource,
  InputsSource,
  Lines,
  ServerError,
  ServerOptions,
  convert,
};
use serde_json::{Value, json};

/// Maximum wait for one server message.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// Client capabilities and server settings. Defaults enable snippets and
/// Markdown and use static builtins with no workspace inputs.
#[derive(Clone, Debug)]
#[expect(
  clippy::struct_excessive_bools,
  reason = "independent capabilities, not a state machine"
)]
pub struct ClientOptions {
  /// Encodings in preference order. An empty offer implies UTF-16.
  pub encodings:        Vec<lsp::PositionEncodingKind>,
  /// Whether the client pulls diagnostics instead of receiving them.
  pub pull_diagnostics: bool,
  /// Whether the client supports registering file watchers.
  pub watch_files:      bool,
  pub folders:          Vec<PathBuf>,
  /// Whether completion items may be snippets.
  pub snippets:         bool,
  /// Whether documentation and hovers may be Markdown.
  pub markdown:         bool,
  pub server:           ServerOptions,
}

impl Default for ClientOptions {
  fn default() -> Self {
    Self {
      encodings:        Vec::new(),
      pull_diagnostics: false,
      watch_files:      false,
      folders:          Vec::new(),
      snippets:         true,
      markdown:         true,
      server:           ServerOptions {
        builtins: BuiltinsSource::Static,
        inputs: InputsSource::None,
        evaluation: EvaluationSource::Off,
        ..ServerOptions::default()
      },
    }
  }
}

enum Server {
  Thread(JoinHandle<Result<(), ServerError>>),
  Process(Process),
}

struct Process {
  child: Child,
  pipes: Vec<JoinHandle<io::Result<()>>>,
}

impl Drop for Process {
  fn drop(&mut self) {
    // Also reap a server on a failed handshake, timeout or test panic.
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

impl Process {
  fn finish(mut self) -> Result<(), String> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
      if let Some(status) = self.child.try_wait().map_err(|e| e.to_string())? {
        if !status.success() {
          return Err(format!("nib lsp exited with {status}"));
        }
        break;
      }
      if Instant::now() >= deadline {
        return Err("nib lsp did not exit".into());
      }
      thread::sleep(Duration::from_millis(10));
    }
    for pipe in self.pipes.drain(..) {
      pipe
        .join()
        .map_err(|_| "stdio thread panicked")?
        .map_err(|e| e.to_string())?;
    }
    Ok(())
  }
}

/// A client connected to a running server.
pub struct TestClient {
  connection:      Connection,
  server:          Option<Server>,
  next_id:         i32,
  inbox:           VecDeque<Notification>,
  responses:       HashMap<RequestId, Response>,
  pub initialized: lsp::InitializeResult,
  /// The negotiated position encoding.
  pub encoding:    PositionEncoding,
  /// Whether diagnostics are pulled.
  pub pull:        bool,
  /// Server requests in arrival order, answered from `answers` or with `null`.
  pub received:    Vec<Request>,
  /// Responses keyed by request method.
  pub answers:     HashMap<String, Value>,
  /// Response IDs in arrival order.
  pub answered:    Vec<RequestId>,
}

impl TestClient {
  /// Starts an in-process server and completes the handshake.
  pub fn start(options: &ClientOptions) -> Result<Self, String> {
    let (client, server) = Connection::memory();
    let server_options = options.server.clone();
    let handle = thread::Builder::new()
      .name("nib-lsp under test".to_owned())
      .spawn(move || nib_lsp::run(server, server_options))
      .map_err(|error| format!("starting the server: {error}"))?;
    Self::connect(options, client, Server::Thread(handle))
  }

  /// Starts `command` over stdio and completes the handshake. The command
  /// environment supplies server settings.
  pub fn stdio(options: &ClientOptions, command: &mut Command) -> Result<Self, String> {
    let child = command
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .spawn()
      .map_err(|e| format!("starting nib: {e}"))?;
    let mut process = Process {
      child,
      pipes: Vec::new(),
    };
    let mut input = process.child.stdin.take().ok_or("missing stdin")?;
    let mut output = BufReader::new(process.child.stdout.take().ok_or("missing stdout")?);
    let (client, server) = Connection::memory();
    process.pipes.push(thread::spawn(move || {
      for message in server.receiver {
        message.write(&mut input)?;
      }
      Ok(())
    }));
    process.pipes.push(thread::spawn(move || {
      while let Some(message) = Message::read(&mut output)? {
        if server.sender.send(message).is_err() {
          break;
        }
      }
      Ok(())
    }));
    Self::connect(options, client, Server::Process(process))
  }

  fn connect(options: &ClientOptions, client: Connection, server: Server) -> Result<Self, String> {
    let mut this = Self {
      connection:  client,
      server:      Some(server),
      next_id:     0,
      inbox:       VecDeque::new(),
      responses:   HashMap::new(),
      initialized: lsp::InitializeResult {
        capabilities: lsp::ServerCapabilities::default(),
        server_info:  None,
      },
      encoding:    PositionEncoding::Utf16,
      pull:        options.pull_diagnostics,
      received:    Vec::new(),
      answers:     HashMap::new(),
      answered:    Vec::new(),
    };
    let params = initialize_params(options);
    let result = this
      .request::<lsp::InitializeRequest>(params)
      .map_err(|error| format!("initialize failed: {}", error.message))?;
    this.encoding = result
      .capabilities
      .position_encoding
      .as_ref()
      .map_or(Some(PositionEncoding::Utf16), convert::encoding_from_lsp)
      .ok_or("the server chose an unknown position encoding")?;
    this.initialized = result;
    this.notify::<lsp::InitializedNotification>(lsp::InitializedParams {});
    Ok(this)
  }

  /// Sends a request and returns its id without waiting.
  pub fn send_request<R: lsp::Request>(&mut self, params: R::Params) -> RequestId {
    self.next_id += 1;
    let id = RequestId::from(self.next_id);
    let request = Request::new(id.clone(), R::METHOD.as_str().to_owned(), params);
    // A closed channel surfaces when the caller waits for the response.
    let _ = self.connection.sender.send(request.into());
    id
  }

  /// Waits for the answer to the request `id`.
  pub fn response(&mut self, id: &RequestId) -> Result<Response, String> {
    loop {
      if let Some(response) = self.responses.remove(id) {
        return Ok(response);
      }
      self.receive()?;
    }
  }

  /// Sends a request and waits for its result.
  pub fn request<R: lsp::Request>(
    &mut self,
    params: R::Params,
  ) -> Result<R::Result, ResponseError> {
    let id = self.send_request::<R>(params);
    let response = self.response(&id).map_err(client_error)?;
    let value = response.response_result?;
    serde_json::from_value(value)
      .map_err(|error| client_error(format!("{}: malformed result: {error}", R::METHOD.as_str())))
  }

  pub fn notify<N: lsp::Notification>(&self, params: N::Params) {
    let notification = Notification::new(N::METHOD.as_str().to_owned(), params);
    let _ = self.connection.sender.send(notification.into());
  }

  /// Opens `path` with its contents on disk as version 1.
  pub fn open(&self, path: &Path) -> Result<lsp::Uri, String> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let uri = convert::path_to_uri(path);
    self.open_text(&uri, &text, 1);
    Ok(uri)
  }

  /// Opens `uri` as a Nix document with `text`.
  pub fn open_text(&self, uri: &lsp::Uri, text: &str, version: i32) {
    self.notify::<lsp::DidOpenTextDocumentNotification>(lsp::DidOpenTextDocumentParams {
      text_document: lsp::TextDocumentItem {
        uri: uri.clone(),
        language_id: lsp::LanguageKind::Custom("nix".into()),
        version,
        text: text.to_owned(),
      },
    });
  }

  /// Replaces `range` of `uri` with `text` as `version`.
  pub fn change(&self, uri: &lsp::Uri, version: i32, range: lsp::Range, text: &str) {
    self.notify::<lsp::DidChangeTextDocumentNotification>(lsp::DidChangeTextDocumentParams {
      text_document:   lsp::VersionedTextDocumentIdentifier {
        version,
        text_document_identifier: lsp::TextDocumentIdentifier { uri: uri.clone() },
      },
      content_changes: vec![
        lsp::TextDocumentContentChangeEvent::TextDocumentContentChangePartial(
          lsp::TextDocumentContentChangePartial {
            range,
            text: text.to_owned(),
            ..lsp::TextDocumentContentChangePartial::default()
          },
        ),
      ],
    });
  }

  pub fn close(&self, uri: &lsp::Uri) {
    self.notify::<lsp::DidCloseTextDocumentNotification>(lsp::DidCloseTextDocumentParams {
      text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
    });
  }

  /// Takes the first matching notification, leaving others buffered.
  pub fn next_notification<N: lsp::Notification>(
    &mut self,
    matches: impl Fn(&N::Params) -> bool,
  ) -> Result<N::Params, String> {
    let method = N::METHOD.as_str();
    let mut searched = 0;
    loop {
      while searched < self.inbox.len() {
        let candidate = &self.inbox[searched];
        if candidate.method == method
          && let Ok(params) = serde_json::from_value::<N::Params>(candidate.params.clone())
          && matches(&params)
        {
          self.inbox.remove(searched);
          return Ok(params);
        }
        searched += 1;
      }
      self.receive()?;
    }
  }

  /// Drains buffered notifications of type `N` without waiting.
  pub fn take_notifications<N: lsp::Notification>(&mut self) -> Vec<N::Params> {
    let method = N::METHOD.as_str();
    let (taken, kept): (Vec<_>, Vec<_>) = self
      .inbox
      .drain(..)
      .partition(|notification| notification.method == method);
    self.inbox = kept.into();
    taken
      .into_iter()
      .filter_map(|notification| serde_json::from_value(notification.params).ok())
      .collect()
  }

  /// Waits for the next published diagnostics of `uri`.
  pub fn next_publish(&mut self, uri: &lsp::Uri) -> Result<lsp::PublishDiagnosticsParams, String> {
    self.next_notification::<lsp::PublishDiagnosticsNotification>(|params| params.uri == *uri)
  }

  /// Pulls current diagnostics or waits for a publication matching `uri` and
  /// `version`.
  pub fn diagnostics(
    &mut self,
    uri: &lsp::Uri,
    version: i32,
  ) -> Result<Vec<lsp::Diagnostic>, String> {
    if self.pull {
      return self.pull_diagnostics(uri);
    }
    self
      .next_notification::<lsp::PublishDiagnosticsNotification>(|params| {
        params.uri == *uri && params.version == Some(version)
      })
      .map(|params| params.diagnostics)
  }

  /// Sends JSON parameters so callers can omit optional fields such as progress
  /// tokens.
  pub fn request_json<R: lsp::Request>(
    &mut self,
    params: Value,
  ) -> Result<R::Result, ResponseError> {
    let params = serde_json::from_value(params).map_err(|error| {
      client_error(format!("{}: malformed params: {error}", R::METHOD.as_str()))
    })?;
    self.request::<R>(params)
  }

  pub fn pull_diagnostics(&mut self, uri: &lsp::Uri) -> Result<Vec<lsp::Diagnostic>, String> {
    let report = self
      .request_json::<lsp::DocumentDiagnosticRequest>(json!({ "textDocument": { "uri": uri } }))
      .map_err(|error| error.message)?;
    match report {
      lsp::DocumentDiagnosticReport::RelatedFullDocumentDiagnosticReport(full) => {
        Ok(full.full_document_diagnostic_report.items)
      },
      lsp::DocumentDiagnosticReport::RelatedUnchangedDocumentDiagnosticReport(_) => {
        Err("the server reported unchanged diagnostics without a previous result".to_owned())
      },
    }
  }

  /// Requests the code actions of `range` in `uri`, limited to `only`.
  pub fn code_actions(
    &mut self,
    uri: &lsp::Uri,
    range: lsp::Range,
    only: Option<&[lsp::CodeActionKind]>,
  ) -> Result<Vec<lsp::CodeAction>, ResponseError> {
    let actions = self.request_json::<lsp::CodeActionRequest>(json!({
      "textDocument": { "uri": uri },
      "range": range,
      "context": { "diagnostics": [], "only": only },
    }))?;
    Ok(
      actions
        .into_iter()
        .flatten()
        .filter_map(|action| {
          match action {
            lsp::CodeActionResponse::CodeAction(action) => Some(action),
            lsp::CodeActionResponse::Command(_) => None,
          }
        })
        .collect(),
    )
  }

  /// Waits until the server logs that it switched to resolved builtins.
  pub fn wait_for_builtins(&mut self) -> Result<lsp::LogMessageParams, String> {
    self.next_notification::<lsp::LogMessageNotification>(|params| {
      params.message.contains(" builtins from ")
    })
  }

  /// Waits for workspace indexing to finish before cross-file requests.
  pub fn wait_for_index(&mut self) -> Result<lsp::LogMessageParams, String> {
    self.next_notification::<lsp::LogMessageNotification>(|params| {
      params.message.starts_with("nib: indexed ")
    })
  }

  /// Waits for the server to log that folder inputs are ready.
  pub fn wait_for_inputs(&mut self) -> Result<lsp::LogMessageParams, String> {
    self.next_notification::<lsp::LogMessageNotification>(|params| {
      params.message.contains("inputs of ")
    })
  }

  pub fn completion(
    &mut self,
    uri: &lsp::Uri,
    position: lsp::Position,
  ) -> Result<Vec<lsp::CompletionItem>, ResponseError> {
    Ok(
      match self.request_json::<lsp::CompletionRequest>(at(uri, position))? {
        None => Vec::new(),
        Some(lsp::CompletionResponse::CompletionItemList(items)) => items,
        Some(lsp::CompletionResponse::CompletionList(list)) => list.items,
      },
    )
  }

  pub fn hover(
    &mut self,
    uri: &lsp::Uri,
    position: lsp::Position,
  ) -> Result<Option<lsp::Hover>, ResponseError> {
    self.request_json::<lsp::HoverRequest>(at(uri, position))
  }

  pub fn signature_help(
    &mut self,
    uri: &lsp::Uri,
    position: lsp::Position,
  ) -> Result<Option<lsp::SignatureHelp>, ResponseError> {
    self.request_json::<lsp::SignatureHelpRequest>(at(uri, position))
  }

  /// Returns `text` with its line table in the negotiated encoding.
  #[must_use]
  pub fn lines(&self, text: &str) -> Lines {
    Lines::new(
      Arc::from(text),
      Arc::new(LineIndex::new(text)),
      self.encoding,
    )
  }

  /// Shuts the server down and waits for it to stop.
  pub fn shutdown(mut self) -> Result<(), String> {
    self
      .request::<lsp::ShutdownRequest>(())
      .map_err(|error| error.message)?;
    self.exit()
  }

  /// Sends `exit` after a caller-initiated `shutdown` and waits for
  /// termination.
  pub fn exit(mut self) -> Result<(), String> {
    self.notify::<lsp::ExitNotification>(());
    let handle = match self.server.take().ok_or("the server was already stopped")? {
      Server::Thread(handle) => handle,
      Server::Process(process) => {
        drop(self.connection.sender);
        return process.finish();
      },
    };
    match handle.join() {
      Ok(Ok(())) => Ok(()),
      Ok(Err(error)) => Err(format!("the server failed: {error}")),
      Err(_) => Err("the server panicked".to_owned()),
    }
  }

  fn receive(&mut self) -> Result<(), String> {
    let message = self
      .connection
      .receiver
      .recv_timeout(TIMEOUT)
      .map_err(|error| format!("waiting for the server: {error}"))?;
    match message {
      Message::Request(request) => {
        let result = self
          .answers
          .get(&request.method)
          .cloned()
          .unwrap_or(Value::Null);
        let _ = self
          .connection
          .sender
          .send(Response::new_ok(request.id.clone(), result).into());
        self.received.push(request);
      },
      Message::Response(response) => {
        self.answered.push(response.id.clone());
        self.responses.insert(response.id.clone(), response);
      },
      Message::Notification(notification) => self.inbox.push_back(notification),
    }
    Ok(())
  }
}

/// Finds the first line containing `needle` and every string in `also`.
/// Returns the UTF-8 position `shift` bytes past the start of `needle`.
#[must_use]
pub fn find_position(
  text: &str,
  needle: &str,
  shift: usize,
  also: &[&str],
) -> Option<lsp::Position> {
  text.lines().enumerate().find_map(|(line, content)| {
    let column = content.find(needle)?;
    also
      .iter()
      .all(|other| content.contains(other))
      .then_some(())?;
    Some(lsp::Position {
      line:      u32::try_from(line).ok()?,
      character: u32::try_from(column + shift).ok()?,
    })
  })
}

/// Builds JSON request parameters for a document position.
#[must_use]
pub fn at(uri: &lsp::Uri, position: lsp::Position) -> Value {
  json!({ "textDocument": { "uri": uri }, "position": position })
}

const fn client_error(message: String) -> ResponseError {
  ResponseError {
    code: lsp_server::ErrorCode::InternalError as i32,
    message,
    data: None,
  }
}

fn initialize_params(options: &ClientOptions) -> lsp::InitializeParams {
  let folders = options
    .folders
    .iter()
    .map(|folder| {
      lsp::WorkspaceFolder {
        uri:  convert::path_to_uri(folder),
        name: folder.to_string_lossy().into_owned(),
      }
    })
    .collect::<Vec<_>>();
  let formats = if options.markdown {
    vec![lsp::MarkupKind::Markdown, lsp::MarkupKind::PlainText]
  } else {
    vec![lsp::MarkupKind::PlainText]
  };
  let capabilities = lsp::ClientCapabilities {
    general: Some(lsp::GeneralClientCapabilities {
      position_encodings: (!options.encodings.is_empty()).then(|| options.encodings.clone()),
      ..lsp::GeneralClientCapabilities::default()
    }),
    text_document: Some(lsp::TextDocumentClientCapabilities {
      diagnostic: options
        .pull_diagnostics
        .then(lsp::DiagnosticClientCapabilities::default),
      // Require the server to split multiline tokens.
      definition: Some(lsp::DefinitionClientCapabilities {
        dynamic_registration: None,
        link_support:         Some(true),
      }),
      document_symbol: Some(lsp::DocumentSymbolClientCapabilities {
        hierarchical_document_symbol_support: Some(true),
        ..lsp::DocumentSymbolClientCapabilities::default()
      }),
      semantic_tokens: Some(lsp::SemanticTokensClientCapabilities {
        multiline_token_support: Some(false),
        ..lsp::SemanticTokensClientCapabilities::default()
      }),
      completion: Some(lsp::CompletionClientCapabilities {
        completion_item: Some(lsp::ClientCompletionItemOptions {
          snippet_support: Some(options.snippets),
          documentation_format: Some(formats.clone()),
          ..lsp::ClientCompletionItemOptions::default()
        }),
        ..lsp::CompletionClientCapabilities::default()
      }),
      hover: Some(lsp::HoverClientCapabilities {
        dynamic_registration: None,
        content_format:       Some(formats),
      }),
      ..lsp::TextDocumentClientCapabilities::default()
    }),
    workspace: Some(lsp::WorkspaceClientCapabilities {
      did_change_watched_files: Some(lsp::DidChangeWatchedFilesClientCapabilities {
        dynamic_registration:     Some(options.watch_files),
        relative_pattern_support: None,
      }),
      diagnostics: Some(lsp::DiagnosticWorkspaceClientCapabilities {
        refresh_support: Some(true),
      }),
      workspace_folders: Some(true),
      workspace_edit: Some(lsp::WorkspaceEditClientCapabilities {
        document_changes: Some(true),
        resource_operations: Some(vec![
          lsp::ResourceOperationKind::Create,
          lsp::ResourceOperationKind::Rename,
          lsp::ResourceOperationKind::Delete,
        ]),
        ..lsp::WorkspaceEditClientCapabilities::default()
      }),
      inlay_hint: Some(lsp::InlayHintWorkspaceClientCapabilities {
        refresh_support: Some(true),
      }),
      ..lsp::WorkspaceClientCapabilities::default()
    }),
    window: Some(lsp::WindowClientCapabilities {
      work_done_progress: Some(true),
      show_message: Some(lsp::ShowMessageRequestClientCapabilities::default()),
      ..lsp::WindowClientCapabilities::default()
    }),
    ..lsp::ClientCapabilities::default()
  };
  lsp::InitializeParams {
    capabilities,
    workspace_folders_initialize_params: lsp::WorkspaceFoldersInitializeParams {
      workspace_folders: Some(lsp::WorkspaceFolders::WorkspaceFolderList(folders)),
    },
    ..lsp::InitializeParams::default()
  }
}

/// Applies protocol edits using `encoding` for column offsets.
pub fn apply_edits(
  text: &str,
  edits: &[lsp::TextEdit],
  encoding: PositionEncoding,
) -> Result<String, String> {
  let lines = Lines::new(Arc::from(text), Arc::new(LineIndex::new(text)), encoding);
  let edits = edits
    .iter()
    .map(|edit| {
      lines
        .text_range(edit.range)
        .map(|range| nib_lint::TextEdit::replace(range, edit.new_text.clone()))
        .map_err(|error| error.message)
    })
    .collect::<Result<Vec<_>, _>>()?;
  nib_lint::edit::apply(text, &edits)
    .ok_or_else(|| "edits overlap, start at the same offset or leave the text".to_owned())
}

/// Returns the edits of `action` for `uri`.
#[must_use]
pub fn action_edits(action: &lsp::CodeAction, uri: &lsp::Uri) -> Vec<lsp::TextEdit> {
  action
    .edit
    .as_ref()
    .and_then(|edit| edit.changes.as_ref())
    .and_then(|changes| changes.get(uri))
    .cloned()
    .unwrap_or_default()
}

/// Formats a position as one-based `line:column` in characters, regardless of
/// encoding.
#[must_use]
pub fn show_position(lines: &Lines, position: lsp::Position) -> String {
  let offset = lines.offset(position).map_or(0, TextSize::as_usize);
  let text = lines.text();
  let line_start = lines
    .index()
    .line_start(position.line)
    .map_or(text.len(), TextSize::as_usize);
  let column = text
    .get(line_start..offset.max(line_start))
    .map_or(0, |prefix| prefix.chars().count());
  format!("{}:{}", position.line + 1, column + 1)
}

/// Returns `range` as `start-end` in [`show_position`]'s notation.
#[must_use]
pub fn show_range(lines: &Lines, range: lsp::Range) -> String {
  format!(
    "{}-{}",
    show_position(lines, range.start),
    show_position(lines, range.end)
  )
}

/// Renders an error response in a snapshot.
#[must_use]
pub fn show_error(error: &ResponseError) -> String {
  format!("error {}: {}\n", error.code, error.message)
}
