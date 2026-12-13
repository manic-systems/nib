//! Error snapshots cover both internal JSON records and plain text.
//! Regenerate recordings with `cargo xtask record` and
//! update snapshots with `NIB_BLESS=1`.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{fmt::Write as _, fs, path::Path};

use nib_eval::{
  EvalFailure,
  HashOutcome,
  Position,
  failure::{parse_records, parse_text},
  hash::parse_mismatch,
};
use nib_test::{Options, Outcome, compare_snapshot};

fn render_position(position: Option<&Position>) -> String {
  position.map_or_else(
    || "-".to_owned(),
    |position| {
      format!(
        "{}:{}:{}",
        position.file.display(),
        position.line,
        position.column
      )
    },
  )
}

fn render(out: &mut String, label: &str, failure: Option<&EvalFailure>) {
  let _ = writeln!(out, "-- {label}");
  let Some(failure) = failure else {
    let _ = writeln!(out, "no error");
    return;
  };
  let _ = writeln!(out, "message: {}", failure.message.replace('\n', "\\n"));
  let _ = writeln!(
    out,
    "position: {}",
    render_position(failure.position.as_ref())
  );
  for frame in &failure.trace {
    let _ = writeln!(
      out,
      "frame: {} @ {}",
      frame.message,
      render_position(frame.position.as_ref())
    );
  }
}

fn snapshot(dir: &Path) -> Result<String, String> {
  let mut cases = fs::read_dir(dir)
    .map_err(|error| error.to_string())?
    .filter_map(Result::ok)
    .map(|entry| entry.path())
    .filter(|path| path.extension().is_some_and(|ext| ext == "records"))
    .collect::<Vec<_>>();
  cases.sort();
  let mut out = String::new();
  for records in cases {
    let name = records
      .file_stem()
      .map_or_default(|stem| stem.to_string_lossy().into_owned());
    let text = records.with_extension("text");
    let read = |path: &Path| {
      fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
    };
    let _ = writeln!(out, "== {name}");
    render(
      &mut out,
      "records",
      parse_records(&read(&records)?).as_ref(),
    );
    render(&mut out, "text", parse_text(&read(&text)?).as_ref());
  }
  Ok(out)
}

#[test]
fn recorded_failures() {
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/failures");
  for implementation in ["cppnix-2.36", "lix-2.95"] {
    let dir = root.join(implementation);
    let actual = snapshot(&dir);
    assert!(actual.is_ok(), "{actual:?}");
    let outcome = compare_snapshot(&dir, &actual.unwrap_or_default(), Options::from_env());
    assert!(
      !matches!(outcome, Outcome::Failed(_)),
      "{implementation}: {outcome:?}"
    );
  }
}

#[test]
fn recorded_hash_mismatches() {
  let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hash");
  for implementation in ["cppnix-2.36", "lix-2.95"] {
    for format in ["records", "text"] {
      let file = dir.join(format!("{implementation}.{format}"));
      let stderr = fs::read_to_string(&file).unwrap_or_default();
      assert_eq!(
        parse_mismatch(&stderr),
        Some(HashOutcome::Mismatch {
          got:       "sha256-6Pm9uuLZeesK1ukQQYdU+HkU1EGKnBTbHcqsuDe4wLY=".to_owned(),
          specified: Some("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned()),
        }),
        "{}",
        file.display()
      );
    }
  }
}
