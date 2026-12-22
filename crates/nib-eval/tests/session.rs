//! The fake Nix logs overlapping runs and reads its delay and response from
//! files so the tests can change them between refreshes.

#![cfg(unix)]
#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{
  fs,
  path::Path,
  sync::mpsc::Receiver,
  time::{Duration, Instant},
};

use nib_config::{Contexts, EvalSection};
use nib_eval::{
  Cache,
  Cancel,
  Digest,
  EvalError,
  Implementation,
  Kind,
  Limits,
  NixCli,
  Run,
  hash_key,
  query::DiagnosticsQuery,
  session::{Event, Query, Session},
  snapshot::{EvalSnapshot, cached},
  target::{Configuration, Origin, Target},
  workspace::Workspace,
};
use nib_test::Scratch;

struct Fake {
  scratch: Scratch,
}

impl Fake {
  fn new() -> Self {
    let scratch = Scratch::new();
    let d = scratch.path().display();
    let script = format!(
      r#"#!/bin/sh
delay="$(cat {d}/delay)"
echo "start $$" >> {d}/log
for pid in $(cat {d}/live 2>/dev/null); do
  kill -0 "$pid" 2>/dev/null && echo overlap >> {d}/log
done
echo $$ >> {d}/live
sleep "$delay" </dev/null >/dev/null 2>&1 &
wait $!
echo "end $$" >> {d}/log
[ -f {d}/stderr ] && cat {d}/stderr >&2
cat {d}/answer
[ -f {d}/status ] && exit "$(cat {d}/status)"
exit 0
"#
    );
    scratch.programs("bin", &["nix", "nix-instantiate"], &script);
    let fake = Self { scratch };
    fake.set("delay", "0");
    fake.set("answer", "1");
    fake.edit("{ }");
    fake
  }

  fn set(&self, file: &str, text: &str) {
    self.scratch.write(file, text);
  }

  fn edit(&self, text: &str) {
    self.set("workspace/default.nix", text);
  }

  fn log(&self) -> String {
    fs::read_to_string(self.scratch.path().join("log")).unwrap_or_default()
  }

  fn session(&self) -> (Session, Receiver<Event>) {
    let limits = Limits {
      timeout:       Duration::from_secs(20),
      max_memory_mb: None,
    };
    let backend = NixCli::new(
      &self.scratch.path().join("bin/nix").display().to_string(),
      limits,
    );
    assert!(backend.is_ok(), "{backend:?}");
    let backend = backend
      .unwrap_or_else(|_| unreachable!())
      .with_implementation(Implementation {
        kind:   Kind::CppNix,
        banner: "nix (Nix) fake".to_owned(),
      });
    let root = self.scratch.path().join("workspace");
    let workspace = Workspace::open(
      Contexts::outside_project(Some(root), &[]),
      &EvalSection::default(),
      &[],
      None,
    );
    Session::new(
      backend,
      workspace,
      Some(Cache::new(self.scratch.path().join("cache"))),
      limits,
      limits,
    )
  }
}

fn answer(backend: &NixCli, workspace: &Workspace, run: &Run) -> Result<u64, EvalError> {
  let value = backend.eval("null", &workspace.context, run)?;
  Ok(value.as_u64().unwrap_or_default())
}

#[derive(Clone)]
struct Light;

impl Query for Light {
  type Output = u64;

  const HEAVY: bool = false;
  const PERSIST: bool = true;
  const KIND: &'static str = "light";

  fn identity(&self) -> String {
    String::new()
  }

  fn key_digest(&self) -> Digest {
    hash_key(&Self::KIND)
  }

  fn evaluate(&self, backend: &NixCli, workspace: &Workspace, run: &Run) -> Result<u64, EvalError> {
    answer(backend, workspace, run)
  }
}

#[derive(Clone)]
struct Heavy(u32);

impl Query for Heavy {
  type Output = u64;

  const HEAVY: bool = true;
  const KIND: &'static str = "heavy";

  fn identity(&self) -> String {
    self.0.to_string()
  }

  fn key_digest(&self) -> Digest {
    hash_key(&(Self::KIND, self.0))
  }

  fn evaluate(&self, backend: &NixCli, workspace: &Workspace, run: &Run) -> Result<u64, EvalError> {
    answer(backend, workspace, run)
  }
}

fn next(events: &Receiver<Event>) -> Option<Event> {
  events.recv_timeout(Duration::from_secs(20)).ok()
}

#[test]
fn stale_then_fresh() {
  let fake = Fake::new();
  let (session, events) = fake.session();
  assert!(session.cached(&Light).is_none());
  let first = session.run(Light, &Cancel::new());
  assert_eq!(first.ok().as_deref(), Some(&1));
  assert!(
    session
      .cached(&Light)
      .is_some_and(|cached| cached.fresh && *cached.value == 1)
  );
  fake.set("answer", "2");
  fake.edit("{ a = 1; }");
  session.invalidate();
  let stale = session.cached(&Light);
  assert!(stale.is_some_and(|cached| !cached.fresh && *cached.value == 1));
  session.refresh(Light);
  let event = next(&events);
  assert_eq!(
    event.map(|event| (event.kind, event.error)),
    Some(("light", None))
  );
  assert!(
    session
      .cached(&Light)
      .is_some_and(|cached| cached.fresh && *cached.value == 2)
  );
  // A fresh answer is not computed again.
  let starts = fake.log().matches("start").count();
  session.refresh(Light);
  assert_eq!(session.run(Light, &Cancel::new()).ok().as_deref(), Some(&2));
  assert_eq!(fake.log().matches("start").count(), starts);
  drop(session);
  let (again, _events) = fake.session();
  assert!(
    again
      .cached(&Light)
      .is_some_and(|cached| cached.fresh && *cached.value == 2)
  );
}

fn started(log: &str, n: usize) -> Option<u32> {
  log
    .lines()
    .filter_map(|line| line.strip_prefix("start "))
    .nth(n)
    .and_then(|pid| pid.parse().ok())
}

fn wait_for(condition: impl Fn() -> bool) -> bool {
  let deadline = Instant::now() + Duration::from_secs(10);
  while Instant::now() < deadline {
    if condition() {
      return true;
    }
    std::thread::sleep(Duration::from_millis(10));
  }
  false
}

#[test]
fn superseded_run_is_killed() {
  let fake = Fake::new();
  let (session, events) = fake.session();
  fake.set("delay", "30");
  session.refresh(Heavy(0));
  assert!(wait_for(|| started(&fake.log(), 0).is_some()));
  let first = started(&fake.log(), 0).unwrap_or_default();
  fake.set("delay", "0");
  fake.set("answer", "7");
  fake.edit("{ b = 1; }");
  session.invalidate();
  let begun = Instant::now();
  session.refresh(Heavy(0));
  let event = next(&events);
  assert_eq!(event.map(|event| event.error), Some(None));
  assert!(begun.elapsed() < Duration::from_secs(10));
  assert!(
    !Path::new(&format!("/proc/{first}")).exists(),
    "{first} is alive"
  );
  assert!(!fake.log().contains(&format!("end {first}")));
  assert!(
    session
      .cached(&Heavy(0))
      .is_some_and(|cached| cached.fresh && *cached.value == 7)
  );
  // The cancelled run sent nothing.
  assert!(events.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn heavy_runs_never_overlap() {
  let fake = Fake::new();
  let (session, events) = fake.session();
  fake.set("delay", "0.2");
  for id in 0..4 {
    session.refresh(Heavy(id));
  }
  // `run` of a heavy query goes through the same queue.
  let ran = session.run(Heavy(9), &Cancel::new());
  assert_eq!(ran.ok().as_deref(), Some(&1));
  let mut identities = (0..5)
    .filter_map(|_| next(&events))
    .map(|event| event.identity)
    .collect::<Vec<_>>();
  identities.sort();
  assert_eq!(identities, ["0", "1", "2", "3", "9"]);
  let log = fake.log();
  assert_eq!(log.matches("start").count(), 5, "{log}");
  assert!(!log.contains("overlap"), "{log}");
}

#[test]
fn stale_diagnostics_are_not_reported() {
  let fake = Fake::new();
  let (session, events) = fake.session();
  let root = session.workspace().root.clone().unwrap_or_default();
  let file = root.join("default.nix");
  let target = Target::new(session.workspace(), Configuration {
    origin: Origin::Configured,
    name:   "default.nix".to_owned(),
  });

  // Cache a rebuild error mentioning `default.nix`.
  fake.set("answer", "");
  fake.set(
    "stderr",
    &format!(
      "error: The option `age` does not exist.\n- In {}:\n",
      file.display()
    ),
  );
  fake.set("status", "1");
  session.refresh(DiagnosticsQuery {
    target: target.clone(),
  });
  let event = next(&events);
  assert_eq!(
    event.map(|event| (event.kind, event.error)),
    Some((DiagnosticsQuery::KIND, None))
  );
  let mut evaluation =
    EvalSnapshot::for_target(session.workspace(), &target, cached(&session, &target));
  assert!(
    evaluation
      .problems(&file)
      .iter()
      .any(|problem| problem.message.contains("age")),
    "{:?}",
    evaluation.problems(&file)
  );

  // Diagnostics persist, so a restarted session with unchanged
  // files loads fresh diagnostics from disk.
  {
    let (restarted, _events) = fake.session();
    let restarted_cached = cached(&restarted, &target);
    assert!(
      restarted_cached
        .diagnostics
        .as_ref()
        .is_some_and(|d| d.fresh)
    );
    let fresh_eval = EvalSnapshot::for_target(session.workspace(), &target, restarted_cached);
    assert!(
      fresh_eval
        .problems(&file)
        .iter()
        .any(|problem| problem.message.contains("age")),
      "{:?}",
      fresh_eval.problems(&file)
    );
  }

  // External disk change invalidates the fingerprint without rebuilding
  // diagnostics.
  fake.edit("{ networking.hostName = \"host\"; }");
  session.invalidate();
  let stale = cached(&session, &target);
  assert!(stale.diagnostics.as_ref().is_some_and(|d| !d.fresh));
  evaluation.update(stale);
  assert_eq!(evaluation.problems(&file), Vec::new());

  // A failed refresh keeps the previous cached answer as stale and must not
  // resurface it.
  fake.set(
    "stderr",
    "nix process crashed without an evaluation error\n",
  );
  session.refresh(DiagnosticsQuery {
    target: target.clone(),
  });
  let failed = next(&events);
  assert!(
    failed
      .as_ref()
      .is_some_and(|event| event.kind == DiagnosticsQuery::KIND && event.error.is_some()),
    "{failed:?}"
  );
  evaluation.update(cached(&session, &target));
  assert_eq!(evaluation.problems(&file), Vec::new());

  // A restarted session loads the stale diagnostics from disk and withholds
  // them after the external edit.
  drop(session);
  let (restarted, _events) = fake.session();
  let from_disk = cached(&restarted, &target);
  assert!(from_disk.diagnostics.as_ref().is_some_and(|d| !d.fresh));
  let restarted_eval = EvalSnapshot::for_target(restarted.workspace(), &target, from_disk);
  assert_eq!(restarted_eval.problems(&file), Vec::new());
}
