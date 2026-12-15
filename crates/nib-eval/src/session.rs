//! Cached answers and background evaluation for one workspace.
//!
//! [`Session::cached`] can return stale answers while [`Session::refresh`]
//! updates them. Configuration queries share a fingerprint until
//! [`Session::invalidate`]. Package signatures track their source separately.

use std::{
  any::Any,
  collections::{HashMap, VecDeque},
  sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, mpsc},
  thread,
};

use nib_analysis::arguments::{PackageFunction, Parameters};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
  Answer,
  Cache,
  Cancel,
  EvalError,
  Limits,
  NixCli,
  Run,
  cache::{MAX_AGE, MAX_BYTES},
  fingerprint::fingerprint,
  lock,
  query::{PackageVersionQuery, packages},
  workspace::Workspace,
};

/// A question the session can answer and cache.
pub trait Query: Send + Sync + 'static {
  type Output: Clone + Serialize + DeserializeOwned + Send + Sync + 'static;

  /// The kind of question, part of the cache file name.
  const KIND: &'static str;

  /// Whether the worker must serialise this query with other heavy queries.
  const HEAVY: bool;

  /// Identifies the configuration and arguments within this query kind.
  fn identity(&self) -> String;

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
  depends: String,
  value:   Arc<T>,
}

struct Job {
  key:     String,
  depends: String,
  kind:    &'static str,
  id:      String,
  task:    Task,
}

const PARAMETERS: &str = "parameters";

const VERSIONS: usize = 64;

#[derive(Default)]
struct State {
  // Unlike configuration queries these don't depend on a chosen target.
  parameters: HashMap<String, (Option<Arc<Parameters>>, bool)>,
  pending:    VecDeque<Job>,
  versions:   VecDeque<(PackageVersionQuery, String)>,
  running:    Option<(String, String, Cancel)>,
  stop:       bool,
}

struct Shared {
  backend:   NixCli,
  workspace: Workspace,
  cache:     Option<Cache>,
  light:     Limits,
  heavy:     Limits,
  revision:  Mutex<Option<String>>,
  publish:   Mutex<()>,
  memory:    Mutex<HashMap<String, Arc<dyn Any + Send + Sync>>>,
  state:     Mutex<State>,
  wake:      Condvar,
  events:    mpsc::Sender<Event>,
}

impl Session {
  /// Starts the workspace worker and returns its event receiver.
  ///
  /// The worker cleans `cache` before its first job. Package signatures
  /// and light on-demand queries use `light`. Other worker jobs use `heavy`.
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
      publish: Mutex::default(),
      memory: Mutex::new(HashMap::new()),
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

  /// Returns the workspace.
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
    if let Some((key, _, cancel)) = &state.running
      && key == PackageVersionQuery::KIND
    {
      cancel.cancel();
    }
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
    let stale = queries
      .into_iter()
      .filter(|query| {
        self
          .shared
          .load(query)
          .is_none_or(|answer| answer.depends != depends)
      })
      .collect::<Vec<_>>();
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
        Some((_, queued)) => queued.clone_from(&depends),
        None => state.versions.push_back((query, depends.clone())),
      }
    }
    drop(state);
    self.shared.wake.notify_all();
  }

  fn enqueue<Q: Query>(
    &self,
    query: Q,
    depends: String,
    reply: Option<mpsc::Sender<Result<Arc<Q::Output>, EvalError>>>,
  ) {
    let key = self.shared.key::<Q>(&query);
    let id = query.identity();
    let background = reply.is_none();
    let queued = depends.clone();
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
    let mut state = lock(&self.shared.state);
    // A stopped session's worker is gone; dropping `reply` with the task
    // tells a waiting caller.
    if state.stop {
      return;
    }
    if let Some((running, running_depends, cancel)) = &state.running
      && *running == key
    {
      if *running_depends != depends {
        cancel.cancel();
      } else if background && !cancel.is_cancelled() {
        return;
      }
    }
    if background
      && state
        .pending
        .iter()
        .any(|job| job.key == key && job.depends == depends)
    {
      return;
    }
    state.pending.retain(|job| job.key != key);
    state.pending.push_back(Job {
      key,
      depends,
      kind: Q::KIND,
      id,
      task,
    });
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
      return answer.clone();
    }
    if state.stop || state.pending.len() >= 16 {
      return (None, !state.stop);
    }
    state.parameters.insert(key.clone(), (None, true));
    let (root, path) = (function.root.clone(), function.path.clone());
    let job = Job {
      key: key.clone(),
      depends: String::new(),
      kind: PARAMETERS,
      id,
      task: Box::new(move |shared, run| {
        let publish = |value: Option<Parameters>, pending| {
          let mut state = lock(&shared.state);
          if !run.cancel.is_cancelled()
            && let Some(answer) = state.parameters.get_mut(&key)
          {
            *answer = (value.map(Arc::new), pending);
          }
        };
        let answer = crate::query::arguments::function_args(
          &shared.backend,
          shared.cache.as_ref(),
          &root,
          &path,
          run,
          |warm| publish(Some(warm), true),
        );
        publish(answer, false);
        None
      }),
    };
    state.pending.push_back(job);
    drop(state);
    self.shared.wake.notify_one();
    (None, true)
  }

  /// Cancels pending signature lookups and clears their in-memory results.
  pub fn invalidate_parameters(&self) {
    let mut state = lock(&self.shared.state);
    // A new request can reuse the key before the old process exits.
    // Cancel under the publication lock so its late result is discarded.
    if let Some((key, _, cancel)) = &state.running
      && state.parameters.contains_key(key)
    {
      cancel.cancel();
    }
    state.pending.retain(|job| job.kind != PARAMETERS);
    state.parameters.clear();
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
    depends: String,
    run: &Run,
  ) -> Result<Arc<Q::Output>, EvalError> {
    let value = query.evaluate(&self.backend, &self.workspace, run)?;
    let writer = self.publishing(Q::KIND, &depends, run)?;
    let value = self.store(query, depends, value);
    drop(writer);
    Ok(value)
  }

  fn versions(
    &self,
    queries: Vec<PackageVersionQuery>,
    depends: &str,
    run: &Run,
  ) -> Result<(), EvalError> {
    let queries = queries
      .into_iter()
      .filter(|query| {
        self
          .load(query)
          .is_none_or(|answer| answer.depends != depends)
      })
      .collect::<Vec<_>>();
    let Some(first) = queries.first() else {
      return Ok(());
    };
    let paths = queries
      .iter()
      .map(|query| query.path.as_slice())
      .collect::<Vec<_>>();
    let found =
      packages::package_versions(&self.backend, &self.workspace, &first.target, &paths, run)?;
    let writer = self.publishing(PackageVersionQuery::KIND, depends, run)?;
    for (query, version) in queries.iter().zip(found) {
      self.store(query, depends.to_owned(), version);
    }
    drop(writer);
    Ok(())
  }

  fn publishing(
    &self,
    kind: &str,
    depends: &str,
    run: &Run,
  ) -> Result<MutexGuard<'_, ()>, EvalError> {
    // A late answer from a superseded evaluation must never overwrite
    // a newer cache entry, including when the engine missed cancellation.
    // Serialise writers without making readers wait for disk I/O.
    let writer = lock(&self.publish);
    if run.cancel.is_cancelled() || self.depends() != depends {
      return Err(EvalError::Cancelled {
        command: format!("the {kind} query"),
      });
    }
    Ok(writer)
  }

  fn depends(&self) -> String {
    lock(&self.revision)
      .get_or_insert_with(|| {
        format!(
          "{}\ninputs {}\nifd {}\nfiles {}",
          self.backend.cache_key(),
          self.workspace.inputs_key,
          self.workspace.context.import_from_derivation,
          fingerprint(std::slice::from_ref(&self.workspace.root))
        )
      })
      .clone()
  }

  fn key<Q: Query>(&self, query: &Q) -> String {
    format!(
      "{}\n{}\n{}",
      self.workspace.root.display(),
      Q::KIND,
      query.identity()
    )
  }

  fn load<Q: Query>(&self, query: &Q) -> Option<Arc<Stored<Q::Output>>> {
    let key = self.key(query);
    let remembered = lock(&self.memory)
      .get(&key)
      .and_then(|any| Arc::clone(any).downcast::<Stored<Q::Output>>().ok());
    if remembered.is_some() {
      return remembered;
    }
    let answer = self
      .cache
      .as_ref()?
      .load::<Answer<Q::Output>>(&answer_kind::<Q>(), &key)?;
    let stored = Arc::new(Stored {
      depends: answer.depends,
      value:   Arc::new(answer.value),
    });
    // An evaluation may have finished while reading the cache.
    let mut memory = lock(&self.memory);
    Arc::clone(memory.entry(key).or_insert(stored))
      .downcast()
      .ok()
  }

  fn store<Q: Query>(&self, query: &Q, depends: String, value: Q::Output) -> Arc<Q::Output> {
    let key = self.key(query);
    let answer = Answer { depends, value };
    if let Some(cache) = &self.cache {
      // A cache that cannot be written only costs the next start a query.
      let _ = cache.store(&answer_kind::<Q>(), &key, &answer);
    }
    let value = Arc::new(answer.value);
    let stored = Stored {
      depends: answer.depends,
      value:   Arc::clone(&value),
    };
    lock(&self.memory).insert(key, Arc::new(stored) as Arc<dyn Any + Send + Sync>);
    value
  }
}

// Keep one file per query so stale answers survive dependency changes.
fn answer_kind<Q: Query>() -> String {
  format!("answer-{}", Q::KIND)
}

fn work(shared: &Shared) {
  if let Some(cache) = &shared.cache {
    cache.clean(MAX_BYTES, MAX_AGE);
  }
  loop {
    let job = {
      let mut state = lock(&shared.state);
      loop {
        if state.stop {
          return;
        }
        let next = state.pending.pop_front();
        if let Some(job) = next.or_else(|| versions_job(&mut state.versions)) {
          let cancel = Cancel::new();
          state.running = Some((job.key.clone(), job.depends.clone(), cancel.clone()));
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
    if !cancelled && job.kind != PARAMETERS {
      let _ = shared.events.send(Event {
        kind: job.kind,
        identity: job.id,
        error,
      });
    }
  }
}

fn versions_job(versions: &mut VecDeque<(PackageVersionQuery, String)>) -> Option<Job> {
  let (first, depends) = versions.front()?;
  let (target, depends) = (first.target.clone(), depends.clone());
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
  let queued = depends.clone();
  Some(Job {
    key: PackageVersionQuery::KIND.to_owned(),
    depends,
    kind: PackageVersionQuery::KIND,
    id,
    task: Box::new(move |shared, run| {
      let answered = shared.versions(batch, &queued, run);
      answered.err().map(|error| crate::error_chain(&error))
    }),
  })
}
