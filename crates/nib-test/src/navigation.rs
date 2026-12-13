//! Navigation snapshots use one-based character columns in every encoding.

use std::{fmt::Write as _, path::Path};

use gen_lsp_types as lsp;
use nib_analysis::resolve::normalise;
use nib_lsp::{Lines, convert};
use serde_json::json;

use crate::{
  carets::{Context, Failure, Marker, Runner, parse_marker},
  lsp::{show_position, show_range},
};

/// Looks up a navigation request by marker name.
#[must_use]
pub fn runner(name: &str) -> Option<Runner> {
  match name {
    "definition" => Some(definition),
    "references" => Some(references),
    "highlight" => Some(highlight),
    "prepare-rename" => Some(prepare_rename),
    "rename" => Some(rename),
    "symbols" => Some(symbols),
    "folding" => Some(folding),
    "selection" => Some(selection),
    "semantic-tokens" => Some(semantic_tokens),
    "semantic-tokens-range" => Some(semantic_tokens_range),
    "links" => Some(links),
    "workspace-symbols" => Some(workspace_symbols),
    "inlay-hints" => Some(inlay_hints),
    "file-rename" => Some(file_rename),
    _ => None,
  }
}

// Underline only the first line. An ellipsis marks a range that continues.
fn snippet(output: &mut String, lines: &Lines, range: lsp::Range) {
  let Some(line_range) = lines.index().line_range(range.start.line) else {
    return;
  };
  let text = &lines.text()[line_range.start().as_usize()..line_range.end().as_usize()];
  let column = |position: lsp::Position| {
    let offset = lines
      .offset(position)
      .map_or(0, nib_analysis::nixon::TextSize::as_usize);
    let start = line_range.start().as_usize();
    lines
      .text()
      .get(start..offset.clamp(start, line_range.end().as_usize()))
      .map_or(0, |prefix| prefix.chars().count())
  };
  let start = column(range.start);
  let (end, more) = if range.end.line == range.start.line {
    (column(range.end), "")
  } else {
    (text.chars().count(), "…")
  };
  let number = range.start.line + 1;
  let width = number.to_string().len();
  let _ = writeln!(output, "  {number} | {text}");
  let carets = "^".repeat(end.saturating_sub(start).max(1));
  let _ = writeln!(
    output,
    "  {:width$} | {}{carets}{more}",
    "",
    " ".repeat(start)
  );
}

fn location(output: &mut String, context: &Context<'_>, uri: &lsp::Uri, range: lsp::Range) {
  if *uri == context.uri {
    let _ = writeln!(output, "{}", show_range(&context.lines, range));
    snippet(output, &context.lines, range);
    return;
  }
  // Match the server's lexical resolution of `..`.
  let target = convert::uri_to_path(uri).map(|path| normalise(&path));
  let relative = relative(context, uri);
  let Some(text) = target.and_then(|target| std::fs::read_to_string(target).ok()) else {
    let _ = writeln!(
      output,
      "{relative}:{}:{}",
      range.start.line + 1,
      range.start.character + 1
    );
    return;
  };
  let lines = context.client.lines(&text);
  let _ = writeln!(output, "{relative}:{}", show_position(&lines, range.start));
  snippet(output, &lines, range);
}

// Use `$CASE` for paths outside the marker's directory.
fn relative(context: &Context<'_>, uri: &lsp::Uri) -> String {
  let target = convert::uri_to_path(uri).map(|path| normalise(&path));
  let base = convert::uri_to_path(&context.uri).map(|path| normalise(&path));
  match (&target, base.as_deref().and_then(Path::parent)) {
    (Some(target), Some(base)) => {
      target.strip_prefix(base).map_or_else(
        |_| {
          target.strip_prefix(&context.dir).map_or_else(
            |_| target.display().to_string(),
            |path| format!("$CASE/{}", path.display()),
          )
        },
        |path| path.display().to_string(),
      )
    },
    _ => uri.0.clone(),
  }
}

fn definition(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let params = context.at(marker);
  let response = context
    .client
    .request_json::<lsp::DefinitionRequest>(params)?;
  let mut output = String::new();
  let links = match response {
    None => Vec::new(),
    Some(lsp::DefinitionResponse::DefinitionLinkList(links)) => links,
    Some(lsp::DefinitionResponse::Definition(definition)) => {
      let locations = match definition {
        lsp::Definition::Location(location) => vec![location],
        lsp::Definition::LocationList(locations) => locations,
      };
      locations
        .into_iter()
        .map(|location| {
          lsp::LocationLink {
            origin_selection_range: None,
            target_uri:             location.uri,
            target_range:           location.range,
            target_selection_range: location.range,
          }
        })
        .collect()
    },
  };
  if links.is_empty() {
    output.push_str("no definition\n");
  }
  for link in links {
    if let Some(origin) = link.origin_selection_range {
      let _ = writeln!(output, "from {}", show_range(&context.lines, origin));
    }
    output.push_str("to ");
    location(
      &mut output,
      context,
      &link.target_uri,
      link.target_selection_range,
    );
    let local = link.target_uri == context.uri;
    if local && link.target_range != link.target_selection_range {
      let _ = writeln!(
        output,
        "  in {}",
        show_range(&context.lines, link.target_range)
      );
    }
  }
  Ok(output)
}

// `no-declaration` restricts the snapshot to uses.
fn references(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let mut params = context.at(marker);
  params["context"] = json!({
    "includeDeclaration": marker.argument.as_deref() != Some("no-declaration"),
  });
  let found = context
    .client
    .request_json::<lsp::ReferencesRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if found.is_empty() {
    output.push_str("no references\n");
  }
  for reference in found {
    location(&mut output, context, &reference.uri, reference.range);
  }
  Ok(output)
}

fn highlight(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let params = context.at(marker);
  let found = context
    .client
    .request_json::<lsp::DocumentHighlightRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if found.is_empty() {
    output.push_str("no highlights\n");
  }
  for highlight in found {
    let kind = match highlight.kind {
      Some(lsp::DocumentHighlightKind::Write) => "write",
      Some(lsp::DocumentHighlightKind::Read) => "read",
      _ => "text",
    };
    let _ = write!(output, "{kind} ");
    location(&mut output, context, &context.uri.clone(), highlight.range);
  }
  Ok(output)
}

fn prepare_rename(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let params = context.at(marker);
  let result = context
    .client
    .request_json::<lsp::PrepareRenameRequest>(params)?;
  let mut output = String::new();
  match result {
    None => output.push_str("cannot rename here\n"),
    Some(lsp::PrepareRenameResult::Range(range)) => {
      let _ = writeln!(output, "{}", show_range(&context.lines, range));
      snippet(&mut output, &context.lines, range);
    },
    Some(lsp::PrepareRenameResult::PrepareRenamePlaceholder(placeholder)) => {
      let _ = writeln!(
        output,
        "{} placeholder {:?}",
        show_range(&context.lines, placeholder.range),
        placeholder.placeholder
      );
      snippet(&mut output, &context.lines, placeholder.range);
    },
    Some(lsp::PrepareRenameResult::PrepareRenameDefaultBehavior(_)) => {
      output.push_str("default behaviour\n");
    },
  }
  Ok(output)
}

fn rename(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let mut params = context.at(marker);
  params["newName"] = json!(marker.argument.as_deref().unwrap_or_default());
  let edit = context.client.request_json::<lsp::RenameRequest>(params)?;
  edited_files(context, edit)
}

fn edited_files(
  context: &Context<'_>,
  edit: Option<lsp::WorkspaceEdit>,
) -> Result<String, Failure> {
  let changes = edit.and_then(|edit| edit.changes).unwrap_or_default();
  let mut output = String::new();
  if changes.is_empty() {
    output.push_str("no edits\n");
  }
  // The marker's file first, then the others by path.
  let mut changes = changes
    .into_iter()
    .map(|(uri, edits)| (uri != context.uri, relative(context, &uri), uri, edits))
    .collect::<Vec<_>>();
  changes.sort_by(|left, right| (left.0, &left.1).cmp(&(right.0, &right.1)));
  for (other, path, uri, edits) in changes {
    let text = if other {
      let Some(text) =
        convert::uri_to_path(&uri).and_then(|path| std::fs::read_to_string(path).ok())
      else {
        let _ = writeln!(
          output,
          "{path}: {} edits to an unreadable file",
          edits.len()
        );
        continue;
      };
      text
    } else {
      context.lines.text().to_owned()
    };
    let edited = context.apply(&text, &edits)?;
    if other {
      let _ = writeln!(output, "{path}: {} edits:", edits.len());
    } else {
      let _ = writeln!(output, "{} edits:", edits.len());
    }
    for line in edited.lines() {
      // Markers would only repeat the request.
      if parse_marker(line).is_none() {
        let _ = writeln!(output, "  {line}");
      }
    }
  }
  Ok(output)
}

const fn symbol_kind(kind: lsp::SymbolKind) -> &'static str {
  match kind {
    lsp::SymbolKind::Function => "function",
    lsp::SymbolKind::Object => "object",
    lsp::SymbolKind::Array => "array",
    lsp::SymbolKind::String => "string",
    lsp::SymbolKind::Number => "number",
    lsp::SymbolKind::Boolean => "boolean",
    lsp::SymbolKind::Variable => "variable",
    lsp::SymbolKind::Null => "null",
    lsp::SymbolKind::Field => "field",
    lsp::SymbolKind::Namespace => "namespace",
    _ => "other",
  }
}

fn symbol_tree(output: &mut String, lines: &Lines, symbols: &[lsp::DocumentSymbol], depth: usize) {
  for symbol in symbols {
    let detail = symbol
      .detail
      .as_ref()
      .map_or_else(String::new, |detail| format!(" ({detail})"));
    let _ = writeln!(
      output,
      "{:indent$}{} {}{detail} {} name {}",
      "",
      symbol_kind(symbol.kind),
      symbol.name,
      show_range(lines, symbol.range),
      show_range(lines, symbol.selection_range),
      indent = depth * 2
    );
    if let Some(children) = &symbol.children {
      symbol_tree(output, lines, children, depth + 1);
    }
  }
}

fn symbols(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let params = context.document();
  let response = context
    .client
    .request_json::<lsp::DocumentSymbolRequest>(params)?;
  let mut output = String::new();
  match response {
    Some(lsp::DocumentSymbolResponse::DocumentSymbolList(symbols)) => {
      symbol_tree(&mut output, &context.lines, &symbols, 0);
    },
    Some(lsp::DocumentSymbolResponse::SymbolInformationList(_)) => {
      output.push_str("flat symbols\n");
    },
    None => {},
  }
  if output.is_empty() {
    output.push_str("no symbols\n");
  }
  Ok(output)
}

fn folding(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let params = context.document();
  let ranges = context
    .client
    .request_json::<lsp::FoldingRangeRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if ranges.is_empty() {
    output.push_str("no folding ranges\n");
  }
  for range in ranges {
    let kind = match range.kind {
      Some(lsp::FoldingRangeKind::Comment) => " comment",
      Some(lsp::FoldingRangeKind::Imports) => " imports",
      Some(lsp::FoldingRangeKind::Region) => " region",
      _ => "",
    };
    let point = |line: u32, character: Option<u32>| {
      character.map_or_else(
        || format!("{}", line + 1),
        |character| show_position(&context.lines, lsp::Position { line, character }),
      )
    };
    let first = context
      .lines
      .index()
      .line_range(range.start_line)
      .map_or("", |line| {
        &context.lines.text()[line.start().as_usize()..line.end().as_usize()]
      });
    let _ = writeln!(
      output,
      "{}-{}{kind} | {}",
      point(range.start_line, range.start_character),
      point(range.end_line, range.end_character),
      first.trim()
    );
  }
  Ok(output)
}

fn selection(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let mut params = context.document();
  params["positions"] = json!([context.lines.position(marker.start)]);
  let ranges = context
    .client
    .request_json::<lsp::SelectionRangeRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  for range in ranges {
    let mut current = Some(&range);
    while let Some(selection) = current {
      let mut shown = context
        .text(selection.range)
        .unwrap_or_default()
        .replace('\n', "⏎");
      if shown.chars().count() > 40 {
        shown = shown.chars().take(37).collect::<String>() + "...";
      }
      let _ = writeln!(
        output,
        "{} {shown}",
        show_range(&context.lines, selection.range)
      );
      current = selection.parent.as_deref();
    }
  }
  Ok(output)
}

fn decode(context: &Context<'_>, tokens: &lsp::SemanticTokens) -> String {
  let legend = match &context
    .client
    .initialized
    .capabilities
    .semantic_tokens_provider
  {
    Some(lsp::SemanticTokensProvider::SemanticTokensOptions(options)) => Some(&options.legend),
    Some(lsp::SemanticTokensProvider::SemanticTokensRegistrationOptions(options)) => {
      Some(&options.semantic_tokens_options.legend)
    },
    None => None,
  };
  let Some(legend) = legend else {
    return "no legend\n".to_owned();
  };
  let mut output = String::new();
  let (mut line, mut character) = (0, 0);
  for token in &tokens.data {
    if token.delta_line > 0 {
      line += token.delta_line;
      character = token.delta_start;
    } else {
      character += token.delta_start;
    }
    let start = lsp::Position { line, character };
    let end = lsp::Position {
      line,
      character: character + token.length,
    };
    let range = lsp::Range { start, end };
    let text = context.text(range).unwrap_or("<invalid>");
    let kind = usize::try_from(token.token_type)
      .ok()
      .and_then(|index| legend.token_types.get(index))
      .map_or("?", String::as_str);
    let modifiers = legend
      .token_modifiers
      .iter()
      .enumerate()
      .filter(|(index, _)| {
        u32::try_from(*index)
          .ok()
          .and_then(|index| 1_u32.checked_shl(index))
          .is_some_and(|bit| token.token_modifiers_bitset & bit != 0)
      })
      .fold(String::new(), |mut joined, (_, modifier)| {
        let _ = write!(joined, ".{modifier}");
        joined
      });
    let _ = writeln!(
      output,
      "{} {kind}{modifiers} {text:?}",
      show_position(&context.lines, start)
    );
  }
  if output.is_empty() {
    output.push_str("no tokens\n");
  }
  output
}

fn semantic_tokens(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let params = context.document();
  let tokens = context
    .client
    .request_json::<lsp::SemanticTokensRequest>(params)?;
  Ok(tokens.map_or_else(
    || "no tokens\n".to_owned(),
    |tokens| decode(context, &tokens),
  ))
}

fn semantic_tokens_range(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let mut params = context.document();
  params["range"] = json!(context.range(marker));
  let tokens = context
    .client
    .request_json::<lsp::SemanticTokensRangeRequest>(params)?;
  Ok(tokens.map_or_else(
    || "no tokens\n".to_owned(),
    |tokens| decode(context, &tokens),
  ))
}

fn links(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let params = context.document();
  let found = context
    .client
    .request_json::<lsp::DocumentLinkRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if found.is_empty() {
    output.push_str("no links\n");
  }
  for link in found {
    let _ = writeln!(output, "{}", show_range(&context.lines, link.range));
    snippet(&mut output, &context.lines, link.range);
    if let Some(target) = &link.target {
      output.push_str("  -> ");
      location(&mut output, context, target, lsp::Range::default());
    }
  }
  Ok(output)
}

fn workspace_symbols(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let query = marker.argument.as_deref().unwrap_or_default();
  let found = context
    .client
    .request_json::<lsp::WorkspaceSymbolRequest>(json!({ "query": query }))?;
  let symbols = match found {
    None => Vec::new(),
    Some(lsp::WorkspaceSymbolResponse::WorkspaceSymbolList(symbols)) => {
      symbols
        .into_iter()
        .filter_map(|symbol| {
          let lsp::WorkspaceSymbolLocation::Location(location) = symbol.location else {
            return None;
          };
          Some((symbol.base_symbol_information, location))
        })
        .collect()
    },
    Some(lsp::WorkspaceSymbolResponse::SymbolInformationList(symbols)) => {
      symbols
        .into_iter()
        .map(|symbol| (symbol.base_symbol_information, symbol.location))
        .collect()
    },
  };
  let mut output = String::new();
  if symbols.is_empty() {
    output.push_str("no symbols\n");
  }
  for (symbol, location) in symbols {
    let container = symbol
      .container_name
      .map_or_else(String::new, |container| format!(" in {container}"));
    let _ = write!(
      output,
      "{} {}{container} at ",
      symbol_kind(symbol.kind),
      symbol.name
    );
    self::location(&mut output, context, &location.uri, location.range);
  }
  Ok(output)
}

fn inlay_hints(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let mut params = context.document();
  params["range"] = json!(lsp::Range {
    start: lsp::Position::default(),
    end:   context
      .lines
      .position(convert::text_size(context.lines.text().len())),
  });
  let hints = context
    .client
    .request_json::<lsp::InlayHintRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if hints.is_empty() {
    output.push_str("no hints\n");
  }
  for hint in hints {
    let label = match hint.label {
      lsp::Label::String(label) => label,
      lsp::Label::InlayHintLabelPartList(parts) => {
        parts.into_iter().map(|part| part.value).collect()
      },
    };
    let tooltip = match hint.tooltip {
      Some(lsp::Tooltip::String(tooltip)) => format!(" ({tooltip})"),
      Some(lsp::Tooltip::MarkupContent(markup)) => {
        format!(" ({})", markup.value)
      },
      None => String::new(),
    };
    let _ = writeln!(
      output,
      "{} {label:?}{tooltip}",
      show_position(&context.lines, hint.position)
    );
  }
  Ok(output)
}

// The rename destination is relative to the case root.
fn file_rename(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let argument = marker.argument.clone().unwrap_or_default();
  let (old, new) = if let Some((old, new)) = argument.split_once(" -> ") {
    (context.dir.join(old), context.dir.join(new))
  } else {
    let old = convert::uri_to_path(&context.uri).unwrap_or_default();
    (old, context.dir.join(&argument))
  };
  let params = lsp::RenameFilesParams {
    files: vec![lsp::FileRename {
      old_uri: convert::path_to_uri(&old),
      new_uri: convert::path_to_uri(&new),
    }],
  };
  let edit = context
    .client
    .request::<lsp::WillRenameFilesRequest>(params)?;
  edited_files(context, edit)
}
