//! Pipe operator diagnostics recorded by `cargo xtask record`.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{fs, path::Path, time::Duration};

use nib_eval::{EvalError, builtins::parse_pipe_probe, process::error_message};
use serde_json::Value;

fn outcome(name: &str) -> Result<Result<String, EvalError>, String> {
  let path = Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("tests/fixtures/pipe-probe")
    .join(format!("{name}.json"));
  let text = fs::read_to_string(&path).map_err(|error| error.to_string())?;
  let recorded = serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())?;
  let field = |key: &str| {
    recorded
      .get(key)
      .and_then(Value::as_str)
      .unwrap_or_default()
      .to_owned()
  };
  Ok(
    if recorded.get("exit_code").and_then(Value::as_i64) == Some(0) {
      Ok(field("stdout"))
    } else {
      Err(EvalError::Failed {
        command: "nix-instantiate".to_owned(),
        status:  "exit status: 1".to_owned(),
        stderr:  error_message(&field("stderr")),
      })
    },
  )
}

#[test]
fn reads_recorded_probes() {
  for (name, expected) in [
    ("cppnix-2.36-enabled", Some(true)),
    ("cppnix-2.36-disabled", Some(false)),
    ("lix-2.95-enabled", Some(true)),
    ("lix-2.95-disabled", Some(false)),
  ] {
    let outcome = outcome(name);
    assert!(outcome.is_ok(), "{name}: {outcome:?}");
    let Ok(outcome) = outcome else { continue };
    assert_eq!(parse_pipe_probe(&outcome), expected, "{name}: {outcome:?}");
  }
}

#[test]
fn other_outcomes_are_inconclusive() {
  let failed = |stderr: &str| {
    Err(EvalError::Failed {
      command: "nix-instantiate".to_owned(),
      status:  "exit status: 1".to_owned(),
      stderr:  error_message(stderr),
    })
  };
  assert_eq!(
    parse_pipe_probe(&failed("error: syntax error, unexpected end of file\n")),
    None
  );
  assert_eq!(
    parse_pipe_probe(&failed("error: cannot open connection to remote store\n")),
    None
  );
  assert_eq!(
    parse_pipe_probe(&Err(EvalError::Timeout {
      command: "nix-instantiate".to_owned(),
      limit:   Duration::from_secs(1),
    })),
    None
  );
  assert_eq!(parse_pipe_probe(&Ok("2\n".to_owned())), None);
}
