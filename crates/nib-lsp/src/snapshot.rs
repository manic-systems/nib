use std::{
  collections::HashMap,
  path::PathBuf,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
};

use gen_lsp_types as lsp;
use nib_analysis::{Database, LineIndex, PositionEncoding, SourceFile};
use nib_eval::Builtins;
use nib_lint::lint_file_with_index;

use crate::{Error, config::DocumentConfig, convert::Lines};

/// The revision a closed document's cell is set to, so work started on it
/// is recognised as stale.
const CLOSED: u64 = u64::MAX;

#[derive(Clone, Debug)]
pub(crate) struct Document {
  pub uri:       lsp::Uri,
  pub path:      PathBuf,
  pub version:   i32,
  /// Changes to text or configuration invalidate diagnostic result IDs.
  pub revision:  u64,
  pub text:      Arc<str>,
  pub index:     Arc<LineIndex>,
  pub file:      SourceFile,
  pub config:    Arc<DocumentConfig>,
  /// Track non-Nix documents such as `.nib.toml` without linting them.
  pub analysed:  bool,
  /// Explicit nix-locate results, scoped to this open document.
  pub providers: Arc<std::sync::Mutex<HashMap<String, Vec<String>>>>,
  /// Last text edit, for debouncing external diagnostics.
  pub edited:    Option<std::time::Instant>,
  latest:        Arc<AtomicU64>,
}

impl Document {
  /// All revisions of a document share `latest`.
  pub(crate) fn new(
    uri: lsp::Uri,
    path: PathBuf,
    version: i32,
    revision: u64,
    text: Arc<str>,
    file: SourceFile,
    config: Arc<DocumentConfig>,
    analysed: bool,
  ) -> Self {
    let index = Arc::new(LineIndex::new(&text));
    Self {
      uri,
      path,
      version,
      revision,
      text,
      index,
      file,
      config,
      analysed,
      edited: None,
      providers: Arc::default(),
      latest: Arc::new(AtomicU64::new(revision)),
    }
  }

  /// Returns the next revision of this document with new text, version or
  /// configuration, and marks this one stale.
  pub(crate) fn update(
    &self,
    revision: u64,
    version: i32,
    text: Arc<str>,
    config: Arc<DocumentConfig>,
  ) -> Self {
    let (index, edited) = if Arc::ptr_eq(&text, &self.text) {
      (Arc::clone(&self.index), self.edited)
    } else {
      (
        Arc::new(LineIndex::new(&text)),
        Some(std::time::Instant::now()),
      )
    };
    self.latest.store(revision, Ordering::Release);
    Self {
      version,
      revision,
      text,
      index,
      config,
      edited,
      latest: Arc::clone(&self.latest),
      ..self.clone()
    }
  }

  /// Marks every revision of the document stale.
  pub(crate) fn close(&self) {
    self.latest.store(CLOSED, Ordering::Release);
  }

  #[must_use]
  pub(crate) fn lines(&self, encoding: PositionEncoding) -> Lines {
    Lines::new(Arc::clone(&self.text), Arc::clone(&self.index), encoding)
  }

  #[must_use]
  pub(crate) fn is_current(&self) -> bool {
    self.latest.load(Ordering::Acquire) == self.revision
  }

  /// Rejects edits with `ContentModified` if the buffer changed or closed.
  pub(crate) fn ensure_current(&self) -> Result<(), Error> {
    if self.is_current() {
      Ok(())
    } else {
      Err(Error::content_modified())
    }
  }
}

/// Capabilities negotiated at initialisation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[expect(
  clippy::struct_excessive_bools,
  reason = "independent capabilities, not a state machine"
)]
pub(crate) struct Client {
  pub encoding:            PositionEncoding,
  pub pull_diagnostics:    bool,
  pub diagnostics_refresh: bool,
  pub watched_files:       bool,
  pub definition_links:    bool,
  pub nested_symbols:      bool,
  pub line_folding_only:   bool,
  pub snippets:            bool,
  pub completion_markdown: bool,
  pub hover_markdown:      bool,
  pub inlay_hint_refresh:  bool,
  pub versioned_edits:     bool,
  pub create_files:        bool,
  pub work_done_progress:  bool,
  pub message_requests:    bool,
}

/// Sends messages to the client from a worker, such as progress reports,
/// and wakes the main loop.
#[derive(Clone)]
pub(crate) struct Outbox {
  connection: crossbeam_channel::Sender<lsp_server::Message>,
  events:     crossbeam_channel::Sender<crate::server::Event>,
  outgoing:   Arc<std::sync::atomic::AtomicI32>,
}

impl Outbox {
  pub(crate) const fn new(
    connection: crossbeam_channel::Sender<lsp_server::Message>,
    events: crossbeam_channel::Sender<crate::server::Event>,
    outgoing: Arc<std::sync::atomic::AtomicI32>,
  ) -> Self {
    Self {
      connection,
      events,
      outgoing,
    }
  }

  pub(crate) fn notify<N: lsp::Notification>(&self, params: N::Params) {
    // A closed connection ends the main loop, which drops the worker.
    let _ = self
      .connection
      .send(lsp_server::Notification::new(N::METHOD.as_str().to_owned(), params).into());
  }

  /// Sends a request and returns its id, under which the main loop
  /// receives the answer.
  pub(crate) fn request<R: lsp::Request>(&self, params: R::Params) -> lsp_server::RequestId {
    let number = self.outgoing.fetch_add(1, Ordering::Relaxed) + 1;
    let id = lsp_server::RequestId::from(format!("nib-{number}"));
    let _ = self
      .connection
      .send(lsp_server::Request::new(id.clone(), R::METHOD.as_str().to_owned(), params).into());
    id
  }

  /// Asks the main loop to discover the inputs again, such as after a
  /// fetch put one in the store.
  pub(crate) fn rediscover(&self) {
    let _ = self.events.send(crate::server::Event::Rediscover);
  }

  pub(crate) fn package_changed(
    &self,
    document: &Document,
    environment: Option<Arc<nib_analysis::packages::Environment>>,
  ) {
    let _ = self.events.send(crate::server::Event::Package(
      document.uri.clone(),
      document.revision,
      environment,
    ));
  }
}

/// A snapshot holds a database clone and blocks writes until dropped.
/// Release it before slow external work such as formatting.
pub(crate) struct Snapshot {
  /// Queries unwind with [`salsa::Cancelled`] when the server needs to write.
  pub db:               Database,
  pub client:           Client,
  /// Static builtins until the configured Nix returns its own list.
  pub builtins:         Arc<Builtins>,
  /// Inputs by the project of each workspace folder. Empty until discovery
  /// completes.
  pub inputs:           crate::inputs::Found,
  /// Whether the index was complete at dispatch. Requests with
  /// [`crate::Handler::NEEDS_INDEX`] can time out waiting for it.
  pub indexed:          bool,
  /// Package names from checkout directories, shared until the next walk.
  pub by_name:          Arc<crate::handlers::completion::ByName>,
  pub eval:             Arc<nib_config::EvalSection>,
  /// Request start time, fixed in tests.
  pub now:              std::time::SystemTime,
  pub outbox:           Outbox,
  pub folders:          Arc<[PathBuf]>,
  /// Evaluated configurations in workspace order. Empty when evaluation
  /// is disabled or no results have arrived.
  pub evaluations:      Arc<[crate::evaluation::Evaluated]>,
  /// The values `context.nix` files give, by workspace folder.
  pub values:           Arc<[nib_eval::values::ContextValues]>,
  /// Background evaluation for package arguments, even without a
  /// configuration.
  pub signatures:       crate::evaluation::SessionState,
  /// Stops child processes on request cancellation or server shutdown.
  pub cancel:           nib_eval::Cancel,
  pub(crate) documents: Arc<HashMap<lsp::Uri, Document>>,
}

impl Snapshot {
  #[must_use]
  pub(crate) const fn encoding(&self) -> PositionEncoding {
    self.client.encoding
  }

  /// Looks up the editor buffer without falling back to the file on disk.
  pub(crate) fn open_document(&self, uri: &lsp::Uri) -> Option<&Document> {
    self.documents.get(uri)
  }

  /// Rejects requests for closed buffers with `InvalidParams`.
  pub(crate) fn document(&self, uri: &lsp::Uri) -> Result<&Document, Error> {
    self
      .open_document(uri)
      .ok_or_else(|| Error::invalid_params(format!("{uri} is not open")))
  }

  pub(crate) fn documents(&self) -> impl Iterator<Item = &Document> {
    self.documents.values()
  }

  /// Returns the discovered inputs for the innermost workspace folder
  /// containing `path`.
  #[must_use]
  pub(crate) fn discovery_of(&self, path: &std::path::Path) -> Option<&nib_eval::Discovery> {
    crate::config::innermost(self.inputs.iter(), |(folder, _)| Some(folder), path)
      .map(|(_, discovery)| discovery)
  }

  /// Returns the URI of a database file: the one it is open under, or its
  /// path's.
  #[must_use]
  pub(crate) fn uri_of(&self, file: SourceFile) -> lsp::Uri {
    self
      .documents
      .values()
      .find(|document| document.file == file)
      .map_or_else(
        || crate::convert::path_to_uri(file.path(&self.db)),
        |document| document.uri.clone(),
      )
  }

  /// Returns `path` as messages show it: relative to the workspace folder
  /// holding it, or whole.
  #[must_use]
  pub(crate) fn display(&self, path: &std::path::Path) -> String {
    self
      .folders
      .iter()
      .find_map(|folder| path.strip_prefix(folder).ok())
      .unwrap_or(path)
      .display()
      .to_string()
  }

  /// Returns the text and line table of a database file in the negotiated
  /// encoding, open or not.
  #[must_use]
  pub(crate) fn lines_of(&self, file: SourceFile) -> Lines {
    Lines::new(
      file.text(&self.db),
      nib_analysis::line_index(&self.db, file),
      self.encoding(),
    )
  }

  /// Returns the evaluation `root` is part of.
  #[must_use]
  pub(crate) fn evaluated(
    &self,
    root: nib_analysis::types::ScopeRoot,
  ) -> Option<&crate::evaluation::Evaluated> {
    crate::evaluation::view_of(&self.evaluations, root)
  }

  /// Returns what is known of the value at `path` below `root`, asking for a
  /// fresh answer in the background when it is missing or stale.
  #[must_use]
  pub(crate) fn value(
    &self,
    root: nib_analysis::types::Root,
    path: &[String],
  ) -> Option<nib_eval::session::Cached<nib_eval::query::values::ValueDetail>> {
    let values = self.values.iter().find(|values| values.has(root))?;
    values.detail(root, path)
  }

  /// Returns no diagnostics for documents excluded from analysis.
  #[must_use]
  pub(crate) fn lint(&self, document: &Document) -> Vec<nib_lint::Diagnostic> {
    if document.analysed {
      lint_file_with_index(&self.db, document.file, &document.config.lint, self.indexed)
    } else {
      Vec::new()
    }
  }
}
