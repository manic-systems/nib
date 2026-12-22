//! Lazy probing of argument values from `context.nix` files.

use std::{
  collections::{BTreeMap, HashMap},
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_analysis::types::{Root, SourcePosition, Type, ValueId};

use crate::{
  Cancel,
  EvalError,
  EvalFailure,
  bindings::{Binding, Bindings, Given, loader},
  query::values::{Place, ValueDetail, ValueQuery, ValueSource},
  session::{Batch, Cached, Part, Session},
};

/// Lazily probes `context.nix` argument values one attribute at a time on
/// demand.
#[derive(Clone)]
pub struct ContextValues {
  session: Arc<Session>,
  sources: Arc<HashMap<ValueId, ValueSource>>,
}

impl ContextValues {
  #[must_use]
  pub fn new(session: Arc<Session>, bindings: &Bindings) -> Self {
    let workspace = session.workspace();
    let entries = bindings.entries.values().flat_map(sources_of);
    let own = workspace.contexts.files().map(|(_, file)| own_source(file));
    let sources = entries
      .chain(own)
      .map(|source| (source.id(workspace), source))
      .collect();
    Self {
      session,
      sources: Arc::new(sources),
    }
  }

  /// Returns the `{ flake, root }` argument root when `file` is itself a
  /// `context.nix`.
  pub(crate) fn own_arguments(&self, file: &Path) -> Option<Vec<ValueId>> {
    let id = own_source(file).id(self.session.workspace());
    self.sources.contains_key(&id).then(|| vec![id])
  }

  /// Returns the argument value roots for `binding`, or `None` for a module
  /// target.
  pub(crate) fn arguments_of(&self, binding: &Binding) -> Option<Vec<ValueId>> {
    (binding.given != Given::Module).then(|| {
      sources_of(binding)
        .map(|source| source.id(self.session.workspace()))
        .collect()
    })
  }

  #[must_use]
  pub fn has(&self, root: Root) -> bool {
    matches!(root, Root::Value(id) if self.sources.contains_key(&id))
  }

  fn query(&self, root: Root, path: &[String]) -> Option<ValueQuery> {
    let Root::Value(id) = root else {
      return None;
    };
    Some(ValueQuery::new(
      self.sources.get(&id)?.clone(),
      path.to_vec(),
    ))
  }

  // Inference asks often and cannot wait, so this leaves out freshness, whose
  // check may read the disk.
  fn known(&self, root: Root, path: &[String]) -> Option<Arc<ValueDetail>> {
    self.session.stored(&self.query(root, path)?)
  }

  /// Returns the cached answer for `path`, queueing background evaluation of
  /// `path` and any missing or stale ancestor paths.
  #[must_use]
  pub fn detail(&self, root: Root, path: &[String]) -> Option<Cached<ValueDetail>> {
    let detail = self.session.cached(&self.query(root, path)?);
    if let Some(batch) = self.batch(self.queries(root, path)) {
      self.session.refresh_batch(batch);
    }
    detail
  }

  /// Synchronously evaluates `wanted` paths and all of their ancestor paths.
  ///
  /// # Errors
  ///
  /// Fails on process failure, timeout, cancellation or malformed output.
  pub fn load(&self, wanted: &[(Root, Arc<[String]>)], cancel: &Cancel) -> Result<(), EvalError> {
    let mut queries = Vec::new();
    for query in wanted
      .iter()
      .flat_map(|(root, path)| self.queries(*root, path))
    {
      if !queries.contains(&query) {
        queries.push(query);
      }
    }
    let mut by_file = BTreeMap::<PathBuf, Vec<ValueQuery>>::new();
    for query in queries {
      by_file
        .entry(query.source.file.clone())
        .or_default()
        .push(query);
    }
    for (_, queries) in by_file {
      if cancel.is_cancelled() {
        return Err(EvalError::Cancelled {
          command: "the value query".to_owned(),
        });
      }
      let Some(batch) = self.batch(queries) else {
        continue;
      };
      if let Some(event) = self.session.run_batch(batch).into_iter().next() {
        return Err(EvalError::Evaluation(EvalFailure::message(
          event.error.unwrap_or_default(),
        )));
      }
    }
    Ok(())
  }

  // Groups `queries` for a single context file into one Nix process.
  fn batch(&self, queries: Vec<ValueQuery>) -> Option<Batch> {
    let first = queries.first()?;
    let file = first.source.file.clone();
    let deepest = queries
      .iter()
      .max_by_key(|query| query.path.len())
      .map_or_default(|query| query.path.join("."));
    let name = format!(
      "values {} {:?} {deepest}",
      file.display(),
      first.source.place
    );
    let target = loader(self.session.workspace(), &file);
    let parts = queries
      .into_iter()
      .map(|query| ("target".to_owned(), Box::new(query) as Box<dyn Part>))
      .collect();
    Some(Batch::new(name, target, parts, true))
  }

  // Evaluate parent paths before children so parent types are available first.
  fn queries(&self, root: Root, path: &[String]) -> Vec<ValueQuery> {
    (0..=path.len())
      .filter_map(|length| self.query(root, &path[..length]))
      .collect()
  }

  pub(crate) fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    self
      .known(root, path)?
      .as_ref()
      .as_ref()
      .ok()?
      .ty(root, path)
  }

  pub(crate) fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    let detail = self.known(root, path)?;
    Some(detail.as_ref().as_ref().ok()?.names.as_slice().into())
  }

  pub(crate) fn position(&self, root: Root, path: &[String]) -> Option<SourcePosition> {
    let detail = self.known(root, path)?;
    let info = detail.as_ref().as_ref().ok()?;
    let position = info.position.as_ref()?;
    Some(SourcePosition {
      file:   position.file.clone(),
      line:   position.line,
      column: position.column,
      source: info.source?,
    })
  }
}

fn own_source(file: &Path) -> ValueSource {
  ValueSource {
    file:  file.to_owned(),
    place: Place::Arguments,
  }
}

fn sources_of(binding: &Binding) -> impl Iterator<Item = ValueSource> + '_ {
  let count = match binding.given {
    Given::Arguments { count } => count,
    Given::Module => 0,
  };
  (0..count).map(|index| {
    let key = binding.key.clone();
    ValueSource {
      file:  binding.file.clone(),
      place: Place::Argument(key, index),
    }
  })
}
