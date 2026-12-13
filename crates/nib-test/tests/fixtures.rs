//! Compare lint and type snapshots. `NIB_BLESS=1` updates them.
//! `NIB_TEST_EVAL=1` checks marked files and expressions with Nix.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use nib_test::{Options, Outcome, fixtures_root, is_lint_group, render_case, run_all};

#[test]
fn fixtures() {
  let options = Options::from_env();
  let summary = run_all(&fixtures_root(), is_lint_group, options, |case| {
    render_case(case, options)
  });
  for (case, outcome) in &summary.cases {
    if let Outcome::Pending(reason) = outcome {
      println!("pending: {} ({reason})", case.id());
    }
  }
  println!(
    "fixtures: {} passed, {} blessed, {} pending, {} failed",
    summary.count(|outcome| *outcome == Outcome::Passed),
    summary.count(|outcome| *outcome == Outcome::Blessed),
    summary.count(|outcome| matches!(outcome, Outcome::Pending(_))),
    summary.count(|outcome| matches!(outcome, Outcome::Failed(_))),
  );
  let failures = summary.failures();
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn type_fixtures() {
  let options = Options::from_env();
  let summary = run_all(
    &fixtures_root(),
    |group| group == nib_test::types::TYPE_FIXTURES,
    options,
    |case| nib_test::types::render_case(case, options),
  );
  println!(
    "type fixtures: {} passed, {} blessed, {} failed",
    summary.count(|outcome| *outcome == Outcome::Passed),
    summary.count(|outcome| *outcome == Outcome::Blessed),
    summary.count(|outcome| matches!(outcome, Outcome::Failed(_))),
  );
  let failures = summary.failures();
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
