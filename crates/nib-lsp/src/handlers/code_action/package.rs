//! Re-resolve the selection against the document. Client-supplied Nix
//! expressions and store paths cannot identify the package.
use gen_lsp_types as lsp;
use nib_analysis::{arguments::nixpkgs, packages, source::Source, syntax::quote};
use nib_eval::{Context, HashOutcome, eval::json_literal};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, Snapshot, handlers::command::Background, ide::cursor::Analysis};

pub(super) const COMMAND: &str = "nib.package";

#[derive(Serialize, Deserialize)]
struct Selection {
  uri:     lsp::Uri,
  version: i32,
  path:    Vec<String>,
  fetch:   bool,
}

pub(super) fn actions(cursor: &super::Cursor<'_>) -> Vec<lsp::CodeAction> {
  let (snapshot, document) = (cursor.snapshot, cursor.document);
  if !nib_eval::enabled(&snapshot.eval) {
    return Vec::new();
  }
  let Some(drv) = cursor.drv else {
    return Vec::new();
  };
  let db = &snapshot.db;
  let fetch = cursor.attribute.as_deref() == Some("src")
    && Source::of(db, document.file, drv).is_some_and(|s| s.fixed && !s.path.exists());
  if !fetch && !cursor.on_package_input() {
    return Vec::new();
  }
  packages::identity(db, document.file)
    .registrations
    .iter()
    .map(|reg| {
      let operation = if fetch {
        "Fetch package source"
      } else {
        "Inspect build environment"
      };
      let title = format!("{operation} ({})", reg.path.join("."));
      let arg = Selection {
        uri: document.uri.clone(),
        version: document.version,
        path: reg.path.clone(),
        fetch,
      };
      super::quick_fix(super::command(title, COMMAND, vec![serde_json::json!(arg)]))
    })
    .collect()
}

pub(super) fn run(
  snapshot: Snapshot,
  arguments: &[Value],
  token: Option<lsp::ProgressToken>,
) -> Result<Value, Error> {
  let arg = arguments
    .first()
    .and_then(|v| Selection::deserialize(v).ok())
    .ok_or_else(|| Error::invalid_params("expected a package selection".to_owned()))?;
  let document = snapshot.document(&arg.uri)?.clone();
  let eval = std::sync::Arc::clone(&snapshot.eval);
  if !nib_eval::enabled(&eval) {
    return Err(Error::request_failed("evaluation disabled".to_owned()));
  }
  let db = &snapshot.db;
  if document.version != arg.version
    || !packages::identity(db, document.file)
      .registrations
      .iter()
      .any(|r| r.path == arg.path)
  {
    return Err(Error::content_modified());
  }
  let root = nixpkgs(db, document.file).ok_or_else(Error::content_modified)?;
  let analysis = Analysis::of(&snapshot, &document).ok_or_else(Error::content_modified)?;
  let drv = packages::returned(&snapshot.db, document.file, &analysis.parsed)
    .ok_or_else(Error::content_modified)?;
  let source = Source::of(db, document.file, drv);
  let fingerprint = packages::fingerprint(&document.text, drv);
  let operation = if arg.fetch {
    "Fetching source"
  } else {
    "Inspecting build inputs"
  };
  let background = Background::begin(
    &snapshot,
    token,
    format!("{operation} for {}", arg.path.join(".")),
  );
  drop(snapshot);
  if std::fs::read_to_string(&document.path).as_deref().ok() != Some(&*document.text) {
    return Err(background.fail("Save the package first".to_owned()));
  }
  let context = Context {
    dir: Some(root),
    ..Default::default()
  };
  let package = format!(
    "builtins.foldl' (p: k: builtins.getAttr k p) (import ./. {{ overlays = []; config = {{}}; \
     }}) {}",
    json_literal(&arg.path)
  );
  if !arg.fetch {
    let run = nib_eval::Run {
      limits: nib_eval::Limits::from_config(&eval),
      cancel: background.cancel().clone(),
    };
    let mut result = nib_eval::NixCli::new(&eval.binary, run.limits)
      .and_then(|backend| {
        nib_eval::environment::inspect(&backend, &context, &package, &document.path, &run)
      })
      .map_err(|e| background.fail(nib_eval::error_chain(&e)))?;
    result.package = arg.path.join(".");
    result.fingerprint = fingerprint;
    let summary = format!(
      "{} commands, {} setup hooks{}",
      result.tools.len(),
      result.hooks.len(),
      if result.partial { " (partial)" } else { "" }
    );
    background.end(summary.clone());
    document.ensure_current()?;
    background
      .outbox()
      .package_changed(&document, Some(std::sync::Arc::new(result)));
    return Ok(Value::String(summary));
  }
  let source = source
    .filter(|s| s.fixed)
    .ok_or_else(|| background.fail("No fixed source tree".to_owned()))?;
  let path = source.path.display().to_string();
  if !source.path.exists() {
    let expression = format!(
      "let src = ({package}).src; in assert src.drvAttrs.outputHashMode == \"recursive\" && \
       src.drvAttrs.outputHash != \"\" && src.outPath == {}; src",
      quote(&path)
    );
    match nib_eval::hash::fill(&eval, &expression, &context, background.cancel()) {
      Ok(HashOutcome::Matched) if source.path.is_dir() => {},
      Ok(_) => return Err(background.fail("Source hash mismatch".to_owned())),
      Err(error) => return Err(background.fail(nib_eval::error_chain(&error))),
    }
  }
  background.end(path.clone());
  document.ensure_current()?;
  background.outbox().package_changed(&document, None);
  Ok(Value::String(path))
}
