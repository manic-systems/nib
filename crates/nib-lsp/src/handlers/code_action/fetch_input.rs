//! Fetching a missing locked tree uses the network. Require evaluation
//! and an explicit action or acceptance of the folder prompt.

use std::path::{Path, PathBuf};

use gen_lsp_types as lsp;
use nib_analysis::flake::{declarations, is_flake};
use nib_eval::Reason;
use serde_json::Value;

use crate::{Error, Snapshot, handlers::command::Background};

/// Pass the flake directory followed by one or more input paths such as
/// `nixpkgs` or `a/nixpkgs`.
pub(crate) const COMMAND: &str = "nib.fetchInput";

#[must_use]
pub(crate) fn command(
  title: String,
  directory: &Path,
  inputs: impl IntoIterator<Item = String>,
) -> lsp::Command {
  let mut arguments = vec![Value::String(directory.display().to_string())];
  arguments.extend(inputs.into_iter().map(Value::String));
  super::command(title, COMMAND, arguments)
}

#[must_use]
pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  let (snapshot, document) = (cursor.snapshot, cursor.document);
  if !is_flake(&document.path) || !snapshot.eval.enable {
    return Vec::new();
  }
  let Some(directory) = document.path.parent() else {
    return Vec::new();
  };
  let Some(declaration) = declarations(&cursor.analysis.parsed)
    .into_iter()
    .find(|declaration| declaration.range.contains_range(cursor.range))
  else {
    return Vec::new();
  };
  snapshot
    .inputs
    .iter()
    .filter(|(folder, discovery)| {
      folder == directory
        || discovery
          .inputs
          .get("self")
          .is_some_and(|own| own == directory)
    })
    .flat_map(|(_, discovery)| &discovery.unresolved)
    .filter(|entry| matches!(entry.reason, Reason::NotFetched { .. }))
    .filter(|entry| {
      entry.name == declaration.name
        || entry
          .name
          .strip_prefix(&declaration.name)
          .is_some_and(|rest| rest.starts_with('/'))
    })
    .map(|entry| {
      let name = entry.name.clone();
      let title = format!("Fetch input `{name}`");
      super::quick_fix(command(title, directory, [name]))
    })
    .collect()
}

/// Fetch locked trees serially, rediscover inputs and return the store paths.
pub(crate) fn run(
  snapshot: Snapshot,
  arguments: &[Value],
  token: Option<lsp::ProgressToken>,
) -> Result<Value, Error> {
  let names = arguments
    .iter()
    .map(|argument| argument.as_str().map(str::to_owned))
    .collect::<Option<Vec<_>>>();
  let Some((directory, inputs)) = names
    .as_deref()
    .and_then(<[String]>::split_first)
    .filter(|(_, inputs)| !inputs.is_empty())
  else {
    return Err(Error::invalid_params(format!(
      "`{COMMAND}` expects a flake directory and input names"
    )));
  };
  let directory = PathBuf::from(directory);
  let eval = (*snapshot.eval).clone();
  let title = match inputs {
    [input] => format!("Fetching input `{input}`"),
    _ => format!("Fetching {} inputs", inputs.len()),
  };
  let background = Background::begin(&snapshot, token, title);
  // Fetching may take minutes and needs no database.
  drop(snapshot);
  let mut paths = Vec::new();
  let mut failures = Vec::new();
  for input in inputs {
    if background.cancel().is_cancelled() {
      break;
    }
    if inputs.len() > 1 {
      background.progress(format!("`{input}`"));
    }
    match nib_eval::fetch_input(&eval, &directory, input, background.cancel()) {
      Ok(path) => paths.push(path.display().to_string()),
      Err(error) => {
        failures.push(format!(
          "fetching `{input}`: {}",
          nib_eval::error_chain(&error)
        ));
      },
    }
  }
  // What is in the store now may resolve more inputs.
  background.outbox().rediscover();
  if !failures.is_empty() || background.cancel().is_cancelled() {
    return Err(background.fail(if failures.is_empty() {
      "cancelled".to_owned()
    } else {
      failures.join("; ")
    }));
  }
  background.end(match paths.as_slice() {
    [path] => format!("fetched to {path}"),
    _ => format!("fetched {} inputs", paths.len()),
  });
  Ok(Value::from(paths))
}
