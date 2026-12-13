//! Compare CLI diagnostics and fixed files with the library on each runnable
//! lint case.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{
  collections::BTreeMap,
  fs,
  path::Path,
  process::{Command, Output},
};

use nib_analysis::{
  LineIndex,
  nixon::{TextRange, TextSize},
};
use nib_lint::render::position;
use nib_test::{
  Case,
  CaseFile,
  Scratch,
  Skip,
  case_config,
  cli_selection,
  discover,
  fixtures_root,
  is_lint_group,
  lint_case,
};
use serde::Deserialize;

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Point {
  line:   u32,
  column: u32,
  offset: usize,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Range {
  start: Point,
  end:   Point,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Edit {
  range:       Range,
  replacement: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Fix {
  title:  String,
  safety: String,
  edits:  Vec<Edit>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
struct Entry {
  rule:     String,
  severity: String,
  message:  String,
  range:    Range,
  fixes:    Vec<Fix>,
}

#[derive(Deserialize)]
struct Item {
  path:  String,
  #[serde(flatten)]
  entry: Entry,
}

// Match the library's static builtins regardless of the installed Nix.
fn nib(dir: &Path, args: &[String]) -> Result<Output, String> {
  Command::new(env!("CARGO_BIN_EXE_nib"))
    .current_dir(dir)
    .env(nib_eval::DISABLE_VARIABLE, "0")
    .env(nib_analysis::config::USER_VARIABLE, "")
    .args(args)
    .output()
    .map_err(|error| format!("running nib: {error}"))
}

// Both a clean run and a run with diagnostics count as successful invocations.
fn check_exit(output: &Output) -> Result<(), String> {
  match output.status.code() {
    Some(0 | 1) => Ok(()),
    other => {
      Err(format!(
        "exit code {other:?}; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
      ))
    },
  }
}

fn library_range(text: &str, index: &LineIndex, range: TextRange) -> Range {
  let point = |offset: TextSize| {
    let (line, column) = position(text, index, offset);
    Point {
      line,
      column,
      offset: offset.as_usize(),
    }
  };
  Range {
    start: point(range.start()),
    end:   point(range.end()),
  }
}

fn json_entries(output: &Output) -> Result<BTreeMap<String, Vec<Entry>>, String> {
  let items: Vec<Item> = serde_json::from_slice(&output.stdout)
    .map_err(|error| format!("stdout is not the expected JSON: {error}"))?;
  let mut files: BTreeMap<String, Vec<Entry>> = BTreeMap::new();
  for item in items {
    files.entry(item.path).or_default().push(item.entry);
  }
  Ok(files)
}

fn library_entries(files: &[CaseFile]) -> BTreeMap<String, Vec<Entry>> {
  let mut entries = BTreeMap::new();
  for file in files {
    let index = LineIndex::new(&file.text);
    let list = file
      .diagnostics
      .iter()
      .map(|diagnostic| {
        Entry {
          rule:     diagnostic.rule.to_owned(),
          severity: diagnostic.severity.as_str().to_owned(),
          message:  diagnostic.message.clone(),
          range:    library_range(&file.text, &index, diagnostic.range),
          fixes:    diagnostic
            .fixes
            .iter()
            .map(|fix| {
              Fix {
                title:  fix.title.clone(),
                safety: fix.safety.as_str().to_owned(),
                edits:  fix
                  .edits
                  .iter()
                  .map(|edit| {
                    Edit {
                      range:       library_range(&file.text, &index, edit.range),
                      replacement: edit.replacement.clone(),
                    }
                  })
                  .collect(),
              }
            })
            .collect(),
        }
      })
      .collect::<Vec<_>>();
    if !list.is_empty() {
      entries.insert(file.relative.clone(), list);
    }
  }
  entries
}

fn check_diagnostics(case: &Case, files: &[CaseFile]) -> Result<(), String> {
  let mut args = vec!["check".to_owned(), "--format".into(), "json".into()];
  args.extend(cli_selection(case));
  args.push(".".to_owned());
  let output = nib(&case.dir, &args)?;
  check_exit(&output)?;
  let (actual, expected) = (json_entries(&output)?, library_entries(files));
  if actual == expected {
    Ok(())
  } else {
    Err(format!(
      "diagnostics differ\n  cli:     {actual:?}\n  library: {expected:?}"
    ))
  }
}

fn check_fix(case: &Case, files: &[CaseFile]) -> Result<(), String> {
  let unsafe_fixes = case_config(case)
    .map_err(|_| "case configuration vanished".to_owned())?
    .unsafe_fixes();
  let scratch = Scratch::new();
  scratch
    .copy_from(&case.dir)
    .map_err(|error| error.to_string())?;
  let mut args = vec!["check".to_owned(), "--fix".into()];
  args.extend(cli_selection(case));
  args.push(".".to_owned());
  check_exit(&nib(scratch.path(), &args)?)?;
  let mut failures = Vec::new();
  for file in files {
    let expected = if unsafe_fixes {
      &file.fixed_unsafe
    } else {
      &file.fixed_safe
    };
    let actual = fs::read_to_string(scratch.path().join(&file.relative))
      .map_err(|error| format!("{}: {error}", file.relative))?;
    if actual != *expected {
      failures.push(format!(
        "{}: fixed text differs\n--- harness\n{expected}\n--- cli\n{actual}",
        file.relative
      ));
    }
  }
  if failures.is_empty() {
    Ok(())
  } else {
    Err(failures.join("\n"))
  }
}

#[test]
fn cli_matches_library() {
  let fixtures = discover(&fixtures_root(), is_lint_group)
    .unwrap_or_else(|error| panic!("reading fixtures: {error}"));
  let mut failures = Vec::new();
  let mut checked = 0;
  for case in &fixtures.cases {
    // The CLI only supports real evaluation. The library can also read
    // eval.toml.
    if case.dir.join(nib_test::evaluated::EVAL_TABLE).is_file() {
      continue;
    }
    let files = match lint_case(case) {
      Ok(files) => files,
      Err(Skip::Pending(_)) => continue,
      Err(Skip::Broken(reason)) => {
        failures.push(format!("{}: harness cannot run: {reason}", case.id()));
        continue;
      },
    };
    checked += 1;
    for result in [check_diagnostics(case, &files), check_fix(case, &files)] {
      if let Err(failure) = result {
        failures.push(format!("{}: {failure}", case.id()));
      }
    }
  }
  println!("cli parity: {checked} cases checked");
  assert!(!fixtures.cases.is_empty(), "no fixture cases found");
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

// With NIB_TEST_EVAL=1, compare the same configuration with and without --eval.
#[test]
fn eval_checks_names() {
  if std::env::var_os("NIB_TEST_EVAL").is_none_or(|value| value != "1") {
    return;
  }
  let scratch = Scratch::new();
  let fixture =
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../nib-eval/tests/fixtures/eval/standalone");
  assert!(scratch.copy_from(&fixture).is_ok());
  let run = |eval: bool| {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nib"));
    command.current_dir(scratch.path()).args([
      "check",
      "--only",
      "unknown-option,unknown-package",
      "--format",
      "json",
    ]);
    if eval {
      command.arg("--eval");
    }
    let output = command.output();
    assert!(output.is_ok(), "{output:?}");
    String::from_utf8_lossy(&output.map_or_default(|output| output.stdout)).into_owned()
  };
  let evaluated = run(true);
  assert!(
    evaluated.contains("unknown option `services.web.prot`"),
    "{evaluated}"
  );
  assert!(
    evaluated.contains("unknown package `pkgs.helo`"),
    "{evaluated}"
  );
  let plain = run(false);
  assert!(!plain.contains("unknown-option"), "{plain}");
}
