//! Flake hints show the revision and source age from `lastModified`.
//! Package hints show the evaluated version after each package name.
//! Binding hints repeat a long binding's name after its closing `;`.

use std::{
  collections::BTreeMap,
  time::{Duration, UNIX_EPOCH},
};

use gen_lsp_types as lsp;
use nib_analysis::{
  flake::{declarations, is_flake, lock, lock_file},
  nixon::{
    TextRange,
    ast::{AstNode as _, AttributeComponent, AttributePath, Binding},
  },
  parse,
  syntax::{component_name, component_range, first_significant_token},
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
    if document.config.hints.binding_names {
      hints.extend(binding_hints(&snapshot, document, &lines, wanted));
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

fn binding_hints(
  snapshot: &Snapshot,
  document: &Document,
  lines: &Lines,
  wanted: TextRange,
) -> Vec<lsp::InlayHint> {
  let parsed = parse(&snapshot.db, document.file);
  // A name on the line it is written on would only repeat it.
  let min_lines = document.config.hints.binding_names_min_lines.max(2);
  let mut hints = Vec::new();
  // An explicit stack because operator chains nest arbitrarily deep.
  let mut stack = vec![parsed.root()];
  while let Some(node) = stack.pop() {
    if node.range().end() < wanted.start() || node.range().start() > wanted.end() {
      continue;
    }
    stack.extend(node.child_nodes());
    if let Some(binding) = Binding::cast(node) {
      hints.extend(binding_hint(binding, lines, wanted, min_lines));
    }
  }
  hints.sort_by_key(|hint| (hint.position.line, hint.position.character));
  hints
}

fn binding_hint(
  binding: Binding<'_, '_>,
  lines: &Lines,
  wanted: TextRange,
  min_lines: u32,
) -> Option<lsp::InlayHint> {
  let path = binding.path()?;
  let end = binding.semicolon_token()?.range().end();
  if !wanted.contains_inclusive(end) {
    return None;
  }
  let start = first_significant_token(path.syntax())?.range().start();
  let position = lines.position(end);
  if position.line - lines.position(start).line + 1 < min_lines {
    return None;
  }
  // Leave room for a comment, and for the last of several closing bindings.
  let line_end = lines.index().line_range(position.line)?.end();
  let rest = lines.text().get(end.as_usize()..line_end.as_usize())?;
  if !rest.trim().is_empty() {
    return None;
  }
  Some(lsp::InlayHint {
    position,
    label: lsp::Label::String(format!("= {}", path_label(path, lines.text()))),
    kind: None,
    text_edits: None,
    tooltip: None,
    padding_left: Some(true),
    padding_right: None,
    data: None,
  })
}

/// Returns `path` on one line, eliding dynamic components that span several.
fn path_label(path: AttributePath<'_, '_>, text: &str) -> String {
  path
    .components()
    .map(|component| {
      if component.static_name().is_some() {
        return component_name(component);
      }
      // Unlike the node's text, the trimmed range has no leading comments.
      let range = component_range(component);
      text
        .get(range.start().as_usize()..range.end().as_usize())
        .filter(|source| !source.contains(['\n', '\r']))
        .unwrap_or(match component {
          AttributeComponent::String(_) => "\"…\"",
          _ => "${…}",
        })
        .to_owned()
    })
    .collect::<Vec<_>>()
    .join(".")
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
