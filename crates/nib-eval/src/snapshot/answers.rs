//! The answers one configuration's evaluation is built from.

use nib_analysis::types::ModuleArguments;

use crate::{
  eval::json_literal,
  query::{
    DiagnosticsQuery,
    InstancesQuery,
    ModuleArgumentsQuery,
    ModuleGraphQuery,
    OptionTreeQuery,
    PackageNamesQuery,
    diagnostics::Diagnostics,
    graph::ModuleGraph,
    options::OptionTree,
    packages::PackageNames,
  },
  session::{Batch, Cached, Event, Part, Query, Session},
  target::{Instance, TARGET_NIX, Target},
};

/// Cached query answers for a single configuration.
#[derive(Clone, Debug, Default)]
pub struct Answers {
  pub graph:       Option<Cached<ModuleGraph>>,
  /// The names passed to modules.
  pub arguments:   Option<Cached<ModuleArguments>>,
  pub packages:    Option<Cached<PackageNames>>,
  pub options:     Option<Cached<OptionTree>>,
  /// What a rebuild reports.
  pub diagnostics: Option<Cached<Diagnostics>>,
  /// The configurations of other module systems inside this one.
  pub instances:   Option<Cached<Vec<Instance>>>,
  /// The answers about each of [`Answers::instances`].
  pub nested:      Vec<Self>,
}

impl Answers {
  fn collect(session: &Session, target: &Target, stale: bool) -> Self {
    fn get<Q: Query>(session: &Session, query: &Q, stale: bool) -> Option<Cached<Q::Output>> {
      session.cached(query).filter(|answer| stale || answer.fresh)
    }
    let instances = get(session, &InstancesQuery::from(target.clone()), stale);
    Self {
      graph: get(session, &ModuleGraphQuery::from(target.clone()), stale),
      arguments: get(session, &ModuleArgumentsQuery::from(target.clone()), stale),
      packages: get(session, &PackageNamesQuery::from(target.clone()), stale),
      options: get(session, &OptionTreeQuery::from(target.clone()), stale),
      diagnostics: get(
        session,
        &DiagnosticsQuery {
          target: target.clone(),
        },
        stale,
      ),
      nested: instances
        .iter()
        .flat_map(|instances| instances.value.iter())
        .map(|instance| Self::collect(session, &target.nested(instance), stale))
        .collect(),
      instances,
    }
  }
}

/// Query kinds run together in a [`batch`], in order. The instances come last,
/// since finding them evaluates the values of options.
const FEEDS: &[&str] = &[
  ModuleGraphQuery::KIND,
  ModuleArgumentsQuery::KIND,
  PackageNamesQuery::KIND,
  OptionTreeQuery::KIND,
  InstancesQuery::KIND,
];

/// Whether a refresh of this query kind can change [`Answers`].
#[must_use]
pub fn feeds(kind: &str) -> bool {
  kind == DiagnosticsQuery::KIND || FEEDS.contains(&kind)
}

// Queries for `target`, selected via `selector` from the shared batch
// expression.
fn parts(session: &Session, target: &Target, selector: &str) -> Vec<(String, Box<dyn Part>)> {
  let mut options = OptionTreeQuery::from(target.clone());
  // The exclusions of the last tree spare the retries they cost.
  if let Some(stale) = session.cached(&options) {
    options.excluded.clone_from(&stale.value.excluded);
  }
  let parts: [Box<dyn Part>; 5] = [
    Box::new(ModuleGraphQuery::from(target.clone())),
    Box::new(ModuleArgumentsQuery::from(target.clone())),
    Box::new(PackageNamesQuery::from(target.clone())),
    Box::new(options),
    Box::new(InstancesQuery::from(target.clone())),
  ];
  parts.map(|part| (selector.to_owned(), part)).into()
}

fn batch(session: &Session, target: &Target) -> Batch {
  Batch::new(
    target.id(),
    target.expression.clone(),
    parts(session, target, "target"),
    false,
  )
}

// Builds batched queries for all nested configurations under `target`
// (evaluating `target` once); returns `None` until a fresh instance list is
// available.
fn nested_batch(session: &Session, target: &Target) -> Option<(Batch, Vec<Target>)> {
  let instances = session
    .cached(&InstancesQuery::from(target.clone()))
    .filter(|instances| instances.fresh && !instances.value.is_empty())?
    .value;
  let targets = instances
    .iter()
    .map(|instance| target.nested(instance))
    .collect::<Vec<_>>();
  let parts = targets
    .iter()
    .enumerate()
    .flat_map(|(index, nested)| {
      parts(
        session,
        nested,
        &format!("(builtins.elemAt target {index})"),
      )
    })
    .collect();
  let expression = format!(
    "let parent = {}; in builtins.map (instance: ({TARGET_NIX}).child parent instance) {}",
    target.expression,
    json_literal(&instances),
  );
  let batch = Batch::new(
    format!("nested in {}", target.id()),
    expression,
    parts,
    false,
  );
  Some((batch, targets))
}

/// Returns the answers stored for `target`, without evaluating.
#[must_use]
pub fn cached(session: &Session, target: &Target) -> Answers {
  Answers::collect(session, target, true)
}

/// Queues stale or missing answers, including diagnostics only for `rebuild`.
///
/// Nested configurations are queued once the instance list finishes
/// ([`refresh_found`]).
pub fn refresh(session: &Session, target: &Target, rebuild: bool) {
  session.refresh_batch(batch(session, target));
  refresh_nested(session, target);
  if rebuild {
    session.refresh(DiagnosticsQuery {
      target: target.clone(),
    });
  }
}

fn refresh_nested(session: &Session, target: &Target) {
  if let Some((batch, targets)) = nested_batch(session, target) {
    session.refresh_batch(batch);
    for nested in &targets {
      refresh_nested(session, nested);
    }
  }
}

/// Whether `event` matches `target` or one of its nested configurations.
#[must_use]
pub fn concerns(target: &Target, event: &Event) -> bool {
  event
    .identity
    .strip_prefix(&target.id())
    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
}

/// Continues [`refresh`] for `target` after `event` completes, queueing nested
/// configurations once their instances are discovered.
pub fn refresh_found(session: &Session, target: &Target, event: &Event) {
  if event.kind != InstancesQuery::KIND || event.error.is_some() {
    return;
  }
  if event.identity == target.id() {
    refresh_nested(session, target);
    return;
  }
  let instances = session.cached(&InstancesQuery::from(target.clone()));
  for instance in instances.iter().flat_map(|instances| &*instances.value) {
    refresh_found(session, &target.nested(instance), event);
  }
}

/// Collects answers other than rebuild diagnostics and reports each failure.
#[must_use]
pub fn run(session: &Session, target: &Target) -> (Answers, Vec<String>) {
  fn nested(session: &Session, target: &Target, failed: &mut Vec<Event>) {
    if let Some((batch, targets)) = nested_batch(session, target) {
      failed.extend(session.run_batch(batch));
      for target in &targets {
        nested(session, target, failed);
      }
    }
  }
  let mut failed = session.run_batch(batch(session, target));
  nested(session, target, &mut failed);
  let errors = failed
    .iter()
    .map(|event| {
      let what = event.kind;
      let error = event.error.as_deref().unwrap_or_default();
      if event.identity == target.id() {
        format!("{what}: {error}")
      } else {
        format!("{what} of {}: {error}", event.identity)
      }
    })
    .collect();
  (Answers::collect(session, target, false), errors)
}
