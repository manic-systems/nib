//! In `let` and `rec`, `inherit x;` reads the outer binding and declares
//! an inner one. References and rename select the inner binding. Go to
//! definition follows the outer one. Group unresolved uses by name and
//! `with` uses by their innermost candidate namespace.

use gen_lsp_types as lsp;
use nib_analysis::{
  Db as _,
  SourceFile,
  module::Segment,
  nixon::{TextRange, TextSize},
  types::Root,
};
use nib_eval::query::options::is_placeholder;

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  ide::{
    cross,
    cursor::{Analysis, At, target_at, unbound_group, with_header},
    evaluated,
  },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Role {
  Write,
  Read,
  Text,
}

/// Returns the occurrences of what `offset` points at, sorted by range;
/// declarations are left out unless `declarations` is set.
#[must_use]
pub(crate) fn occurrences(
  analysis: &Analysis,
  offset: TextSize,
  declarations: bool,
) -> Vec<(TextRange, Role)> {
  let target = target_at(analysis, offset);
  let map = &analysis.map;
  let mut found = Vec::new();
  if let Some(definition) = target.definition_in(map) {
    if declarations {
      found.extend(
        map
          .definition(definition)
          .sites
          .iter()
          .map(|site| (site.name_range, Role::Write)),
      );
    }
    found.extend(
      map
        .references_to(definition)
        .map(|reference| (reference.range, Role::Read)),
    );
  } else if let Some(reference) = target.reference {
    let reference = map.reference(reference);
    found.extend(
      unbound_group(map, reference, analysis.whole())
        .into_iter()
        .map(|reference| (reference.range, Role::Read)),
    );
  } else if let Some(with) = target.with {
    if declarations && let Some((_, keyword)) = with_header(analysis, with) {
      found.push((keyword, Role::Text));
    }
    found.extend(
      map
        .references_through(with)
        .map(|reference| (reference.range, Role::Read)),
    );
  }
  found.sort_by_key(|(range, _)| (range.start(), range.end()));
  found.dedup_by_key(|(range, _)| *range);
  found
}

pub(crate) struct References;

impl Handler for References {
  type Request = lsp::ReferencesRequest;

  const NEEDS_INDEX: bool = true;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.references_provider = Some(lsp::ReferencesProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::ReferenceParams,
  ) -> Result<Option<Vec<lsp::Location>>, Error> {
    let Some(At {
      document,
      analysis,
      lines,
      offset,
    }) = At::of(&snapshot, &params.text_document_position_params)?
    else {
      return Ok(None);
    };
    let declarations = params.context.include_declaration;
    let found = occurrences(&analysis, offset, declarations);
    let mut locations = found
      .into_iter()
      .map(|(range, _)| {
        lsp::Location {
          uri:   document.uri.clone(),
          range: lines.range(range),
        }
      })
      .collect::<Vec<_>>();
    if let Some((subject, _)) = cross::subject_at(&snapshot, &analysis, document.file, offset) {
      for (file, range) in cross::occurrences(&snapshot, &subject, declarations) {
        let location = if file == document.file {
          lsp::Location {
            uri:   document.uri.clone(),
            range: lines.range(range),
          }
        } else {
          lsp::Location {
            uri:   snapshot.uri_of(file),
            range: snapshot.lines_of(file).range(range),
          }
        };
        if !locations.contains(&location) {
          locations.push(location);
        }
      }
    }
    for location in definitions(&snapshot, &analysis, document.file, offset) {
      if !locations.contains(&location) {
        locations.push(location);
      }
    }
    if locations.is_empty() {
      return Ok(None);
    }
    // This document first, in order; then the others by path.
    locations.sort_by(|left, right| {
      let key = |location: &lsp::Location| {
        (
          location.uri != document.uri,
          location.uri.0.clone(),
          location.range.start.line,
          location.range.start.character,
        )
      };
      key(left).cmp(&key(right))
    });
    Ok(Some(locations))
  }
}

/// Returns the definitions evaluation found of the option at `offset`:
/// the key defining it in each module, or the module's start when the key
/// is not written out, as under a function building the set.
fn definitions(
  snapshot: &Snapshot,
  analysis: &Analysis,
  file: SourceFile,
  offset: TextSize,
) -> Vec<lsp::Location> {
  let db = &snapshot.db;
  let Some(token) = target_at(analysis, offset)
    .token
    .and_then(|id| analysis.element(id))
    .and_then(nib_analysis::nixon::Element::as_token)
  else {
    return Vec::new();
  };
  let Some((Root::Config, path)) = evaluated::subject_at(db, file, token) else {
    return Vec::new();
  };
  let Some(detail) = snapshot
    .evaluation(file.path(db))
    .and_then(|view| view.option_detail(&path))
  else {
    return Vec::new();
  };
  let Ok(found) = &detail.value.definitions else {
    return Vec::new();
  };
  found
    .iter()
    .map(|definition| {
      let module = db.load(&definition.file);
      let key = nib_analysis::module::definitions(db, module)
        .keys
        .iter()
        .find(|key| same_option(&key.path, &path))
        .map_or_else(TextRange::default, |key| key.range);
      lsp::Location {
        uri:   snapshot.uri_of(module),
        range: snapshot.lines_of(module).range(key),
      }
    })
    .collect()
}

/// Returns whether a defined path names the option `option`, whose
/// placeholders match any name, as names with interpolations do.
fn same_option(defined: &[Segment], option: &[String]) -> bool {
  defined.len() == option.len()
    && defined.iter().zip(option).all(|(defined, option)| {
      is_placeholder(option)
        || matches!(defined, Segment::Dynamic(_))
        || defined.name() == Some(option)
    })
}
