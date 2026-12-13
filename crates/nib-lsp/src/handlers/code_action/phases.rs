//! Inspect the editor buffer offline so unsaved changes are visible.
use std::fmt::Write as _;

use gen_lsp_types as lsp;
use nib_analysis::{nixon::ast::AstNode as _, packages, phase::Phase};
use nib_lint::build::{Build, Flag};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, Snapshot, ide::cursor::Analysis};

pub(super) const COMMAND: &str = "nib.inspectPhases";

#[derive(Serialize, Deserialize)]
struct Selection {
  uri:     lsp::Uri,
  version: i32,
}

pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  let Some(drv) = cursor.drv else {
    return vec![];
  };
  let on_builder = drv
    .call
    .function()
    .is_some_and(|f| f.syntax().range().contains_range(cursor.range));
  let relevant = cursor.attribute.as_deref().is_some_and(|k| {
    k == "phases" || Phase::of_script(k).is_some() || Phase::ALL.iter().any(|p| p.gate().0 == k)
  });
  if !on_builder && !relevant && !cursor.on_package_input() {
    return vec![];
  }
  let arg = Selection {
    uri:     cursor.document.uri.clone(),
    version: cursor.document.version,
  };
  let title = "Inspect build phases".to_owned();
  vec![super::quick_fix(super::command(title, COMMAND, vec![
    serde_json::json!(arg),
  ]))]
}

#[expect(clippy::needless_pass_by_value, reason = "Command handler signature")]
pub(super) fn run(
  snapshot: Snapshot,
  arguments: &[Value],
  _: Option<lsp::ProgressToken>,
) -> Result<Value, Error> {
  let arg = arguments
    .first()
    .and_then(|v| Selection::deserialize(v).ok())
    .ok_or_else(|| Error::invalid_params("expected a document selection".to_owned()))?;
  let document = snapshot.document(&arg.uri)?;
  if document.version != arg.version {
    return Err(Error::content_modified());
  }
  let analysis = Analysis::of(&snapshot, document).ok_or_else(Error::content_modified)?;
  let drv = packages::returned(&snapshot.db, document.file, &analysis.parsed)
    .ok_or_else(Error::content_modified)?;
  let build = Build::new(
    &snapshot.db,
    document.file,
    &analysis.parsed,
    &analysis.map,
    drv,
  );
  let message = if build.standard_dispatch() {
    let mut message = format!("{} (standard phases)", drv.name);
    for &phase in Phase::ALL {
      let stage = build.stage(phase);
      let (key, required) = phase.gate();
      let control = stage.control.as_deref().unwrap_or(key);
      let _ = write!(message, "\n{}  ", phase.name());
      match stage.enabled() {
        Flag::Unknown if stage.mutable => message.push_str("script changes switch"),
        Flag::Unknown => message.push_str("unknown"),
        flag @ (Flag::Explicit(on) | Flag::Default(on)) => {
          let state = if on { "enabled" } else { "disabled" };
          let _ = write!(message, "{state} ({control} = {}", on == required);
          if matches!(flag, Flag::Default(_)) {
            message.push_str(if stage.control.is_some() {
              " by default"
            } else {
              " by builder"
            });
          }
          message.push(')');
        },
      }
      if let Some((name, range)) = &stage.replacement {
        let line = snapshot.lines_of(document.file).range(*range).start.line + 1;
        let _ = write!(message, "\n  {name} on line {line}");
      }
      if let Some(f) = build.implementation(phase) {
        let line = snapshot.lines_of(f.file).range(f.range).start.line + 1;
        let path = snapshot.display(f.file.path(&snapshot.db));
        let _ = write!(message, "\n  {} ({path}:{line})", f.name);
      }
      for (input, _) in nib_analysis::phase::test_inputs() {
        if build.input_phase(input) == Some(phase)
          && nib_analysis::callee::has_entry(drv.attrs, input)
        {
          let status = match stage.evaluated {
            Flag::Default(false) | Flag::Explicit(false) => "omitted",
            Flag::Default(true) | Flag::Explicit(true) => "included",
            Flag::Unknown => "unknown",
          };
          let _ = write!(message, "\n  {input} {status}");
        }
      }
      for hook in phase.hooks() {
        for f in build.registered(hook) {
          let status = if build.skipped_hook(hook).is_some() {
            "skipped "
          } else {
            ""
          };
          let line = snapshot.lines_of(f.file).range(f.range).start.line + 1;
          let path = snapshot.display(f.file.path(&snapshot.db));
          let _ = write!(message, "\n  {status}{hook} → {} ({path}:{line})", f.name);
        }
      }
    }
    message
  } else {
    "Custom phase order unknown".to_owned()
  };
  document.ensure_current()?;
  snapshot
    .outbox
    .notify::<lsp::ShowMessageNotification>(lsp::ShowMessageParams {
      kind:    lsp::MessageType::Info,
      message: message.clone(),
    });
  Ok(Value::String(message))
}
