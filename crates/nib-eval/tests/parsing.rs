//! Builtin snapshots from `cargo xtask record`. Each case records the
//! version, optional language dump, attribute names and global probe.
//! Set `NIB_BLESS=1` to rewrite snapshots.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{fmt::Write as _, fs, path::Path};

use nib_eval::{Builtins, Implementation, builtins::Builtin};
use nib_test::{Options, Outcome, compare_snapshot, recorded::combine};

fn describe(builtin: &Builtin) -> String {
  let mut line = builtin.name.clone();
  match builtin.constant {
    None => line.push_str(": undocumented"),
    Some(true) => {
      let _ = write!(
        line,
        ": constant {}",
        builtin.value_type.as_deref().unwrap_or("?")
      );
    },
    Some(false) => {
      let _ = write!(
        line,
        ": function/{} ({})",
        builtin
          .arity
          .map_or_else(|| String::from("?"), |arity| arity.to_string()),
        builtin.args.join(" ")
      );
    },
  }
  if builtin.impure_only {
    line.push_str(", impure only");
  }
  if let Some(feature) = &builtin.experimental_feature {
    let _ = write!(line, ", needs {feature}");
  }
  if let Some(doc) = &builtin.doc {
    let _ = write!(line, ", {} lines of doc", doc.lines().count());
  }
  line
}

fn render(dir: &Path) -> Result<String, String> {
  let version = fs::read_to_string(dir.join("version.txt"))
    .map_err(|error| format!("{}: {error}", dir.join("version.txt").display()))?;
  let implementation =
    Implementation::parse(&version).ok_or_else(|| String::from("version.txt has no version"))?;
  let full = combine(dir, true)?;
  let mut output = String::new();
  let _ = writeln!(output, "implementation: {}", implementation.banner);
  let _ = writeln!(output, "kind: {:?}", implementation.kind);
  let _ = writeln!(output, "source: {:?}", full.source);
  let _ = writeln!(
    output,
    "experimental features: {}",
    Builtins::experimental_features(&full.builtins).join(" ")
  );
  let _ = writeln!(output, "\nbuiltins ({}):", full.builtins.len());
  for builtin in &full.builtins {
    let _ = writeln!(output, "  {}", describe(builtin));
  }
  let _ = writeln!(output, "\nglobals ({}):", full.globals.len());
  for global in &full.globals {
    let _ = writeln!(output, "  {global}");
  }
  // The fallback without the dump sees the names of `attrNames` alone.
  let names_only = combine(dir, false)?;
  let missing = full
    .names()
    .into_iter()
    .filter(|name| !names_only.names().contains(name))
    .collect::<Vec<_>>();
  let _ = writeln!(
    output,
    "\nwithout the dump: {} builtins, {:?}; missing: {}",
    names_only.builtins.len(),
    names_only.source,
    if missing.is_empty() {
      String::from("none")
    } else {
      missing.join(" ")
    }
  );
  Ok(output)
}

#[test]
fn recorded_outputs_match_snapshots() {
  let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
  let options = Options::from_env();
  let mut cases = fs::read_dir(&root).map_or_else(
    |_| Vec::new(),
    |entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.join("version.txt").is_file())
        .collect::<Vec<_>>()
    },
  );
  cases.sort();
  assert!(!cases.is_empty(), "no fixtures in {}", root.display());
  let mut failures = Vec::new();
  for dir in &cases {
    let outcome = render(dir).map(|actual| compare_snapshot(dir, &actual, options));
    if let Err(failure) | Ok(Outcome::Failed(failure)) = outcome {
      failures.push(format!("{}: {failure}", dir.display()));
    }
  }
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}
