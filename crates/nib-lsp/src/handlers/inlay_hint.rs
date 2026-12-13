//! Flake hints show the revision and source age from `lastModified`.

use std::time::{Duration, UNIX_EPOCH};

use gen_lsp_types as lsp;
use nib_analysis::{
  flake::{declarations, is_flake, lock, lock_file},
  parse,
};

use crate::{Client, Error, Handler, Snapshot};

const SHORT: usize = 7;

pub(crate) struct InlayHints;

impl Handler for InlayHints {
  type Request = lsp::InlayHintRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.inlay_hint_provider = Some(lsp::InlayHintProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::InlayHintParams,
  ) -> Result<Option<Vec<lsp::InlayHint>>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    if !document.analysed || !is_flake(&document.path) {
      return Ok(None);
    }
    let db = &snapshot.db;
    let Some(lock) = lock_file(db, document.file) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let wanted = lines.text_range(params.range)?;
    let root = lock.root_node();
    let parsed = parse(db, document.file);
    let hints = declarations(&parsed)
      .into_iter()
      .filter_map(|declaration| {
        let (field, label) = match root?.inputs.get(&declaration.name)? {
          lock::InputRef::Follows(path) => ("follows", format!("follows {}", path.join("/"))),
          lock::InputRef::Node(_) => {
            let node = lock.node_of(&declaration.name)?;
            ("url", describe(node, &snapshot)?)
          },
        };
        let offset = declaration
          .field_range(&parsed, field)
          .unwrap_or(declaration.range)
          .end();
        if !wanted.contains_inclusive(offset) {
          return None;
        }
        Some(lsp::InlayHint {
          position:      lines.position(offset),
          label:         lsp::Label::String(label),
          kind:          None,
          text_edits:    None,
          tooltip:       node_tooltip(&lock, &declaration.name),
          padding_left:  Some(true),
          padding_right: None,
          data:          None,
        })
      })
      .collect::<Vec<_>>();
    Ok(Some(hints))
  }
}

fn describe(node: &lock::Node, snapshot: &Snapshot) -> Option<String> {
  let age = node.last_modified().map(|modified| {
    let modified = UNIX_EPOCH + Duration::from_secs(modified);
    let elapsed = snapshot.now.duration_since(modified).unwrap_or_default();
    age(elapsed)
  });
  let revision = node
    .revision()
    .map(|revision| revision.chars().take(SHORT).collect::<String>());
  match (revision, age) {
    (Some(revision), Some(age)) => Some(format!("{revision} ({age})")),
    (revision, age) => revision.or(age),
  }
}

fn node_tooltip(lock: &lock::LockFile, name: &str) -> Option<lsp::Tooltip> {
  let revision = lock.node_of(name)?.revision()?;
  Some(lsp::Tooltip::String(format!("locked revision {revision}")))
}

fn age(elapsed: Duration) -> String {
  let days = elapsed.as_secs() / 86_400;
  let (count, unit) = match days {
    0 => return "today".to_owned(),
    1..60 => (days, "d"),
    60..730 => (days / 30, "mo"),
    _ => (days / 365, "y"),
  };
  format!("{count}{unit} ago")
}
