//! Flake hints show the revision and source age from `lastModified`.
//! Package hints show the evaluated version after each package name.

use std::{
  collections::BTreeMap,
  time::{Duration, UNIX_EPOCH},
};

use gen_lsp_types as lsp;
use nib_analysis::{
  flake::{declarations, is_flake, lock, lock_file},
  nixon::TextRange,
  parse,
};

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  convert::Lines,
  ide::{cursor::Analysis, evaluated::packages_in},
  snapshot::Document,
};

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
    if !document.analysed {
      return Ok(None);
    }
    let lines = document.lines(snapshot.encoding());
    let wanted = lines.text_range(params.range)?;
    let mut hints = flake_hints(&snapshot, document, &lines, wanted);
    if document.config.hints.package_versions {
      hints.extend(package_hints(&snapshot, document, &lines, wanted));
    }
    Ok(Some(hints))
  }
}

fn package_hints(
  snapshot: &Snapshot,
  document: &Document,
  lines: &Lines,
  wanted: TextRange,
) -> Vec<lsp::InlayHint> {
  let db = &snapshot.db;
  let Some(analysis) = Analysis::of(snapshot, document) else {
    return Vec::new();
  };
  if snapshot.evaluations.is_empty() {
    return Vec::new();
  }
  let mut sets = BTreeMap::<_, (Vec<_>, Vec<_>)>::new();
  for (range, (root, path)) in packages_in(db, document.file, &analysis, wanted) {
    let Some(root) = root.scope() else {
      continue;
    };
    let (ranges, paths) = sets.entry(root).or_default();
    ranges.push(range);
    paths.push(path);
  }
  sets
    .into_iter()
    .filter_map(|(root, (ranges, paths))| {
      let versions = snapshot.evaluated(root)?.package_versions(root, &paths);
      Some(ranges.into_iter().zip(versions))
    })
    .flatten()
    .filter_map(|(range, version)| {
      Some(lsp::InlayHint {
        position:      lines.position(range.end()),
        label:         lsp::Label::String(version?),
        kind:          None,
        text_edits:    None,
        tooltip:       None,
        padding_left:  Some(true),
        padding_right: None,
        data:          None,
      })
    })
    .collect()
}

fn flake_hints(
  snapshot: &Snapshot,
  document: &Document,
  lines: &Lines,
  wanted: TextRange,
) -> Vec<lsp::InlayHint> {
  let db = &snapshot.db;
  if !is_flake(&document.path) {
    return Vec::new();
  }
  let Some(lock) = lock_file(db, document.file) else {
    return Vec::new();
  };
  let root = lock.root_node();
  let parsed = parse(db, document.file);
  declarations(&parsed)
    .into_iter()
    .filter_map(|declaration| {
      let (field, label) = match root?.inputs.get(&declaration.name)? {
        lock::InputRef::Follows(path) => ("follows", format!("follows {}", path.join("/"))),
        lock::InputRef::Node(_) => {
          let node = lock.node_of(&declaration.name)?;
          ("url", describe(node, snapshot)?)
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
    .collect()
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
