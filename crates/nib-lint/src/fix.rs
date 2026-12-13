use std::collections::HashSet;

use nib_analysis::{Database, Db as _, SourceFile};

use crate::{Diagnostic, Fix, FixSafety, LintConfig, TextEdit, lint_file};

/// Which fixes may be applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixMode {
  /// Only [`FixSafety::Safe`] fixes.
  Safe,
  /// Safe and unsafe fixes.
  SafeAndUnsafe,
}

impl FixMode {
  /// Returns whether a fix of `safety` may be applied.
  #[must_use]
  pub const fn allows(self, safety: FixSafety) -> bool {
    matches!(
      (self, safety),
      (Self::SafeAndUnsafe, _) | (Self::Safe, FixSafety::Safe)
    )
  }
}

/// Round limit for [`fix_to_fixpoint`].
pub const MAX_FIX_ITERATIONS: usize = 16;

/// Checks edit bounds, UTF-8 boundaries and conflicts without reparsing.
#[must_use]
pub fn fix_is_well_formed(text: &str, fix: &Fix) -> bool {
  crate::edit::validated(text, &fix.edits).is_some()
}

/// Applies compatible fixes in diagnostic order and returns the text and fix
/// count.
///
/// Considers only the first fix per diagnostic allowed by `mode`. Skips
/// malformed fixes and those that conflict with earlier choices.
/// Returns the original text and zero fixes if the combined edits fail
/// [`crate::edit::checked`] with the given pipe operator setting.
#[must_use]
pub fn apply_fixes(
  text: &str,
  diagnostics: &[Diagnostic],
  mode: FixMode,
  pipe_operators: bool,
) -> (String, usize) {
  let mut chosen: Vec<&TextEdit> = Vec::new();
  let mut applied = 0;
  for diagnostic in diagnostics {
    let Some(fix) = diagnostic.fixes.iter().find(|fix| mode.allows(fix.safety)) else {
      continue;
    };
    if !fix_is_well_formed(text, fix) {
      continue;
    }
    let conflicts = fix
      .edits
      .iter()
      .any(|edit| chosen.iter().any(|other| edit.overlaps(other)));
    if conflicts {
      continue;
    }
    chosen.extend(&fix.edits);
    applied += 1;
  }
  if chosen.is_empty() {
    return (text.to_owned(), 0);
  }
  let chosen = chosen.into_iter().cloned().collect::<Vec<_>>();
  // Individually valid edits can still introduce duplicate keys together.
  crate::edit::checked(text, &chosen, pipe_operators).map_or_else(
    || (text.to_owned(), 0),
    |output| (output.text().to_owned(), applied),
  )
}

/// How [`fix_to_fixpoint`] ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FixpointStatus {
  /// A round applied nothing.
  Converged,
  /// A round reproduced an earlier version of the file.
  Cycle,
  /// The text changed in all [`MAX_FIX_ITERATIONS`] rounds without repeating.
  IterationLimit,
}

/// The result of [`fix_to_fixpoint`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FixpointOutcome {
  /// The final text.
  pub text:       String,
  /// The number of fixes applied over all rounds.
  pub applied:    usize,
  /// The number of rounds that changed the text.
  pub iterations: usize,
  pub status:     FixpointStatus,
}

/// Repeats native linting and fixing until the text stabilises or repeats.
///
/// Updates `file` in `db` after each change, including a repeated version.
/// Stops after at most [`MAX_FIX_ITERATIONS`] rounds.
pub fn fix_to_fixpoint(
  db: &mut Database,
  file: SourceFile,
  config: &LintConfig,
  mode: FixMode,
) -> FixpointOutcome {
  let path = file.path(db).clone();
  let mut text = file.text(db).to_string();
  let mut seen = HashSet::from([text.clone()]);
  let mut applied = 0;
  for iteration in 0..MAX_FIX_ITERATIONS {
    let diagnostics = lint_file(db, file, config);
    let (next, count) = apply_fixes(&text, &diagnostics, mode, db.settings().pipe_operators(db));
    if count == 0 || next == text {
      return FixpointOutcome {
        text,
        applied,
        iterations: iteration,
        status: FixpointStatus::Converged,
      };
    }
    applied += count;
    db.set_file(path.clone(), next.as_str());
    let repeated = !seen.insert(next.clone());
    text = next;
    if repeated {
      return FixpointOutcome {
        text,
        applied,
        iterations: iteration + 1,
        status: FixpointStatus::Cycle,
      };
    }
  }
  FixpointOutcome {
    text,
    applied,
    iterations: MAX_FIX_ITERATIONS,
    status: FixpointStatus::IterationLimit,
  }
}
