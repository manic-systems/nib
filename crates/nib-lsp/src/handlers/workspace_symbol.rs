//! Rank cached file symbols first. Fill remaining slots with evaluated
//! options and packages across workspace folders.

use std::{cmp::Reverse, path::Path};

use gen_lsp_types as lsp;
use nib_analysis::index::{SymbolKind, workspace_index};

use crate::{Client, Error, Handler, Snapshot, ide::fuzzy_score};

pub(crate) const LIMIT: usize = 128;

type Found = (usize, nib_analysis::SourceFile, nib_analysis::index::Symbol);

pub(crate) struct WorkspaceSymbols;

impl Handler for WorkspaceSymbols {
  type Request = lsp::WorkspaceSymbolRequest;

  const NEEDS_INDEX: bool = true;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.workspace_symbol_provider = Some(lsp::WorkspaceSymbolProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::WorkspaceSymbolParams,
  ) -> Result<Option<lsp::WorkspaceSymbolResponse>, Error> {
    let search = &params.query;
    let mut found = Vec::new();
    for index in workspace_index(&snapshot.db) {
      for (file, summary) in &index.files {
        for symbol in summary.symbols.iter() {
          if let Some(score) = fuzzy_score(&symbol.name, search) {
            found.push((score, *file, symbol.clone()));
          }
        }
      }
    }
    let db = &snapshot.db;
    // Better scores, shorter names and exports first; then by place.
    let order = |left: &Found, right: &Found| {
      let rank = |(score, _, symbol): &Found| {
        (
          *score,
          symbol.name.len(),
          Reverse(symbol.kind != SymbolKind::Let),
        )
      };
      rank(left)
        .cmp(&rank(right))
        .then_with(|| left.1.path(db).cmp(right.1.path(db)))
        .then_with(|| left.2.range.start().cmp(&right.2.range.start()))
    };
    if found.len() > LIMIT {
      found.select_nth_unstable_by(LIMIT, order);
      found.truncate(LIMIT);
    }
    found.sort_by(order);
    let local = found.len();
    let mut symbols = found
      .into_iter()
      .map(|(_, file, symbol)| {
        let lines = snapshot.lines_of(file);
        lsp::WorkspaceSymbol {
          base_symbol_information: lsp::BaseSymbolInformation {
            name:           symbol.name.to_string(),
            kind:           match symbol.kind {
              SymbolKind::Function => lsp::SymbolKind::Function,
              SymbolKind::Set => lsp::SymbolKind::Namespace,
              SymbolKind::Attribute => lsp::SymbolKind::Field,
              SymbolKind::Let => lsp::SymbolKind::Variable,
            },
            tags:           None,
            container_name: (symbol.kind == SymbolKind::Let).then(|| "let".to_owned()),
          },
          location:                lsp::WorkspaceSymbolLocation::Location(lsp::Location {
            uri:   snapshot.uri_of(file),
            range: lines.range(symbol.range),
          }),
          data:                    None,
        }
      })
      .collect::<Vec<_>>();
    symbols.extend(evaluated_symbols(&snapshot, search, LIMIT - local));
    Ok(Some(lsp::WorkspaceSymbolResponse::WorkspaceSymbolList(
      symbols,
    )))
  }
}

/// Prefers the first declaration of an option, falling back to the
/// configuration file. Package names only identify the configuration.
fn evaluated_symbols(snapshot: &Snapshot, search: &str, limit: usize) -> Vec<lsp::WorkspaceSymbol> {
  let symbol = |name: String, kind, container: &str, file: &Path| {
    lsp::WorkspaceSymbol {
      base_symbol_information: lsp::BaseSymbolInformation {
        name,
        kind,
        tags: None,
        container_name: Some(container.to_owned()),
      },
      location:                lsp::WorkspaceSymbolLocation::Location(lsp::Location {
        uri:   crate::convert::path_to_uri(file),
        range: lsp::Range::default(),
      }),
      data:                    None,
    }
  };
  if limit == 0 {
    return Vec::new();
  }
  let options = snapshot.evaluations.iter().flat_map(|view| {
    view
      .evaluation
      .answers()
      .options
      .iter()
      .flat_map(|tree| &tree.value.options)
      .filter_map(|option| {
        let declaration = option.declarations.first();
        let file = declaration.map(|declaration| declaration.file.as_path());
        Some((option.name(), file.or_else(|| view.evaluation.entry())?))
      })
  });
  let mut symbols = best(options, search, limit.div_ceil(2))
    .map(|(name, file)| symbol(name, lsp::SymbolKind::Property, "option", file))
    .collect::<Vec<_>>();
  let packages = snapshot.evaluations.iter().flat_map(|view| {
    view
      .evaluation
      .answers()
      .packages
      .iter()
      .flat_map(|set| &set.value.names)
      .filter_map(|package| Some((package.name.as_str(), view.evaluation.entry()?)))
  });
  symbols.extend(
    best(packages, search, limit - symbols.len()).map(|(name, file)| {
      symbol(
        format!("pkgs.{name}"),
        lsp::SymbolKind::Package,
        "package",
        file,
      )
    }),
  );
  symbols
}

/// Stable sorting keeps the first folder's location for duplicate names.
fn best<'a, N: AsRef<str> + Ord>(
  items: impl Iterator<Item = (N, &'a Path)>,
  search: &str,
  limit: usize,
) -> impl Iterator<Item = (N, &'a Path)> {
  let mut matches = items
    .filter_map(|(name, file)| Some((fuzzy_score(name.as_ref(), search)?, name, file)))
    .collect::<Vec<_>>();
  matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
  matches.dedup_by(|a, b| a.1 == b.1);
  matches
    .into_iter()
    .take(limit)
    .map(|(_, name, file)| (name, file))
}
