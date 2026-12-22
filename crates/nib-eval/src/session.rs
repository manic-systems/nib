//! Cached answers and background evaluation for one workspace.
//!
//! [`Session::cached`] can return stale answers while [`Session::refresh`]
//! updates them. Configuration queries share a fingerprint until
//! [`Session::invalidate`]. Package signatures depend only on the package set
//! they come from, and those of store paths outlive every invalidation.

use std::{
  collections::{HashMap, VecDeque},
  sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc},
  thread,
};

use nib_analysis::arguments::{PackageFunction, Parameters};
use nib_config::{Contexts, EvalSection};
use serde::{Serialize, de::DeserializeOwned};

mod batch;
mod memory;

pub(crate) use self::batch::{Batch, Part};
use self::{batch::BATCH, memory::Memory};
use crate::{
  Cache,
  Cancel,
  Discovery,
  EvalError,
  Limits,
  NixCli,
  Run,
  cache::{Answer, Digest, hash_key},
  fingerprint::fingerprint,
  key::stamp,
  lock,
  query::{
    PackageVersionQuery,
    SCRIPTS,
    arguments::{PARAMETERS, function_args, in_store},
    packages,
  },
  workspace::Workspace,
};

/// A question the session can answer and cache.
pub trait Query: Send + Sync + 'static {
  type Output: Clone + Serialize + DeserializeOwned + Send + Sync + 'static;

  /// The kind of question, part of the cache file name.
  const KIND: &'static str;

  /// Whether the worker must serialise this query with other heavy queries.
  const HEAVY: bool;

  /// Whether answers are written to the disk cache.
  const PERSIST: bool = false;

  /// Whether a caller is actively waiting for this query (scheduled ahead of
  /// background work).
  const INTERACTIVE: bool = false;

  /// Identifies the configuration and arguments within this query kind.
  fn identity(&self) -> String;

  /// Identifies the question for in-memory and on-disk caches.
  fn key_digest(&self) -> Digest;

  /// # Errors
  ///
  /// Returns an error when the evaluation fails.
  fn evaluate(
    &self,
    backend: &NixCli,
    workspace: &Workspace,
    run: &Run,
  ) -> Result<Self::Output, EvalError>;
}

/// An answer from memory or the cache.
#[derive(Clone, Debug)]
pub struct Cached<T> {
  pub value: Arc<T>,
  /// Whether the stored dependencies match the current workspace revision.
  pub fresh: bool,
}

/// A refresh finished.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Event {
  /// The kind of question ([`Query::KIND`]).
  pub kind:     &'static str,
  /// The question ([`Query::identity`]).
  pub identity: String,
  /// Failure message, if any. A failed refresh keeps the previous answer.
  pub error:    Option<String>,
}

/// One workspace's evaluation answers.
pub struct Session {
  shared: Arc<Shared>,
  worker: Option<thread::JoinHandle<()>>,
}

type Task = Box<dyn FnOnce(&Shared, &Run) -> Option<String> + Send>;

struct Stored<T> {
  depends: Digest,
  value:   Arc<T>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum JobKey {
  Query(Digest),
  /// Several queries that share a process, by the name of their [`Batch`].
  Batch(String),
  Versions,
  Parameters(String),
}

struct Job {
  key:     JobKey,
  depends: Digest,
  kind:    &'static str,
  id:      String,
  /// Interactive requests (hover/detail); prioritized ahead of background jobs
  /// and between batch retry attempts.
  urgent:  bool,
  task:    Task,
}

const VERSIONS: usize = 64;

struct ParameterEntry {
  value:     Option<Arc<Parameters>>,
  pending:   bool,
  immutable: bool,
}

#[derive(Default)]
struct State {
  // Unlike configuration queries these don't depend on a chosen target.
  parameters: HashMap<String, ParameterEntry>,
  pending:    VecDeque<Job>,
  versions:   VecDeque<(PackageVersionQuery, Digest)>,
  running:    Option<(JobKey, Digest, Cancel)>,
  stop:       bool,
}

pub(crate) struct Shared {
  backend:    NixCli,
  workspace:  Workspace,
  cache:      Option<Cache>,
  light:      Limits,
  heavy:      Limits,
  revision:   Mutex<Option<Digest>>,
  publishing: Mutex<()>,
  memory:     Mutex<Memory>,
  state:      Mutex<State>,
  wake:       Condvar,
  events:     mpsc::Sender<Event>,
}

impl Session {
  /// Opens the workspace for `contexts`, with the inputs discovered at its
  /// root, and returns its event receiver.
  ///
  /// # Errors
  ///
  /// Fails if the configured binary cannot be resolved.
  ///
  /// # Panics
  ///
  /// Panics if the worker thread cannot start.
  pub fn open(
    contexts: Contexts,
    section: &EvalSection,
    inputs: Option<&Discovery>,
    cache: Option<Cache>,
  ) -> Result<(Self, mpsc::Receiver<Event>), EvalError> {
    let light = Limits::from_config(section);
    let backend = NixCli::new(&section.binary, light)?;
    let workspace = Workspace::open(
      contexts,
      section,
      inputs.map_or(&[], |inputs| inputs.lookup_path.as_slice()),
      inputs.and_then(|inputs| inputs.flake.as_ref()),
    );
    Ok(Self::new(
      backend,
      workspace,
      cache,
      light,
      Limits::heavy(section),
    ))
  }

  /// Starts the workspace worker and returns its event receiver.
  ///
  /// Before its first job the worker cleans `cache`, unless that happened
  /// within the last hour. Package signatures and light on-demand queries use
  /// `light`. Other worker jobs use `heavy`.
  ///
  /// # Panics
  ///
  /// Panics if the worker thread cannot start.
  #[must_use]
  pub fn new(
    backend: NixCli,
    workspace: Workspace,
    cache: Option<Cache>,
    light: Limits,
    heavy: Limits,
  ) -> (Self, mpsc::Receiver<Event>) {
    let (events, receiver) = mpsc::channel();
    let shared = Arc::new(Shared {
      backend,
      workspace,
      cache,
      light,
      heavy,
      revision: Mutex::default(),
      publishing: Mutex::default(),
      memory: Mutex::default(),
      state: Mutex::new(State::default()),
      wake: Condvar::new(),
      events,
    });
    let worker = {
      let shared = Arc::clone(&shared);
      thread::spawn(move || work(&shared))
    };
    (
      Self {
        shared,
        worker: Some(worker),
      },
      receiver,
    )
  }

  #[must_use]
  pub fn workspace(&self) -> &Workspace {
    &self.shared.workspace
  }

  /// Starts a new revision after a save or a change on disk.
  /// The next configuration query recomputes the workspace fingerprint.
  /// Queued and running version refreshes are dropped.
  pub fn invalidate(&self) {
    *lock(&self.shared.revision) = None;
    let mut state = lock(&self.shared.state);
    state.versions.clear();
    if let Some((JobKey::Versions, _, cancel)) = &state.running {
      cancel.cancel();
    }
  }

  /// Returns a stored answer, fresh or stale, without looking at the disk
  /// unless the query persists.
  #[must_use]
  pub fn stored<Q: Query>(&self, query: &Q) -> Option<Arc<Q::Output>> {
    Some(Arc::clone(&self.shared.load::<Q>(query)?.value))
  }

  /// Returns a stored answer and its freshness without running Nix.
  #[must_use]
  pub fn cached<Q: Query>(&self, query: &Q) -> Option<Cached<Q::Output>> {
    let stored = self.shared.load::<Q>(query)?;
    let fresh = stored.depends == self.shared.depends();
    Some(Cached {
      value: Arc::clone(&stored.value),
      fresh,
    })
  }

  /// Queues a refresh unless the answer is fresh or the same work is pending.
  ///
  /// New dependencies supersede older work for the same query. A completed
  /// refresh reports its outcome through [`Event`].
  pub fn refresh<Q: Query>(&self, query: Q) {
    let depends = self.shared.depends();
    if self
      .shared
      .load::<Q>(&query)
      .is_some_and(|answer| answer.depends == depends)
    {
      return;
    }
    self.enqueue(query, depends, None);
  }

  /// Returns a fresh answer, waiting for evaluation on a cache miss.
  ///
  /// Heavy queries run on the worker. Only light queries run on the caller's
  /// thread and use `cancel`.
  ///
  /// # Errors
  ///
  /// Fails if evaluation fails, is cancelled or is superseded, or if the
  /// worker stops before replying.
  pub fn run<Q: Query>(&self, query: Q, cancel: &Cancel) -> Result<Arc<Q::Output>, EvalError> {
    let depends = self.shared.depends();
    if let Some(stored) = self.shared.load::<Q>(&query)
      && stored.depends == depends
    {
      return Ok(Arc::clone(&stored.value));
    }
    if Q::HEAVY {
      let (reply, answer) = mpsc::channel();
      let command = format!("the {} query", Q::KIND);
      self.enqueue(query, depends, Some(reply));
      return answer
        .recv()
        .unwrap_or_else(|_| Err(EvalError::Cancelled { command }));
    }
    let run = Run {
      limits: self.shared.light,
      cancel: cancel.clone(),
    };
    self.shared.evaluate(&query, depends, &run)
  }

  /// Batches up to 64 stale lookups when no other work is queued.
  pub fn refresh_versions(&self, queries: Vec<PackageVersionQuery>) {
    if queries.is_empty() {
      return;
    }
    let depends = self.shared.depends();
    let stale = self.shared.stale(queries, depends);
    if stale.is_empty() {
      return;
    }
    let mut state = lock(&self.shared.state);
    if state.stop {
      return;
    }
    for query in stale {
      match state
        .versions
        .iter_mut()
        .find(|(queued, _)| *queued == query)
      {
        Some((_, queued)) => *queued = depends,
        None => state.versions.push_back((query, depends)),
      }
    }
    drop(state);
    self.shared.wake.notify_all();
  }

  /// Queues the stale queries of `batch` to share a process, unless the same
  /// batch is pending. Each reports its outcome through [`Event`].
  pub(crate) fn refresh_batch(&self, batch: Batch) {
    self.enqueue_batch(batch, None);
  }

  /// Answers the stale queries of `batch` and returns those that fail.
  pub(crate) fn run_batch(&self, batch: Batch) -> Vec<Event> {
    let (failed, events) = mpsc::channel();
    self.enqueue_batch(batch, Some(failed));
    events.into_iter().collect()
  }

  fn enqueue_batch(&self, mut batch: Batch, failed: Option<mpsc::Sender<Event>>) {
    let depends = self.shared.depends();
    batch
      .parts
      .retain(|(_, part)| !part.is_fresh(&self.shared, depends));
    if batch.parts.is_empty() {
      return;
    }
    let background = failed.is_none();
    let key = JobKey::Batch(batch.name.clone());
    self.push(batch.job(key, depends, failed), background);
  }

  fn enqueue<Q: Query>(
    &self,
    query: Q,
    depends: Digest,
    reply: Option<mpsc::Sender<Result<Arc<Q::Output>, EvalError>>>,
  ) {
    let key = JobKey::Query(query.key_digest());
    let id = query.identity();
    let background = reply.is_none();
    let queued = depends;
    let task: Task = Box::new(move |shared: &Shared, run: &Run| {
      let result = shared.evaluate(&query, queued, run);
      match result {
        Ok(value) => {
          if let Some(reply) = reply {
            let _ = reply.send(Ok(value));
          }
          None
        },
        Err(error) => {
          let message = crate::error_chain(&error);
          if let Some(reply) = reply {
            let _ = reply.send(Err(error));
          }
          Some(message)
        },
      }
    });
    self.push(
      Job {
        key,
        depends,
        kind: Q::KIND,
        id,
        urgent: Q::INTERACTIVE,
        task,
      },
      background,
    );
  }

  // Skip queuing `job` if an identical query is already in flight and no caller
  // is waiting on a reply channel.
  fn push(&self, job: Job, background: bool) {
    let mut state = lock(&self.shared.state);
    // A stopped session's worker is gone; dropping the task tells a waiting
    // caller.
    if state.stop {
      return;
    }
    if let Some((running, running_depends, cancel)) = &state.running
      && *running == job.key
    {
      if *running_depends != job.depends {
        cancel.cancel();
      } else if background && !cancel.is_cancelled() {
        return;
      }
    }
    if background
      && state
        .pending
        .iter()
        .any(|pending| pending.key == job.key && pending.depends == job.depends)
    {
      return;
    }
    state.pending.retain(|pending| pending.key != job.key);
    state.pending.push_back(job);
    drop(state);
    self.shared.wake.notify_all();
  }

  /// Returns a cached package signature and whether the result is incomplete.
  ///
  /// Queues misses without reading files on the caller's thread. With 16
  /// jobs already queued, returns `(None, true)` for the caller to retry.
  #[must_use]
  pub fn parameters(&self, function: &PackageFunction) -> (Option<Arc<Parameters>>, bool) {
    let id = function.path.join(".");
    let key = format!("{PARAMETERS}\n{}\n{id}", function.root.display());
    let mut state = lock(&self.shared.state);
    if let Some(answer) = state.parameters.get(&key) {
      return (answer.value.clone(), answer.pending);
    }
    if state.stop || state.pending.len() >= 16 {
      return (None, !state.stop);
    }
    state.parameters.insert(key.clone(), ParameterEntry {
      value:     None,
      pending:   true,
      immutable: in_store(&function.root),
    });
    let (root, path) = (function.root.clone(), function.path.clone());
    let job = Job {
      key: JobKey::Parameters(key.clone()),
      depends: Digest::default(),
      kind: PARAMETERS,
      id,
      urgent: true,
      task: Box::new(move |shared, run| {
        let value = function_args(&shared.backend, shared.cache.as_ref(), &root, &path, run);
        if !run.cancel.is_cancelled() {
          let mut state = lock(&shared.state);
          if let Some(answer) = state.parameters.get_mut(&key) {
            answer.value = value.map(Arc::new);
            answer.pending = false;
          }
        }
        None
      }),
    };
    state.pending.push_back(job);
    drop(state);
    self.shared.wake.notify_one();
    (None, true)
  }

  /// Cancels signature lookups in mutable trees and clears their in-memory
  /// results. Signatures of store paths stay, except failed ones, which the
  /// next request retries.
  pub fn invalidate_parameters(&self) {
    let mut state = lock(&self.shared.state);
    let State {
      parameters,
      pending,
      running,
      ..
    } = &mut *state;
    parameters.retain(|_, entry| entry.immutable && (entry.pending || entry.value.is_some()));
    let dropped =
      |job: &JobKey| matches!(job, JobKey::Parameters(key) if !parameters.contains_key(key));
    // A new request can reuse the key before the old process exits.
    // Cancel under the publication lock so its late result is discarded.
    if let Some((job, _, cancel)) = running
      && dropped(job)
    {
      cancel.cancel();
    }
    pending.retain(|job| !dropped(&job.key));
    drop(state);
  }

  /// Discards queued work and cancels the worker's current evaluation.
  ///
  /// Later refreshes are ignored. Cached answers remain available.
  pub fn stop(&self) {
    let mut state = lock(&self.shared.state);
    state.stop = true;
    state.pending.clear();
    state.versions.clear();
    if let Some((_, _, cancel)) = &state.running {
      cancel.cancel();
    }
    drop(state);
    self.shared.wake.notify_all();
  }
}

impl Drop for Session {
  fn drop(&mut self) {
    self.stop();
    if let Some(worker) = self.worker.take() {
      let _ = worker.join();
    }
  }
}

impl Shared {
  fn evaluate<Q: Query>(
    &self,
    query: &Q,
    depends: Digest,
    run: &Run,
  ) -> Result<Arc<Q::Output>, EvalError> {
    let value = query.evaluate(&self.backend, &self.workspace, run)?;
    self.publish(query, depends, value, run)
  }

  fn publish<Q: Query>(
    &self,
    query: &Q,
    depends: Digest,
    value: Q::Output,
    run: &Run,
  ) -> Result<Arc<Q::Output>, EvalError> {
    let writer = self.publisher(Q::KIND, depends, run)?;
    let value = self.store(query, depends, value);
    drop(writer);
    Ok(value)
  }

  fn versions(
    &self,
    queries: Vec<PackageVersionQuery>,
    depends: Digest,
    run: &Run,
  ) -> Result<(), EvalError> {
    let queries = self.stale(queries, depends);
    let Some(first) = queries.first() else {
      return Ok(());
    };
    let paths = queries
      .iter()
      .map(|query| query.path.as_slice())
      .collect::<Vec<_>>();
    let found =
      packages::package_versions(&self.backend, &self.workspace, &first.target, &paths, run)?;
    let writer = self.publisher(PackageVersionQuery::KIND, depends, run)?;
    for (query, version) in queries.iter().zip(found) {
      self.store(query, depends, version);
    }
    drop(writer);
    Ok(())
  }

  fn stale<Q: Query>(&self, queries: Vec<Q>, depends: Digest) -> Vec<Q> {
    queries
      .into_iter()
      .filter(|query| {
        self
          .load(query)
          .is_none_or(|answer| answer.depends != depends)
      })
      .collect()
  }

  fn publisher(
    &self,
    kind: &str,
    depends: Digest,
    run: &Run,
  ) -> Result<MutexGuard<'_, ()>, EvalError> {
    // A late answer from a superseded evaluation must never overwrite
    // a newer cache entry, including when the engine missed cancellation.
    // Serialise writers without making readers wait for disk I/O.
    let writer = lock(&self.publishing);
    if run.cancel.is_cancelled() || self.depends() != depends {
      return Err(EvalError::Cancelled {
        command: format!("the {kind} query"),
      });
    }
    Ok(writer)
  }

  fn depends(&self) -> Digest {
    *lock(&self.revision).get_or_insert_with(|| {
      hash_key(&(
        self.backend.cache_key(),
        *SCRIPTS,
        &self.workspace.inputs_key,
        self.workspace.context.import_from_derivation,
        fingerprint(self.workspace.root.as_slice()),
        // User context files lie outside the workspace root.
        self
          .workspace
          .contexts
          .files()
          .map(|(_, file)| stamp(file))
          .collect::<Vec<_>>(),
      ))
    })
  }

  fn load<Q: Query>(&self, query: &Q) -> Option<Arc<Stored<Q::Output>>> {
    let key = query.key_digest();
    let remembered = lock(&self.memory).get::<Q>(&key);
    if remembered.is_some() || !Q::PERSIST {
      return remembered;
    }
    let answer = self.cache.as_ref()?.load::<Answer<Q::Output>>(
      self.workspace.root.as_deref(),
      Q::KIND,
      &key,
    )?;
    let stored = Arc::new(Stored {
      depends: answer.depends,
      value:   Arc::new(answer.value),
    });
    // An evaluation may have finished while reading the cache.
    let mut memory = lock(&self.memory);
    let newer = memory.get::<Q>(&key);
    if newer.is_some() {
      return newer;
    }
    memory.insert::<Q>(key, Arc::clone(&stored));
    drop(memory);
    Some(stored)
  }

  fn store<Q: Query>(&self, query: &Q, depends: Digest, value: Q::Output) -> Arc<Q::Output> {
    let key = query.key_digest();
    let answer = Answer { depends, value };
    if Q::PERSIST
      && let Some(cache) = &self.cache
    {
      // A cache that cannot be written only costs the next start a query.
      let _ = cache.store(self.workspace.root.as_deref(), Q::KIND, &key, &answer);
      cache.clean_if_due();
    }
    let value = Arc::new(answer.value);
    let stored = Arc::new(Stored {
      depends,
      value: Arc::clone(&value),
    });
    lock(&self.memory).insert::<Q>(key, stored);
    value
  }
}

fn work(shared: &Shared) {
  if let Some(cache) = &shared.cache {
    cache.clean_if_due();
  }
  loop {
    let job = {
      let mut state = lock(&shared.state);
      loop {
        if state.stop {
          return;
        }
        let urgent = state.pending.iter().position(|job| job.urgent);
        let next = urgent
          .and_then(|index| state.pending.remove(index))
          .or_else(|| state.pending.pop_front())
          .or_else(|| versions_job(&mut state.versions));
        if let Some(job) = next {
          let cancel = Cancel::new();
          state.running = Some((job.key.clone(), job.depends, cancel.clone()));
          break (job, cancel);
        }
        state = shared
          .wake
          .wait(state)
          .unwrap_or_else(PoisonError::into_inner);
      }
    };
    let (job, cancel) = job;
    let run = Run {
      limits: if job.kind == PARAMETERS {
        shared.light
      } else {
        shared.heavy
      },
      cancel,
    };
    let error = (job.task)(shared, &run);
    lock(&shared.state).running = None;
    // A cancelled run was superseded; the run replacing it reports.
    let cancelled = run.cancel.is_cancelled();
    if !cancelled && job.kind != PARAMETERS && job.kind != BATCH {
      let _ = shared.events.send(Event {
        kind: job.kind,
        identity: job.id,
        error,
      });
    }
  }
}

fn versions_job(versions: &mut VecDeque<(PackageVersionQuery, Digest)>) -> Option<Job> {
  let (first, depends) = versions.front()?;
  let (target, depends) = (first.target.clone(), *depends);
  let mut batch = Vec::new();
  while batch.len() < VERSIONS
    && versions
      .front()
      .is_some_and(|(query, queued)| query.target == target && *queued == depends)
  {
    batch.extend(versions.pop_front().map(|(query, _)| query));
  }
  let id = batch
    .iter()
    .map(Query::identity)
    .collect::<Vec<_>>()
    .join("\n");
  Some(Job {
    key: JobKey::Versions,
    depends,
    kind: PackageVersionQuery::KIND,
    id,
    urgent: false,
    task: Box::new(move |shared, run| {
      let answered = shared.versions(batch, depends, run);
      answered.err().map(|error| crate::error_chain(&error))
    }),
  })
}
