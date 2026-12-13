//! Recorded builtins keep snapshots independent of the installed Nix.
//! Regenerate them with `cargo xtask record`.

use std::{
  fs,
  io::ErrorKind,
  path::{Path, PathBuf},
};

use nib_eval::{Builtins, Source, builtins};

/// Root of the per-binary recordings.
#[must_use]
pub fn recordings_root() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("../nib-eval/tests/fixtures")
}

/// Loads builtins from a named recording.
pub fn recorded_builtins(name: &str) -> Result<Builtins, String> {
  combine(&recordings_root().join(name), true)
}

/// Combines recorded outputs, using `dump-language.json` only when requested
/// and present.
pub fn combine(dir: &Path, with_dump: bool) -> Result<Builtins, String> {
  let read = |file: &str| fs::read_to_string(dir.join(file));
  let failed =
    |file: &str, error: &dyn std::fmt::Display| format!("{}: {error}", dir.join(file).display());
  let dump = match read("dump-language.json") {
    Ok(text) if with_dump => Some(text),
    Err(error) if with_dump && error.kind() != ErrorKind::NotFound => {
      return Err(failed("dump-language.json", &error));
    },
    _ => None,
  };
  let source = if dump.is_some() {
    Source::DumpAndAttrNames
  } else {
    Source::AttrNames
  };
  let documented = dump
    .map(|text| builtins::parse_dump(&text))
    .transpose()
    .map_err(|error| failed("dump-language.json", &error))?
    .unwrap_or_default();
  let parse = |file: &str, parse: fn(&str) -> serde_json::Result<Vec<String>>| {
    let text = read(file).map_err(|error| failed(file, &error))?;
    parse(&text).map_err(|error| failed(file, &error))
  };
  Ok(Builtins {
    builtins: builtins::merge(
      documented,
      parse("attr-names.json", builtins::parse_attr_names)?,
    ),
    globals: parse("globals-probe.json", builtins::parse_globals_probe)?,
    source,
  })
}
