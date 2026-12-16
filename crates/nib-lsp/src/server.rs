use std::{
  collections::{HashMap, HashSet},
  path::{Path, PathBuf},
  sync::{Arc, atomic::AtomicI32},
  thread,
  time::{Duration, Instant, SystemTime},
};

use crossbeam_channel::{Receiver, Sender};
use gen_lsp_types::{self as lsp, Notification as _, Request as _};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use nib_analysis::{Database, PositionEncoding};
use nib_config::{self as config, EditorSettings};
use salsa::{CancellationToken, Database as _};

use crate::{
  Client,
  Document,
  Error,
  Registry,
  ServerError,
  ServerOptions,
  Snapshot,
  builtins::{Builtins, Resolved},
  config::{Broken, Configs},
  convert::{
    apply_changes,
    database_path,
    encoding_from_lsp,
    encoding_to_lsp,
    path_to_uri,
    uri_to_path,
  },
  evaluation::{self, Evaluations},
  handlers::{self, diagnostic::document_diagnostics},
  index,
  inputs::{Discovered, Inputs},
  registry::catch_cancellation,
  snapshot::Outbox,
  worker::{Question, Update},
};

/// After this deadline, dispatch even if the index is incomplete.
const INDEX_WAIT: Duration = Duration::from_secs(30);
/// Registration id of the workspace file watchers.
const WORKSPACE_WATCH_ID: &str = "nib-watch-workspace";

fn affects_inputs(path: &Path) -> bool {
  path
    .file_name()
    .is_some_and(|name| nib_eval::inputs::watched_files().any(|file| name == file))
}

/// Serves one client on `connection` through shutdown and exit.
///
/// Sends completed responses and cancels outstanding work before
/// acknowledging `shutdown`.
///
/// # Errors
///
/// Returns [`ServerError`] if the initialisation handshake or JSON
/// conversion fails, the connection closes before `exit`, or the client
/// sends `exit` without first requesting `shutdown`.
///
/// # Panics
///
/// Panics if the outgoing channel closes while the handshake sends a reply.
pub fn run(connection: Connection, options: ServerOptions) -> Result<(), ServerError> {
  let (id, params) = connection.initialize_start()?;
  let params =
    serde_json::from_value::<lsp::InitializeParams>(params).map_err(ServerError::Initialize)?;
  let client = negotiate(&params.capabilities);
  let mut registry = Registry::new(client);
  handlers::register(&mut registry);
  let result = lsp::InitializeResult {
    capabilities: capabilities(&registry, client),
    server_info:  Some(lsp::ServerInfo {
      name:    "nib".to_owned(),
      version: Some(env!("CARGO_PKG_VERSION").to_owned()),
    }),
  };
  let result = serde_json::to_value(result).map_err(ServerError::Initialize)?;
  connection.initialize_finish(id, result)?;
  let configs = Configs::new(
    workspace_folders(&params),
    options.user_config.clone(),
    options.only.clone(),
  );
  let mut server = Server::new(connection, client, registry, configs, options);
  // Changes after startup arrive with `workspace/didChangeConfiguration`.
  let _ = server.apply_settings(params.initialization_options.unwrap_or_default());
  server.run()
}

fn negotiate(capabilities: &lsp::ClientCapabilities) -> Client {
  let offered = capabilities
    .general
    .as_ref()
    .and_then(|general| general.position_encodings.as_deref())
    .unwrap_or_default()
    .iter()
    .filter_map(encoding_from_lsp)
    .collect::<Vec<_>>();
  // UTF-8 matches nib's offsets, so it needs no column counting; UTF-32
  // is still cheaper to count than UTF-16, which every client supports.
  let encoding = [PositionEncoding::Utf8, PositionEncoding::Utf32]
    .into_iter()
    .find(|encoding| offered.contains(encoding))
    .unwrap_or(PositionEncoding::Utf16);
  let workspace = capabilities.workspace.as_ref();
  let text = capabilities.text_document.as_ref();
  let window = capabilities.window.as_ref();
  let completion_item = text
    .and_then(|text| text.completion.as_ref())
    .and_then(|completion| completion.completion_item.as_ref());
  let markdown = |formats: Option<&Vec<lsp::MarkupKind>>| {
    formats.is_some_and(|formats| formats.contains(&lsp::MarkupKind::Markdown))
  };
  let workspace_edit = workspace.and_then(|workspace| workspace.workspace_edit.as_ref());
  Client {
    definition_links: text
      .and_then(|text| text.definition.as_ref())
      .and_then(|definition| definition.link_support)
      == Some(true),
    nested_symbols: text
      .and_then(|text| text.document_symbol.as_ref())
      .and_then(|symbols| symbols.hierarchical_document_symbol_support)
      == Some(true),
    line_folding_only: text
      .and_then(|text| text.folding_range.as_ref())
      .and_then(|folding| folding.line_folding_only)
      == Some(true),
    encoding,
    pull_diagnostics: text.is_some_and(|text| text.diagnostic.is_some()),
    diagnostics_refresh: workspace
      .and_then(|workspace| workspace.diagnostics.as_ref())
      .and_then(|diagnostics| diagnostics.refresh_support)
      == Some(true),
    watched_files: workspace
      .and_then(|workspace| workspace.did_change_watched_files.as_ref())
      .and_then(|watched| watched.dynamic_registration)
      == Some(true),
    snippets: completion_item.and_then(|item| item.snippet_support) == Some(true),
    completion_markdown: markdown(
      completion_item.and_then(|item| item.documentation_format.as_ref()),
    ),
    hover_markdown: markdown(
      text
        .and_then(|text| text.hover.as_ref())
        .and_then(|hover| hover.content_format.as_ref()),
    ),
    inlay_hint_refresh: workspace
      .and_then(|workspace| workspace.inlay_hint.as_ref())
      .and_then(|hints| hints.refresh_support)
      == Some(true),
    versioned_edits: workspace_edit.is_some_and(|edit| edit.document_changes == Some(true)),
    create_files: workspace_edit.is_some_and(|edit| {
      edit.document_changes == Some(true)
        && edit
          .resource_operations
          .as_ref()
          .is_some_and(|operations| operations.contains(&lsp::ResourceOperationKind::Create))
    }),
    work_done_progress: window.and_then(|window| window.work_done_progress) == Some(true),
    message_requests: window.is_some_and(|window| window.show_message.is_some()),
  }
}

fn capabilities(registry: &Registry, client: Client) -> lsp::ServerCapabilities {
  let mut capabilities = registry.capabilities().clone();
  capabilities.position_encoding = Some(encoding_to_lsp(client.encoding));
  capabilities.text_document_sync = Some(lsp::TextDocumentSync::Options(
    lsp::TextDocumentSyncOptions {
      open_close:           Some(true),
      change:               Some(lsp::TextDocumentSyncKind::Incremental),
      will_save:            None,
      will_save_wait_until: None,
      save:                 Some(lsp::Save::SaveOptions(lsp::SaveOptions {
        include_text: Some(false),
      })),
    },
  ));
  // Handlers may have filled in other workspace options, such as file
  // operations.
  let workspace = capabilities.workspace.get_or_insert({
    lsp::WorkspaceOptions {
      workspace_folders:     None,
      file_operations:       None,
      text_document_content: None,
    }
  });
  workspace.workspace_folders = Some(lsp::WorkspaceFoldersServerCapabilities {
    supported:            Some(true),
    change_notifications: Some(lsp::ChangeNotifications::Bool(true)),
  });
  capabilities
}

fn workspace_folders(params: &lsp::InitializeParams) -> Vec<PathBuf> {
  match &params.workspace_folders_initialize_params.workspace_folders {
    Some(lsp::WorkspaceFolders::WorkspaceFolderList(folders)) => {
      folders
        .iter()
        .filter_map(|folder| uri_to_path(&folder.uri))
        .collect()
    },
    // Clients without workspace folders still send the root.
    #[expect(deprecated, reason = "the fallback for clients without folders")]
    _ => {
      params
        .root_uri
        .as_ref()
        .and_then(uri_to_path)
        .into_iter()
        .collect()
    },
  }
}

pub(crate) enum Event {
  Response(Response),
  /// Diagnostics of one revision of a document were computed, or their
  /// computation was cancelled or failed.
  Diagnostics {
    uri:      lsp::Uri,
    revision: u64,
    result:   Result<Vec<lsp::Diagnostic>, Error>,
  },
  Builtins(Resolved),
  Index(index::Report),
  Inputs(Discovered),
  Evaluation(evaluation::Report),
  Rediscover,
  /// A package operation finished for this revision.
  Package(
    lsp::Uri,
    u64,
    Option<Arc<nib_analysis::packages::Environment>>,
  ),
}

enum Flow {
  Continue,
  Exit,
}

struct Server {
  connection:       Connection,
  client:           Client,
  registry:         Registry,
  db:               Database,
  documents:        Arc<HashMap<lsp::Uri, Document>>,
  configs:          Configs,
  revision:         u64,
  pending:          HashMap<RequestId, Running>,
  /// Commands started from user prompts use their request ID as a progress
  /// token and have no client waiting for a reply.
  started:          HashMap<RequestId, Running>,
  /// The number of the last command in `started`.
  runs:             u64,
  /// Questions asked, by request id, with the commands their answers run.
  questions:        HashMap<RequestId, Vec<lsp::Command>>,
  /// Requests waiting for the workspace index, in arrival order.
  deferred:         Vec<Deferred>,
  sender:           Sender<Event>,
  receiver:         Receiver<Event>,
  shutdown:         bool,
  outgoing:         Arc<AtomicI32>,
  builtins:         Builtins,
  inputs:           Inputs,
  index:            IndexState,
  evaluations:      Evaluations,
  clock:            Option<SystemTime>,
  /// Warnings shown already, each once.
  warned:           HashSet<String>,
  /// Registration id of the outside configuration file watchers, if active.
  config_watch_id:  Option<String>,
  /// Monotonic counter for outside configuration watcher registration ids.
  watch_generation: u64,
}

struct Running {
  /// Unwinds its database queries.
  token:    CancellationToken,
  /// Kills the processes it started, such as a fetch or a build.
  process:  nib_eval::Cancel,
  /// The progress token it was given, through which it can be cancelled.
  progress: Option<lsp::ProgressToken>,
}

impl Running {
  fn cancel(&self) {
    self.token.cancel();
    self.process.cancel();
  }
}

struct Deferred {
  request:  Request,
  /// When it is answered with what is indexed by then.
  deadline: Instant,
}

struct IndexState {
  by_name:    Arc<crate::handlers::completion::ByName>,
  /// The generation of the newest indexing run.
  generation: u64,
  done:       bool,
}

impl Server {
  fn new(
    connection: Connection,
    client: Client,
    registry: Registry,
    configs: Configs,
    options: ServerOptions,
  ) -> Self {
    let (sender, receiver) = crossbeam_channel::unbounded();
    Self {
      connection,
      client,
      registry,
      db: Database::new(),
      documents: Arc::default(),
      configs,
      revision: 0,
      pending: HashMap::new(),
      started: HashMap::new(),
      runs: 0,
      questions: HashMap::new(),
      deferred: Vec::new(),
      sender,
      receiver,
      shutdown: false,
      outgoing: Arc::default(),
      builtins: Builtins::new(options.builtins),
      inputs: Inputs::new(options.inputs),
      index: IndexState {
        by_name:    Arc::default(),
        generation: 0,
        done:       false,
      },
      evaluations: Evaluations::new(options.evaluation),
      clock: options.clock,
      warned: HashSet::new(),
      config_watch_id: None,
      watch_generation: 0,
    }
  }

  fn run(mut self) -> Result<(), ServerError> {
    if self.client.watched_files {
      self.register_workspace_watchers();
      self.refresh_config_watchers();
    }
    self.sync_jobs(true);
    let broken = self.configs.check_workspace();
    self.report(broken);
    self.walk();
    loop {
      let timer = self
        .deferred
        .iter()
        .map(|deferred| deferred.deadline)
        .min()
        .map_or_else(crossbeam_channel::never, crossbeam_channel::at);
      crossbeam_channel::select! {
        recv(self.connection.receiver) -> message => {
          let Ok(message) = message else {
            self.stop_running();
            return Err(ServerError::NoShutdown);
          };
          if matches!(self.message(message), Flow::Exit) {
            self.stop_running();
            return if self.shutdown {
              Ok(())
            } else {
              Err(ServerError::NoShutdown)
            };
          }
        },
        recv(self.receiver) -> event => {
          if let Ok(event) = event {
            self.event(event);
          }
        },
        recv(timer) -> _ => self.release(false),
      }
    }
  }

  fn message(&mut self, message: Message) -> Flow {
    match message {
      Message::Request(request) => self.request(request),
      Message::Notification(notification) => {
        if notification.method == lsp::ExitNotification::METHOD.as_str() {
          return Flow::Exit;
        }
        self.notification(notification);
      },
      Message::Response(response) => self.answered(response),
    }
    Flow::Continue
  }

  fn send(&self, message: impl Into<Message>) {
    // A closed connection ends the loop on the next receive.
    let _ = self.connection.sender.send(message.into());
  }

  fn respond_error(&self, id: RequestId, error: Error) {
    self.send(Response {
      id,
      response_result: Err(error.into()),
    });
  }

  fn notify<N: lsp::Notification>(&self, params: N::Params) {
    self.send(Notification::new(N::METHOD.as_str().to_owned(), params));
  }

  fn request_client<R: lsp::Request>(&self, params: R::Params) {
    self.outbox().request::<R>(params);
  }

  fn outbox(&self) -> Outbox {
    Outbox::new(
      self.connection.sender.clone(),
      self.sender.clone(),
      Arc::clone(&self.outgoing),
    )
  }

  fn snapshot(&self) -> Snapshot {
    Snapshot {
      db:          self.db.clone(),
      client:      self.client,
      builtins:    self.builtins.current(),
      inputs:      self.inputs.found(),
      indexed:     self.index.done,
      by_name:     Arc::clone(&self.index.by_name),
      eval:        Arc::new(self.configs.eval_section()),
      now:         self.clock.unwrap_or_else(SystemTime::now),
      outbox:      self.outbox(),
      folders:     self.configs.folders().into(),
      evaluations: self.evaluations.current(),
      signatures:  self.evaluations.signatures(),
      cancel:      nib_eval::Cancel::new(),
      documents:   Arc::clone(&self.documents),
    }
  }

  fn request(&mut self, request: Request) {
    if self.shutdown {
      self.respond_error(
        request.id,
        Error::new(ErrorCode::InvalidRequest, "the server is shutting down"),
      );
      return;
    }
    if request.method == lsp::ShutdownRequest::METHOD.as_str() {
      self.shutdown = true;
      self.settle();
      self.send(Response::new_ok(request.id, ()));
      return;
    }
    let Some(route) = self.registry.get(&request.method) else {
      self.respond_error(
        request.id,
        Error::new(
          ErrorCode::MethodNotFound,
          format!("nib does not handle `{}`", request.method),
        ),
      );
      return;
    };
    if route.needs_index && !self.index.done {
      self.deferred.push(Deferred {
        request,
        deadline: Instant::now() + INDEX_WAIT,
      });
      return;
    }
    self.dispatch(request, false);
  }

  /// Drains completed responses before cancelling running and queued requests.
  /// All must receive a response before the shutdown acknowledgement.
  fn settle(&mut self) {
    while let Ok(event) = self.receiver.try_recv() {
      self.event(event);
    }
    let held = std::mem::take(&mut self.deferred);
    let ids = self
      .stop_running()
      .into_iter()
      .chain(held.into_iter().map(|deferred| deferred.request.id));
    for id in ids {
      self.respond_error(id, Error::cancelled());
    }
  }

  /// Cancels workers and stops evaluation so child processes cannot outlive the
  /// server.
  fn stop_running(&mut self) -> Vec<RequestId> {
    let pending = std::mem::take(&mut self.pending);
    for running in pending
      .values()
      .chain(std::mem::take(&mut self.started).values())
    {
      running.cancel();
    }
    self.evaluations.stop();
    pending.into_keys().collect()
  }

  /// Release all requests when indexing finishes. On timeout, release only
  /// expired requests and warn that results may be incomplete.
  fn release(&mut self, all: bool) {
    let now = Instant::now();
    let (due, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.deferred)
      .into_iter()
      .partition(|deferred| all || deferred.deadline <= now);
    self.deferred = waiting;
    if !all && !due.is_empty() {
      self.notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
        kind:    lsp::MessageType::Warning,
        message: format!(
          "nib: still indexing after {} s. Cross-file results may be incomplete",
          INDEX_WAIT.as_secs()
        ),
      });
    }
    for deferred in due {
      self.dispatch(deferred.request, false);
    }
  }

  /// Dispatches supported requests against the current snapshot. Only
  /// client requests need a reply if the worker fails to start.
  fn dispatch(&mut self, request: Request, own: bool) {
    let id = request.id.clone();
    match self.start(request) {
      Ok(Some(running)) if own => {
        self.started.insert(id, running);
      },
      Ok(Some(running)) => {
        self.pending.insert(id, running);
      },
      Ok(None) => {},
      Err(error) if own => self.log(lsp::MessageType::Error, &error.message),
      Err(error) => self.respond_error(id, error),
    }
  }

  fn start(&self, request: Request) -> Result<Option<Running>, Error> {
    let Some(route) = self.registry.get(&request.method) else {
      return Ok(None);
    };
    let handler = route.handle;
    let snapshot = self.snapshot();
    let running = Running {
      token:    snapshot.db.cancellation_token(),
      process:  snapshot.cancel.clone(),
      progress: request
        .params
        .get("workDoneToken")
        .and_then(|token| serde_json::from_value(token.clone()).ok()),
    };
    let (id, params) = (request.id, request.params);
    let sender = self.sender.clone();
    thread::Builder::new()
      .name(format!("nib: {}", request.method))
      .spawn(move || {
        let result = catch_cancellation(|| handler(snapshot, params));
        let response = match result {
          Ok(value) => Response::new_ok(id, value),
          Err(error) => {
            Response {
              id,
              response_result: Err(error.into()),
            }
          },
        };
        let _ = sender.send(Event::Response(response));
      })
      .map_err(|error| Error::internal(format!("starting a worker: {error}")))?;
    Ok(Some(running))
  }

  /// Asks `question`, or shows it when the client cannot answer.
  fn ask(&mut self, question: Question) {
    let message = format!("nib: {}", question.message);
    if !self.client.message_requests {
      self.notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
        kind: lsp::MessageType::Info,
        message,
      });
      return;
    }
    let actions = question
      .actions
      .iter()
      .map(|command| {
        lsp::MessageActionItem {
          title:      command.title.clone(),
          properties: HashMap::new(),
        }
      })
      .collect();
    let id = self
      .outbox()
      .request::<lsp::ShowMessageRequest>(lsp::ShowMessageRequestParams {
        kind: lsp::MessageType::Info,
        message,
        actions: Some(actions),
      });
    self.questions.insert(id, question.actions);
  }

  /// Runs the action the user chose in a prompt. Registration and refresh
  /// responses need no further handling.
  fn answered(&mut self, response: Response) {
    let Some(commands) = self.questions.remove(&response.id) else {
      return;
    };
    let chosen = response
      .response_result
      .ok()
      .and_then(|value| serde_json::from_value::<Option<lsp::MessageActionItem>>(value).ok())
      .flatten();
    let Some(command) = chosen.and_then(|chosen| {
      commands
        .into_iter()
        .find(|command| command.title == chosen.title)
    }) else {
      return;
    };
    self.run_command(command);
  }

  /// Runs `command` as if the client had asked for it, with progress the
  /// client can cancel when it allows progress.
  fn run_command(&mut self, command: lsp::Command) {
    self.runs += 1;
    let name = format!("nib-run-{}", self.runs);
    let token = self.client.work_done_progress.then(|| {
      let token = lsp::ProgressToken::String(name.clone());
      self.request_client::<lsp::WorkDoneProgressCreateRequest>(
        lsp::WorkDoneProgressCreateParams {
          token: token.clone(),
        },
      );
      token
    });
    let params = lsp::ExecuteCommandParams {
      command:                   command.command,
      arguments:                 command.arguments,
      work_done_progress_params: lsp::WorkDoneProgressParams {
        work_done_token: token,
      },
    };
    let request = Request::new(
      RequestId::from(name),
      lsp::ExecuteCommandRequest::METHOD.as_str().to_owned(),
      params,
    );
    self.dispatch(request, true);
  }

  fn event(&mut self, event: Event) {
    match event {
      Event::Response(response) => {
        // A cancelled request was answered already; a command the server
        // started answers nobody.
        if self.pending.remove(&response.id).is_some() {
          self.send(response);
        } else {
          self.started.remove(&response.id);
        }
      },
      Event::Diagnostics {
        uri,
        revision,
        result,
      } => {
        let Some(document) = self.documents.get(&uri) else {
          return;
        };
        if document.revision != revision {
          return;
        }
        match result {
          Ok(diagnostics) => {
            self.notify::<lsp::PublishDiagnosticsNotification>(lsp::PublishDiagnosticsParams {
              uri,
              version: Some(document.version),
              diagnostics,
            });
          },
          // A write to another document cancelled this one, which is
          // still current, so it runs again.
          Err(error) if error.code == ErrorCode::ContentModified as i32 => {
            self.publish(&uri);
          },
          Err(error) => self.log(lsp::MessageType::Error, &error.message),
        }
      },
      Event::Builtins(resolved) => {
        let update = self.builtins.report(resolved);
        self.apply(update);
      },
      Event::Inputs(discovered) => self.inputs_found(discovered),
      Event::Rediscover => self.discover(true),
      Event::Package(uri, revision, environment) => {
        if self
          .documents
          .get(&uri)
          .is_some_and(|d| d.revision == revision)
        {
          let next = self.next_revision();
          if let Some(doc) = Arc::make_mut(&mut self.documents).get_mut(&uri) {
            if environment.is_some() {
              self.db.set_environment(doc.file, environment);
            }
            *doc = doc.update(
              next,
              doc.version,
              Arc::clone(&doc.text),
              Arc::clone(&doc.config),
            );
          }
          self.publish(&uri);
          if self.client.pull_diagnostics && self.client.diagnostics_refresh {
            self.request_client::<lsp::DiagnosticRefreshRequest>(());
          }
        }
      },
      Event::Evaluation(report) => {
        let update = self.evaluations.report(report);
        self.apply(update);
      },
      Event::Index(report) => {
        if report.generation != self.index.generation {
          return;
        }
        match report.value {
          index::Outcome::Walked { paths, started } => {
            self.db.set_workspace(paths);
            self.spawn_index(index::Job::Build(index::Resume::start(started)));
          },
          index::Outcome::Paused(resume) => {
            self.evict();
            self.spawn_index(index::Job::Build(resume));
          },
          index::Outcome::Done { files, elapsed } => {
            self.evict();
            self.index.done = true;
            self.log(
              lsp::MessageType::Info,
              &format!("indexed {files} files in {:.1} s", elapsed.as_secs_f64()),
            );
            self.release(true);
            // Diagnostics looking across files, such as `unimported-file`,
            // were computed against a partial workspace. The documents did
            // not change, so requests running on them go on.
            for uri in self.documents.keys() {
              self.publish(uri);
            }
            if self.client.pull_diagnostics && self.client.diagnostics_refresh {
              self.request_client::<lsp::DiagnosticRefreshRequest>(());
            }
          },
        }
      },
    }
  }

  fn notification(&mut self, notification: Notification) {
    let method = notification.method.as_str();
    let result = if method == lsp::CancelNotification::METHOD.as_str() {
      extract::<lsp::CancelNotification>(notification).map(|params| {
        self.cancel_request(match params.id {
          lsp::Id::Int(id) => RequestId::from(id),
          lsp::Id::String(id) => RequestId::from(id),
        });
      })
    } else if method == lsp::WorkDoneProgressCancelNotification::METHOD.as_str() {
      extract::<lsp::WorkDoneProgressCancelNotification>(notification)
        .map(|params| self.cancel_progress(&params.token))
    } else if method == lsp::DidOpenTextDocumentNotification::METHOD.as_str() {
      extract::<lsp::DidOpenTextDocumentNotification>(notification).map(|params| self.open(params))
    } else if method == lsp::DidChangeTextDocumentNotification::METHOD.as_str() {
      extract::<lsp::DidChangeTextDocumentNotification>(notification)
        .and_then(|params| self.change(params))
    } else if method == lsp::DidCloseTextDocumentNotification::METHOD.as_str() {
      extract::<lsp::DidCloseTextDocumentNotification>(notification)
        .map(|params| self.close(&params.text_document.uri))
    } else if method == lsp::DidSaveTextDocumentNotification::METHOD.as_str() {
      extract::<lsp::DidSaveTextDocumentNotification>(notification)
        .map(|params| self.saved(&params.text_document.uri))
    } else if method == lsp::DidChangeWatchedFilesNotification::METHOD.as_str() {
      extract::<lsp::DidChangeWatchedFilesNotification>(notification)
        .map(|params| self.watched(&params.changes))
    } else if method == lsp::DidChangeConfigurationNotification::METHOD.as_str() {
      extract::<lsp::DidChangeConfigurationNotification>(notification).map(|params| {
        if let Some(watchers_changed) = self.apply_settings(params.settings) {
          if watchers_changed {
            self.refresh_config_watchers();
          }
          self.reload(false);
        }
      })
    } else if method == lsp::DidChangeWorkspaceFoldersNotification::METHOD.as_str() {
      extract::<lsp::DidChangeWorkspaceFoldersNotification>(notification)
        .map(|params| self.change_folders(&params.event))
    } else {
      // Other notifications, such as `$/setTrace`, need no answer.
      Ok(())
    };
    if let Err(error) = result {
      self.log(lsp::MessageType::Error, &error.message);
    }
  }

  fn cancel_progress(&mut self, token: &lsp::ProgressToken) {
    let on = |running: &Running| running.progress.as_ref() == Some(token);
    if let Some(id) = self
      .started
      .iter()
      .find(|(_, running)| on(running))
      .map(|(id, _)| id.clone())
    {
      if let Some(running) = self.started.remove(&id) {
        running.cancel();
      }
    } else if let Some(id) = self
      .pending
      .iter()
      .find(|(_, running)| on(running))
      .map(|(id, _)| id.clone())
    {
      self.cancel_request(id);
    }
  }

  /// Replies immediately to cancellation, including requests still queued for
  /// indexing.
  fn cancel_request(&mut self, id: RequestId) {
    if let Some(running) = self.pending.remove(&id) {
      running.cancel();
      self.respond_error(id, Error::cancelled());
    } else if let Some(position) = self
      .deferred
      .iter()
      .position(|deferred| deferred.request.id == id)
    {
      self.deferred.remove(position);
      self.respond_error(id, Error::cancelled());
    }
  }

  const fn next_revision(&mut self) -> u64 {
    self.revision += 1;
    self.revision
  }

  fn open(&mut self, params: lsp::DidOpenTextDocumentParams) {
    let item = params.text_document;
    let file_path = uri_to_path(&item.uri);
    let (config, broken) = self.configs.resolve(file_path.as_deref());
    self.report(broken);
    let path = database_path(&item.uri);
    let analysed = item.language_id.to_string() == "nix"
      || path.extension().is_some_and(|extension| extension == "nix");
    let text: Arc<str> = item.text.into();
    let file = self.db.set_file(path.clone(), Arc::clone(&text));
    let revision = self.next_revision();
    let document = Document::new(
      item.uri.clone(),
      path,
      item.version,
      revision,
      text,
      file,
      config,
      analysed,
    );
    if let Some(previous) = Arc::make_mut(&mut self.documents).insert(item.uri.clone(), document) {
      previous.close();
    }
    self.publish(&item.uri);
  }

  /// An invalid range or closed buffer means client and server are out of sync.
  fn change(&mut self, params: lsp::DidChangeTextDocumentParams) -> Result<(), Error> {
    let uri = params.text_document.text_document_identifier.uri;
    let Some(document) = self.documents.get(&uri) else {
      return Err(Error::invalid_params(format!(
        "{uri} changed but is not open"
      )));
    };
    let text = apply_changes(&document.text, params.content_changes, self.client.encoding)
      .map_err(|error| {
        Error::invalid_params(format!(
          "{uri}: {}; the server is out of sync",
          error.message
        ))
      })?;
    let text: Arc<str> = text.into();
    let config = Arc::clone(&document.config);
    let path = document.path.clone();
    self.db.set_file(path, Arc::clone(&text));
    let revision = self.next_revision();
    let version = params.text_document.version;
    let documents = Arc::make_mut(&mut self.documents);
    if let Some(document) = documents.get_mut(&uri) {
      *document = document.update(revision, version, text, config);
    }
    self.publish(&uri);
    Ok(())
  }

  fn close(&mut self, uri: &lsp::Uri) {
    let Some(document) = Arc::make_mut(&mut self.documents).remove(uri) else {
      return;
    };
    document.close();
    self.db.set_environment(document.file, None);
    // Other files' answers now read the disk again.
    self.db.close_file(&document.path);
    if !self.client.pull_diagnostics {
      self.notify::<lsp::PublishDiagnosticsNotification>(lsp::PublishDiagnosticsParams {
        uri:         uri.clone(),
        version:     None,
        diagnostics: Vec::new(),
      });
    }
  }

  fn change_folders(&mut self, event: &lsp::WorkspaceFoldersChangeEvent) {
    let removed = event
      .removed
      .iter()
      .filter_map(|folder| uri_to_path(&folder.uri))
      .collect::<Vec<_>>();
    let mut folders = self
      .configs
      .folders()
      .iter()
      .filter(|folder| !removed.contains(folder))
      .cloned()
      .collect::<Vec<_>>();
    folders.extend(
      event
        .added
        .iter()
        .filter_map(|folder| uri_to_path(&folder.uri)),
    );
    if self.configs.set_folders(folders) {
      self.refresh_config_watchers();
    }
    self.reload(true);
    self.walk();
  }

  /// Reloads changed files, keeping editor buffers authoritative. Changes
  /// to project files can also invalidate the index, inputs or configuration.
  fn watched(&mut self, changes: &[lsp::FileEvent]) {
    let mut walk = false;
    let mut rediscover = false;
    let mut inputs = Vec::new();
    for change in changes {
      let Some(path) = uri_to_path(&change.uri) else {
        continue;
      };
      // Lock files are read through the database too, for inlay hints.
      self.db.refresh(&path);
      if nib_eval::fingerprint::is_input(&path) {
        inputs.push(path.clone());
      }
      rediscover |= affects_inputs(&path);
      walk |= path.extension().is_some_and(|extension| extension == "nix")
        && change.kind != lsp::FileChangeType::Changed;
    }
    if changes.iter().any(|change| self.is_config(&change.uri)) {
      self.reload(rediscover);
    } else if rediscover {
      self.discover(true);
    }
    if !inputs.is_empty() {
      let update = self.evaluations.changed(&inputs, false);
      self.apply(update);
    }
    if walk {
      self.walk();
    }
    if rediscover && self.client.inlay_hint_refresh {
      self.request_client::<lsp::InlayHintRefreshRequest>(());
    }
  }

  fn walk(&mut self) {
    self.index.by_name = Arc::default();
    self.index.generation += 1;
    self.index.done = false;
    let folders = self.configs.folders().to_vec();
    if folders.is_empty() {
      // Nothing to index: questions see the open documents alone.
      self.db.set_workspace(Vec::new());
      self.index.done = true;
      self.release(true);
      return;
    }
    self.spawn_index(index::Job::Walk(folders));
  }

  /// Trim the parse and scope caches after indexing. Salsa normally does
  /// this on a new revision. Wait for an idle period because eviction
  /// cancels running queries.
  fn evict(&mut self) {
    if self.pending.is_empty() {
      self.db.trigger_lru_eviction();
    }
  }

  fn spawn_index(&self, job: index::Job) {
    let sender = self.sender.clone();
    let spawned = index::spawn(self.db.clone(), job, self.index.generation, move |report| {
      let _ = sender.send(Event::Index(report));
    });
    if let Err(error) = spawned {
      self.log(
        lsp::MessageType::Error,
        &format!("starting the indexer: {error}"),
      );
    }
  }

  /// Reloads configuration, restarts evaluation jobs and rechecks open
  /// documents. Set `rediscover` to refresh inputs too.
  fn reload(&mut self, rediscover: bool) {
    self.configs.reload();
    self.sync_jobs(rediscover);
    self.relint(true);
    if self.documents.is_empty() {
      let broken = self.configs.check_workspace();
      self.report(broken);
    }
  }

  /// Computes and publishes the diagnostics of `uri`'s current revision on
  /// a worker, for clients that do not pull them.
  fn publish(&self, uri: &lsp::Uri) {
    if self.client.pull_diagnostics {
      return;
    }
    let Some(revision) = self.documents.get(uri).map(|document| document.revision) else {
      return;
    };
    let snapshot = self.snapshot();
    let sender = self.sender.clone();
    let uri = uri.clone();
    let spawned = thread::Builder::new()
      .name("nib: diagnostics".to_owned())
      .spawn(move || {
        let result = catch_cancellation(|| {
          let document = snapshot.document(&uri)?.clone();
          document_diagnostics(snapshot, &document)
        });
        let _ = sender.send(Event::Diagnostics {
          uri,
          revision,
          result,
        });
      });
    if let Err(error) = spawned {
      self.log(
        lsp::MessageType::Error,
        &format!("starting a diagnostics worker: {error}"),
      );
    }
  }

  /// A watcher event can force discovery even when `[eval]` is unchanged.
  fn sync_jobs(&mut self, rediscover: bool) {
    let update = self
      .builtins
      .sync(&self.configs.eval_section(), &self.sender);
    self.apply(update);
    self.discover(rediscover);
    self.sync_evaluations();
  }

  fn discover(&mut self, force: bool) {
    let update = self.inputs.sync(
      self.configs.folders().to_vec(),
      &self.configs.eval_section(),
      force,
      &self.sender,
    );
    self.apply(update);
  }

  /// Switches to discovered inputs, which may call for other evaluations.
  fn inputs_found(&mut self, discovered: Discovered) {
    let update = self.inputs.report(discovered);
    self.apply(update);
    self.sync_evaluations();
  }

  /// Saving `nib.toml` reloads settings. Saving Nix refreshes the folder's
  /// evaluation.
  fn saved(&mut self, uri: &lsp::Uri) {
    if self.is_config(uri) {
      self.reload(false);
    } else if let Some(path) = uri_to_path(uri)
      && nib_eval::fingerprint::is_input(&path)
    {
      if affects_inputs(&path) {
        self.discover(true);
      }
      let update = self.evaluations.changed(&[path], true);
      self.apply(update);
    }
  }

  fn sync_evaluations(&mut self) {
    let update = self.evaluations.sync(
      self.configs.folders(),
      &self.inputs.found(),
      &self.configs.eval_section(),
      &self.sender,
    );
    self.apply(update);
  }

  /// Relays worker messages and rechecks open documents when the database
  /// changes.
  fn apply(&mut self, update: Update) {
    for warning in update.warnings {
      self.warn_once(&warning);
    }
    for message in update.messages {
      self.log(lsp::MessageType::Info, &message);
    }
    for question in update.questions {
      self.ask(question);
    }
    if update.changed {
      // Each setter changes nothing when its value is the same.
      let builtins = self.builtins.current();
      self
        .db
        .set_settings(builtins.globals.clone(), self.builtins.pipe_operators());
      self
        .db
        .set_builtins(builtins.names(), builtins.impure_names());
      self.db.set_inputs(self.inputs.table());
      self.db.set_reflection(self.evaluations.reflection());
      self.relint(false);
    }
  }

  fn relint(&mut self, reconfigure: bool) {
    let uris = self.documents.keys().cloned().collect::<Vec<_>>();
    for uri in &uris {
      let Some(document) = self.documents.get(uri) else {
        continue;
      };
      let (version, text) = (document.version, Arc::clone(&document.text));
      let config = if reconfigure {
        let (config, broken) = self.configs.resolve(uri_to_path(uri).as_deref());
        self.report(broken);
        config
      } else {
        Arc::clone(&document.config)
      };
      let revision = self.next_revision();
      if let Some(document) = Arc::make_mut(&mut self.documents).get_mut(uri) {
        *document = document.update(revision, version, text, config);
      }
      self.publish(uri);
    }
    if self.client.pull_diagnostics && self.client.diagnostics_refresh {
      self.request_client::<lsp::DiagnosticRefreshRequest>(());
    }
  }

  fn warn_once(&mut self, warning: &str) {
    if self.warned.insert(warning.to_owned()) {
      self.notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
        kind:    lsp::MessageType::Warning,
        message: format!("nib: {warning}"),
      });
    }
  }

  /// Whether `uri` is a `nib.toml`, a user-wide configuration file or
  /// the file named in the editor settings.
  fn is_config(&self, uri: &lsp::Uri) -> bool {
    uri_to_path(uri).is_some_and(|path| {
      path
        .file_name()
        .is_some_and(|name| name == config::FILE_NAME)
        || self.configs.outside_files().contains(&path)
    })
  }

  /// Applies editor settings. On invalid settings, reports them and keeps
  /// the previous ones. Returns `Some(watchers_changed)` when applied.
  fn apply_settings(&mut self, settings: serde_json::Value) -> Option<bool> {
    let settings = match EditorSettings::from_value(settings) {
      Ok(settings) => settings,
      Err(error) => {
        self.notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
          kind:    lsp::MessageType::Error,
          message: format!("nib: invalid editor settings: {error}"),
        });
        return None;
      },
    };
    Some(self.configs.set_editor(settings))
  }

  fn register_workspace_watchers(&self) {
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
    self.register_watcher_set(WORKSPACE_WATCH_ID.to_owned(), watchers);
  }

  fn refresh_config_watchers(&mut self) {
    if !self.client.watched_files {
      return;
    }
    if let Some(id) = self.config_watch_id.take() {
      self.request_client::<lsp::UnregistrationRequest>(lsp::UnregistrationParams {
        unregisterations: vec![lsp::Unregistration {
          id,
          method: lsp::DidChangeWatchedFilesNotification::METHOD
            .as_str()
            .to_owned(),
        }],
      });
    }
    let watchers = self
      .configs
      .outside_files()
      .iter()
      .filter(|file| file.is_absolute())
      .filter_map(|file| {
        let base = path_to_uri(file.parent()?);
        let name = file.file_name()?.to_str()?.to_owned();
        Some(lsp::FileSystemWatcher {
          glob_pattern: lsp::GlobPattern::RelativePattern(lsp::RelativePattern::new(
            base.into(),
            name,
          )),
          kind:         None,
        })
      })
      .collect::<Vec<_>>();
    if watchers.is_empty() {
      return;
    }
    self.watch_generation += 1;
    let id = format!("nib-watch-config-{}", self.watch_generation);
    self.register_watcher_set(id.clone(), watchers);
    self.config_watch_id = Some(id);
  }

  fn register_watcher_set(&self, id: String, watchers: Vec<lsp::FileSystemWatcher>) {
    let options = lsp::DidChangeWatchedFilesRegistrationOptions { watchers };
    let Ok(options) = serde_json::to_value(options) else {
      return;
    };
    self.request_client::<lsp::RegistrationRequest>(lsp::RegistrationParams {
      registrations: vec![lsp::Registration {
        id,
        method: lsp::DidChangeWatchedFilesNotification::METHOD
          .as_str()
          .to_owned(),
        register_options: Some(options),
      }],
    });
  }

  fn report(&self, broken: Option<Broken>) {
    if let Some(Broken { message, .. }) = broken {
      self.notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
        kind:    lsp::MessageType::Error,
        message: format!("nib: {message}. Using defaults"),
      });
    }
  }

  fn log(&self, kind: lsp::MessageType, message: &str) {
    self.notify::<lsp::LogMessageNotification>(lsp::LogMessageParams {
      kind,
      message: format!("nib: {message}"),
    });
  }
}

fn extract<N: lsp::Notification>(notification: Notification) -> Result<N::Params, Error> {
  let method = notification.method;
  serde_json::from_value::<N::Params>(notification.params)
    .map_err(|error| Error::invalid_params(format!("`{method}`: {error}")))
}
