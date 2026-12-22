//! Return all merged binding sites. For example, `a.x = 1; a.y = 2;`
//! defines `a` twice. Plain `inherit x;` navigates to the outer binding.
//! When only `with` can supply a name, list candidate headers innermost first.

use gen_lsp_types as lsp;
use nib_analysis::{
  line_index,
  nixon::{TextRange, TokenNode},
  parse,
  scope::{DefinitionId, Resolution, SiteKind},
  syntax::element_trimmed_range,
  types::{ScopeRoot, Site, eval},
};
use nib_lint::hooks::{self, Kind};

use crate::{
  Client,
  Error,
  Handler,
  Lines,
  Snapshot,
  convert,
  ide::{
    self,
    cursor::{Analysis, At, Target, target_at, with_header},
    evaluated,
    paths,
  },
};

pub(crate) struct Definition;

impl Handler for Definition {
  type Request = lsp::DefinitionRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.definition_provider = Some(lsp::DefinitionProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DefinitionParams,
  ) -> Result<Option<lsp::DefinitionResponse>, Error> {
    let Some(at) = At::of(&snapshot, &params.text_document_position_params)? else {
      return Ok(None);
    };
    let target = target_at(&at.analysis, at.offset);
    let token = target
      .token
      .and_then(|id| at.analysis.element(id))
      .and_then(nib_analysis::nixon::Element::as_token);
    let mut links = Vec::new();
    let word = hooks::cursor_at(
      &snapshot.db,
      at.document.file,
      &at.analysis.parsed,
      &at.analysis.map,
      at.offset,
    );
    if let Some(word) = &word
      && let Some(&declaration) = word.locals.get(word.text)
    {
      let range = at.lines.range(declaration);
      links.push(lsp::LocationLink {
        origin_selection_range: Some(at.lines.range(word.range)),
        target_uri:             at.document.uri.clone(),
        target_range:           range,
        target_selection_range: range,
      });
    } else if let Some(word) = &word
      && word.kind == Kind::Command
    {
      let model = word.build.hooks();
      for f in model.functions().filter(|f| f.name == word.text) {
        let range = snapshot.lines_of(f.file).range(f.range);
        links.push(lsp::LocationLink {
          origin_selection_range: Some(at.lines.range(word.range)),
          target_uri:             snapshot.uri_of(f.file),
          target_range:           range,
          target_selection_range: range,
        });
      }
    } else if let Some(word) = word
      && word.kind == Kind::Argument
      && let Some(root) =
        nib_analysis::source::Source::root(&snapshot.db, at.document.file, word.build.drv)
      && let Some(path) = nib_analysis::source::child(&root, word.text).filter(|p| p.is_file())
    {
      links.push(lsp::LocationLink {
        origin_selection_range: Some(at.lines.range(word.range)),
        target_uri:             convert::path_to_uri(&path),
        target_range:           lsp::Range::default(),
        target_selection_range: lsp::Range::default(),
      });
    }
    if let Some(token) = token
      && matches!(token.text(), "pname" | "name")
      && let Some(id) = nib_analysis::packages::at(
        &snapshot.db,
        at.document.file,
        &at.analysis.parsed,
        token.range(),
      )
    {
      for reg in id.registrations.iter().chain(&id.related) {
        let range = snapshot.lines_of(reg.file).range(reg.range);
        links.push(lsp::LocationLink {
          origin_selection_range: Some(at.lines.range(token.range())),
          target_uri:             snapshot.uri_of(reg.file),
          target_range:           range,
          target_selection_range: range,
        });
      }
    }
    if links.is_empty()
      && let Some(token) = token
    {
      links = links_of(&snapshot, &at, target, token);
      let here = links.iter().all(|link| {
        link.target_uri == at.document.uri
          && Some(link.target_selection_range) == link.origin_selection_range
      });
      if here {
        let values = value_links(&snapshot, &at, token);
        if !values.is_empty() {
          links = values;
        }
      }
      if links.is_empty() {
        links = typed_links(&snapshot, &at, token);
      }
      if links.is_empty() {
        links = evaluated_links(&snapshot, &at, token);
      }
    }
    if links.is_empty() {
      return Ok(None);
    }
    Ok(Some(if snapshot.client.definition_links {
      lsp::DefinitionResponse::DefinitionLinkList(links)
    } else {
      lsp::DefinitionResponse::Definition(lsp::Definition::LocationList(
        links
          .into_iter()
          .map(|link| {
            lsp::Location {
              uri:   link.target_uri,
              range: link.target_selection_range,
            }
          })
          .collect(),
      ))
    }))
  }
}

fn links_of(
  snapshot: &Snapshot,
  at: &At<'_>,
  target: Target,
  token: TokenNode<'_, '_>,
) -> Vec<lsp::LocationLink> {
  let At {
    document,
    analysis,
    lines,
    ..
  } = at;
  if let Some(file) = paths::resolve_token(&snapshot.db, document, token) {
    let start = lsp::Range::default();
    return vec![lsp::LocationLink {
      origin_selection_range: Some(lines.range(token.range())),
      target_uri:             convert::path_to_uri(&file),
      target_range:           start,
      target_selection_range: start,
    }];
  }
  let link = |origin: TextRange, target: TextRange, selection: TextRange| {
    lsp::LocationLink {
      origin_selection_range: Some(lines.range(origin)),
      target_uri:             document.uri.clone(),
      target_range:           lines.range(target),
      target_selection_range: lines.range(selection),
    }
  };
  // A plain `inherit x;` is both; going to definition means the outer `x`.
  if let Some(reference) = target.reference {
    let reference = analysis.map.reference(reference);
    return match &reference.resolution {
      Resolution::Definition(definition) => {
        sites(analysis, *definition)
          .map(|(full, name)| link(reference.range, full, name))
          .collect()
      },
      Resolution::With(withs) => {
        withs
          .iter()
          .filter_map(|with| with_header(analysis, *with))
          .map(|(header, keyword)| link(reference.range, header, keyword))
          .collect()
      },
      Resolution::Global | Resolution::Unresolved => Vec::new(),
    };
  }
  if let (Some(definition), Some(origin)) = (target.definition, target.range) {
    return sites(analysis, definition)
      .map(|(full, name)| link(origin, full, name))
      .collect();
  }
  Vec::new()
}

fn typed_links(
  snapshot: &Snapshot,
  at: &At<'_>,
  token: TokenNode<'_, '_>,
) -> Vec<lsp::LocationLink> {
  let db = &snapshot.db;
  let document = at.document;
  // A name in a selection `value.a.b` or `value ? a.b` goes to the sites
  // of the attribute when the type of `value` defines it.
  let field = ide::parameter_for_key(snapshot, document.file, token)
    .or_else(|| evaluated::selected_field(db, document.file, token));
  let sites = field.map_or_else(Vec::new, |field| field.sites);
  site_links(snapshot, at, token, sites)
}

/// Returns definition links to the evaluated source of a `context.nix` value,
/// provided the target file has not changed since evaluation.
fn value_links(
  snapshot: &Snapshot,
  at: &At<'_>,
  token: TokenNode<'_, '_>,
) -> Vec<lsp::LocationLink> {
  let db = &snapshot.db;
  let found = evaluated::value_at(db, at.document.file, &at.analysis.map, token);
  let Some((root, path)) = found else {
    return Vec::new();
  };
  let _ = snapshot.value(root, &path);
  let site = eval::value_site(db, root, path);
  site_links(snapshot, at, token, site.into_iter().collect())
}

fn site_links(
  snapshot: &Snapshot,
  at: &At<'_>,
  token: TokenNode<'_, '_>,
  sites: Vec<Site>,
) -> Vec<lsp::LocationLink> {
  let db = &snapshot.db;
  let (document, lines) = (at.document, &at.lines);
  sites
    .into_iter()
    .map(|site| {
      let target = Lines::new(
        site.file.text(db),
        line_index(db, site.file),
        snapshot.encoding(),
      );
      let parsed = parse(db, site.file);
      // Select the parameter name when its node spans the whole function.
      let full = parsed
        .document()
        .element(site.node)
        .filter(|element| element.kind() != nib_analysis::nixon::SyntaxKind::Lambda)
        .map_or(site.name_range, element_trimmed_range);
      lsp::LocationLink {
        origin_selection_range: Some(lines.range(token.range())),
        target_uri:             if site.file == document.file {
          document.uri.clone()
        } else {
          convert::path_to_uri(site.file.path(db))
        },
        target_range:           target.range(full),
        target_selection_range: target.range(site.name_range),
      }
    })
    .collect()
}

fn evaluated_links(
  snapshot: &Snapshot,
  at: &At<'_>,
  token: TokenNode<'_, '_>,
) -> Vec<lsp::LocationLink> {
  let db = &snapshot.db;
  let (document, lines) = (at.document, &at.lines);
  let Some((root, path)) = evaluated::subject_at(db, document.file, token) else {
    return Vec::new();
  };
  let Some(root) = root.scope() else {
    return Vec::new();
  };
  let Some(view) = snapshot.evaluated(root) else {
    return Vec::new();
  };
  let targets = match root {
    ScopeRoot::Options(_) => {
      view
        .evaluation
        .option(root, &path)
        .map_or_else(Vec::new, evaluated::declarations)
    },
    ScopeRoot::Packages(_) => {
      view
        .package_detail(root, &path)
        .and_then(|detail| {
          let info = detail.value.value.as_ref().ok()?;
          let position = info
            .position
            .as_ref()
            .or(info.attribute_position.as_ref())?;
          Some(vec![(position.file.clone(), position.line)])
        })
        .unwrap_or_default()
    },
  };
  targets
    .into_iter()
    .map(|(file, line)| {
      // A line of a file that is not open is enough: the client opens it.
      let position = lsp::Position {
        line:      line.saturating_sub(1),
        character: 0,
      };
      let range = lsp::Range {
        start: position,
        end:   position,
      };
      lsp::LocationLink {
        origin_selection_range: Some(lines.range(token.range())),
        target_uri:             convert::path_to_uri(&file),
        target_range:           range,
        target_selection_range: range,
      }
    })
    .collect()
}

fn sites(
  analysis: &Analysis,
  definition: DefinitionId,
) -> impl Iterator<Item = (TextRange, TextRange)> + '_ {
  analysis
    .map
    .definition(definition)
    .sites
    .iter()
    .map(|site| {
      let full = match site.kind {
        // A simple parameter or alias shares its node with the lambda.
        SiteKind::Parameter => site.name_range,
        _ => {
          analysis
            .element(site.node)
            .map_or(site.name_range, element_trimmed_range)
        },
      };
      (full, site.name_range)
    })
}
