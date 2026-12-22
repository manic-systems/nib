//! Maps rebuild diagnostics onto workspace files.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
};

use nib_analysis::types::{Problem, Severity};

use crate::{
  EvalFailure,
  bindings::{Bindings, Unread},
  query::diagnostics::{Check, Diagnostics, mentioned},
  workspace::holds,
};

/// Maps rebuild diagnostics to workspace files under `root`, falling back to
/// `entry` when no file location is found.
pub(super) fn place(
  diagnostics: &Diagnostics,
  root: Option<&Path>,
  entry: Option<&Path>,
) -> HashMap<PathBuf, Vec<Problem>> {
  let mut placed: HashMap<PathBuf, Vec<Problem>> = HashMap::new();
  let mut add = |files: Vec<PathBuf>, problem: Problem| {
    let files = if files.is_empty() {
      entry.map(Path::to_owned).into_iter().collect()
    } else {
      files
    };
    for file in files {
      placed.entry(file).or_default().push(problem.clone());
    }
  };
  for failure in diagnostics.failures() {
    let (files, position) = failure_place(failure, root);
    // A syntax error in the workspace is the `syntax` rule's, which reads
    // the text as it is now rather than as it was saved.
    if position.is_some() && failure.message.starts_with("syntax error") {
      continue;
    }
    let source = position.and_then(|_| diagnostics.sources.get(files.first()?).copied());
    add(files, Problem {
      severity: Severity::Error,
      message: failure.message.clone(),
      position,
      source,
    });
  }
  let checks = diagnostics
    .assertions
    .iter()
    .map(|check| (check, Severity::Error))
    .chain(
      diagnostics
        .warnings
        .iter()
        .map(|check| (check, Severity::Warning)),
    );
  for (check, severity) in checks {
    add(check_files(check, root), Problem {
      severity,
      message: check.message.trim().to_owned(),
      position: None,
      source: None,
    });
  }
  placed
}

/// Returns the problems of context files whose entries cannot be read.
pub(super) fn unread(bindings: &Bindings) -> HashMap<PathBuf, Vec<Problem>> {
  let mut problems = HashMap::<_, Vec<_>>::new();
  for unread in &bindings.unread {
    // The `syntax` lint rule reports these against the live buffer.
    if unread.failure.message.starts_with("syntax error") {
      continue;
    }
    problems
      .entry(unread.file.clone())
      .or_default()
      .push(problem(unread));
  }
  problems
}

fn problem(unread: &Unread) -> Problem {
  let position = unread
    .failure
    .position
    .iter()
    .chain(
      unread
        .failure
        .trace
        .iter()
        .filter_map(|frame| frame.position.as_ref()),
    )
    .find(|position| position.file == unread.file)
    .map(|position| (position.line, position.column));
  let message = unread.key.as_ref().map_or_else(
    || unread.failure.message.clone(),
    |key| format!("`{key}`: {}", unread.failure.message),
  );
  Problem {
    severity: Severity::Error,
    message,
    position,
    source: position.and(unread.source),
  }
}

// Prefer the innermost workspace position over files named in the message.
fn failure_place(failure: &EvalFailure, root: Option<&Path>) -> (Vec<PathBuf>, Option<(u32, u32)>) {
  let inside = failure
    .position
    .iter()
    .chain(
      failure
        .trace
        .iter()
        .filter_map(|frame| frame.position.as_ref()),
    )
    .find(|position| holds(root, &position.file));
  if let Some(position) = inside {
    return (
      vec![position.file.clone()],
      Some((position.line, position.column)),
    );
  }
  (mentioned(&failure.message, root), None)
}

// A defining module in the workspace takes priority over mentioned files.
fn check_files(check: &Check, root: Option<&Path>) -> Vec<PathBuf> {
  match &check.file {
    Some(file) if holds(root, file) => vec![file.clone()],
    _ => check.mentioned.clone(),
  }
}
