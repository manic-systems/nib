//! Lexical renames stay within a file. Cross-file renames follow static
//! imports and require a complete index. Callers outside the index can
//! still depend on the old name of a parameter.

use std::collections::HashMap;

use gen_lsp_types as lsp;
use nib_analysis::{
  LineIndex,
  PositionEncoding,
  ScopeMap,
  nixon::{
    SyntaxKind,
    TextRange,
    TextSize,
    ast::{AstNode as _, Inherit},
  },
  scope::{
    Definition,
    DefinitionId,
    Reference,
    ReferenceKind,
    Resolution,
    ScopeId,
    ScopeKind,
    SiteKind,
  },
  syntax::{attribute_text, element_trimmed_range, is_identifier, single_token},
};
use nib_lint::TextEdit;

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  ide::{
    cross,
    cursor::{Analysis, At, best_token, target_at},
    split_inherit,
    with_blanks_before,
  },
};

pub(crate) struct PrepareRename;

impl Handler for PrepareRename {
  type Request = lsp::PrepareRenameRequest;

  const NEEDS_INDEX: bool = true;

  fn capabilities(_client: &Client, _capabilities: &mut lsp::ServerCapabilities) {
    // Advertised by `Rename` as its `prepareProvider`.
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::PrepareRenameParams,
  ) -> Result<Option<lsp::PrepareRenameResult>, Error> {
    let Some(At {
      document,
      analysis,
      lines,
      offset,
    }) = At::of(&snapshot, &params.text_document_position_params)?
    else {
      return Ok(None);
    };
    let placeholder = |range: TextRange, name: &str| {
      lsp::PrepareRenameResult::PrepareRenamePlaceholder(lsp::PrepareRenamePlaceholder {
        range:       lines.range(range),
        placeholder: attribute_text(name),
      })
    };
    if let Some((subject, range)) = cross::subject_at(&snapshot, &analysis, document.file, offset) {
      cross::check_visible(&snapshot, &subject).map_err(Error::request_failed)?;
      return Ok(Some(placeholder(range, subject.name())));
    }
    let Some(subject) = subject(&analysis, offset).map_err(Error::request_failed)? else {
      return Ok(None);
    };
    let name = &analysis.map.definition(subject.definition).name;
    Ok(Some(placeholder(subject.range, name)))
  }
}

pub(crate) struct Rename;

impl Handler for Rename {
  type Request = lsp::RenameRequest;

  const NEEDS_INDEX: bool = true;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.rename_provider = Some(lsp::RenameProvider::RenameOptions(lsp::RenameOptions {
      prepare_provider:           Some(true),
      work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
    }));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::RenameParams,
  ) -> Result<Option<lsp::WorkspaceEdit>, Error> {
    let Some(at) = At::of(&snapshot, &params.text_document_position_params)? else {
      return Ok(None);
    };
    let new = parse_name(&params.new_name).map_err(Error::request_failed)?;
    let (file, offset) = (at.document.file, at.offset);
    let by_file = match cross::subject_at(&snapshot, &at.analysis, file, offset) {
      Some((subject, _)) => cross::rename(&snapshot, &subject, &new),
      None => edits(&at.analysis, offset, &new).map(|edits| HashMap::from([(file, edits)])),
    }
    .map_err(Error::request_failed)?;
    super::file_edits(&snapshot, by_file).map(Some)
  }
}

struct Subject {
  definition: DefinitionId,
  range:      TextRange,
}

fn subject(analysis: &Analysis, offset: TextSize) -> Result<Option<Subject>, String> {
  let target = target_at(analysis, offset);
  // The name in `inherit x;` binds an inner `x` and reads an outer one;
  // renaming it renames the inner binding, which is the one it declares.
  if let (Some(definition), Some(range)) = (target.definition, target.range) {
    return Ok(Some(Subject { definition, range }));
  }
  if let Some(reference) = target.reference {
    let reference = analysis.map.reference(reference);
    let name = &reference.name;
    return match &reference.resolution {
      Resolution::Definition(definition) => {
        Ok(Some(Subject {
          definition: *definition,
          range:      reference.range,
        }))
      },
      Resolution::With(_) => Err(format!("cannot rename `{name}` through `with`")),
      Resolution::Global => Err(format!("`{name}` is a builtin")),
      Resolution::Unresolved => Err(format!("`{name}` is not defined")),
    };
  }
  let token = best_token(&analysis.parsed, offset);
  let in_path = token
    // Only names count, not the keyword, parentheses or punctuation.
    .filter(|token| {
      matches!(
        token.kind(),
        SyntaxKind::Identifier
          | SyntaxKind::OrKeyword
          | SyntaxKind::StringFragment
          | SyntaxKind::Quote
      )
    })
    .is_some_and(|token| {
      token
        .ancestors()
        .take(3)
        .any(|node| matches!(node.kind(), SyntaxKind::AttributePath | SyntaxKind::Inherit))
    });
  if in_path && target.with.is_none() {
    return Err("cannot resolve references to this attribute".to_owned());
  }
  Ok(None)
}

pub(crate) struct NewName {
  pub value:      String,
  /// How it is written: the identifier, or the quoted string.
  pub text:       String,
  pub identifier: bool,
}

/// Strips redundant quotes from identifiers. Preserves quotes for names
/// that can only appear as attribute keys.
pub(crate) fn parse_name(input: &str) -> Result<NewName, String> {
  let input = input.trim();
  if let Some(inner) = input
    .strip_prefix('"')
    .and_then(|rest| rest.strip_suffix('"'))
    .filter(|_| input.len() >= 2)
  {
    let value = nib_analysis::string::unescape(inner)
      .ok_or_else(|| format!("{input} is not a plain Nix string"))?;
    return Ok(NewName {
      identifier: is_identifier(&value),
      text: attribute_text(&value),
      value,
    });
  }
  if single_token(input).is_some_and(crate::ide::is_keyword) {
    return Err(format!("`{input}` is a keyword"));
  }
  if !is_identifier(input) {
    return Err(format!(
      "invalid identifier `{input}`. Quote it for an attribute name"
    ));
  }
  Ok(NewName {
    value:      input.to_owned(),
    text:       input.to_owned(),
    identifier: true,
  })
}

fn construct(map: &ScopeMap, scope: ScopeId) -> &'static str {
  match map.scope(scope).kind {
    ScopeKind::Let | ScopeKind::LegacyLet => "`let`",
    ScopeKind::Rec => "`rec` set",
    ScopeKind::Lambda => "function",
    ScopeKind::Root | ScopeKind::With(_) => "scope",
  }
}

/// Renames every site of a merged binding (`a.x = 1; a.y = 2;`) and
/// every lexical use. Parameters and referenced bindings need identifiers.
pub(crate) fn edits(
  analysis: &Analysis,
  offset: TextSize,
  new: &NewName,
) -> Result<Vec<TextEdit>, String> {
  let subject = subject(analysis, offset)?.ok_or("no variable to rename")?;
  let map = &analysis.map;
  let definition = map.definition(subject.definition);
  if *new.value == *definition.name {
    return Ok(Vec::new());
  }
  let index = LineIndex::new(analysis.text());
  let line = |offset: TextSize| {
    index
      .position(analysis.text(), offset, PositionEncoding::Utf8)
      .line
      + 1
  };
  let old = &definition.name;
  if !new.identifier {
    let parameter = definition.sites.iter().any(|site| {
      matches!(
        site.kind,
        SiteKind::Parameter | SiteKind::NamedParameter { .. }
      )
    });
    if parameter || map.references_to(definition.id).next().is_some() {
      return Err(format!(
        "referenced bindings require an identifier, got {}",
        new.text
      ));
    }
  }
  check_captures(analysis, definition, &new.value, &line)?;

  let mut edits = Vec::new();
  for site in &definition.sites {
    match site.kind {
      SiteKind::Inherit { source } => {
        inherit_site(
          analysis,
          &definition.name,
          Some(definition.id),
          site.node,
          site.name_range,
          source,
          new,
          &mut edits,
        )?;
      },
      SiteKind::Binding { .. } | SiteKind::Parameter | SiteKind::NamedParameter { .. } => {
        edits.push(TextEdit::replace(site.name_range, &new.text));
      },
    }
  }
  for reference in map.references_to(definition.id) {
    match reference.kind {
      ReferenceKind::Identifier => {
        edits.push(TextEdit::replace(reference.range, &new.text));
      },
      ReferenceKind::Inherit => {
        let rewritten = inherit_reference(analysis, reference, &new.text).ok_or_else(|| {
          format!(
            "cannot rewrite the `inherit {old}` at line {}",
            line(reference.range.start())
          )
        })?;
        edits.extend(rewritten);
      },
    }
  }
  sort_disjoint(&mut edits)?;
  Ok(edits)
}

/// Rejects overlapping edits after sorting by source position.
pub(crate) fn sort_disjoint(edits: &mut [TextEdit]) -> Result<(), String> {
  edits.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
  if edits
    .windows(2)
    .any(|pair| pair[0].range.end() > pair[1].range.start())
  {
    return Err("rename would overlap edits".to_owned());
  }
  Ok(())
}

/// Checks capture both ways. An inner binding can intercept a renamed
/// use, and the new binding can shadow existing uses, including globals,
/// `with` lookups and unresolved names.
fn check_captures(
  analysis: &Analysis,
  definition: &Definition,
  new: &str,
  line: &dyn Fn(TextSize) -> u32,
) -> Result<(), String> {
  let map = &analysis.map;
  let scope = definition.scope;
  let old = &definition.name;
  if let Some(existing) = map.scope(scope).get(new) {
    return Err(format!(
      "`{new}` already bound in this {} on line {}",
      construct(map, scope),
      line(map.definition(existing).name_range().start())
    ));
  }
  for reference in map.references_to(definition.id) {
    let from = analysis.evaluated_in(reference);
    let inner = map
      .ancestors(from)
      .take_while(|candidate| candidate.id != scope)
      .find_map(|candidate| candidate.get(new));
    if let Some(inner) = inner {
      return Err(format!(
        "`{old}` on line {} would resolve to `{new}` on line {}",
        line(reference.range.start()),
        line(map.definition(inner).name_range().start())
      ));
    }
  }
  for other in map.references_named_in(new, map.scope(scope).range) {
    let captured = map
      .ancestors(other.scope)
      .find(|candidate| candidate.id == scope || candidate.get(new).is_some())
      .is_some_and(|candidate| candidate.id == scope);
    if captured {
      let meaning = match &other.resolution {
        Resolution::Definition(_) => "the outer binding",
        Resolution::Global => "the builtin",
        Resolution::With(_) => "a `with` attribute",
        Resolution::Unresolved => "an undefined name",
      };
      return Err(format!(
        "renaming would capture `{new}` on line {} (currently {meaning})",
        line(other.range.start())
      ));
    }
  }
  Ok(())
}

/// Renaming the bound key changes `inherit x;` to `new = x;` and
/// `inherit (s) x;` to `new = (s).x;`. Rename references in the copied
/// source too. Plain `inherit "x y";` has no equivalent variable expression.
pub(crate) fn inherit_site(
  analysis: &Analysis,
  name: &str,
  renamed: Option<DefinitionId>,
  node: nib_analysis::nixon::ElementId,
  name_range: TextRange,
  source: Option<nib_analysis::nixon::ElementId>,
  new: &NewName,
  edits: &mut Vec<TextEdit>,
) -> Result<(), String> {
  let inherit = analysis
    .node(node)
    .and_then(Inherit::cast)
    .ok_or("the `inherit` could not be found")?;
  let component = analysis.slice(name_range).to_owned();
  let single = inherit.attributes().count() == 1;
  if source.and_then(|source| analysis.node(source)).is_none() {
    if !is_identifier(name) {
      return Err(format!("cannot reference quoted inherited name `{name}`"));
    }
    let binding = format!("{} = {component};", new.text);
    let removed = with_blanks_before(analysis.text(), name_range);
    edits.extend(split_inherit(inherit, removed, &binding));
    return Ok(());
  }
  let syntax = inherit.syntax();
  let open = syntax.token(SyntaxKind::LeftParen);
  let close = syntax.token(SyntaxKind::RightParen);
  let keyword = syntax.token(SyntaxKind::InheritKeyword);
  let semicolon = syntax.token(SyntaxKind::Semicolon);
  let (Some(open), Some(close), Some(keyword), Some(semicolon)) = (open, close, keyword, semicolon)
  else {
    return Err("the `inherit` is incomplete".to_owned());
  };
  if single {
    // In place, so edits to uses inside the source still apply.
    edits.push(TextEdit::replace(
      TextRange::new(keyword.range().start(), open.range().start()),
      format!("{} = ", new.text),
    ));
    edits.push(TextEdit::replace(
      TextRange::new(close.range().end(), semicolon.range().start()),
      format!(".{component}"),
    ));
    return Ok(());
  }
  // The copied source must name the renamed binding by its new name too.
  let source_range = TextRange::new(open.range().start(), close.range().end());
  let mut copied = String::new();
  let mut cursor = source_range.start();
  let inside = renamed
    .into_iter()
    .flat_map(|renamed| analysis.map.references_to(renamed));
  for reference in inside {
    if source_range.contains_range(reference.range) {
      copied.push_str(analysis.slice(TextRange::new(cursor, reference.range.start())));
      copied.push_str(&new.text);
      cursor = reference.range.end();
    }
  }
  copied.push_str(analysis.slice(TextRange::new(cursor, source_range.end())));
  edits.push(TextEdit::delete(with_blanks_before(
    analysis.text(),
    name_range,
  )));
  edits.push(TextEdit::insert(
    semicolon.range().end(),
    format!(" {} = {copied}.{component};", new.text),
  ));
  Ok(())
}

/// Renaming the outer variable turns `inherit x;` into `x = new;` to
/// keep the inner key. Leave sibling names in the original clause.
pub(crate) fn inherit_reference(
  analysis: &Analysis,
  reference: &Reference,
  value: &str,
) -> Option<Vec<TextEdit>> {
  let element = analysis.element(reference.element)?;
  let inherit = Inherit::cast(element.parent()?)?;
  let key = analysis.slice(element_trimmed_range(element));
  let removed = with_blanks_before(analysis.text(), reference.range);
  Some(split_inherit(
    inherit,
    removed,
    &format!("{key} = {value};"),
  ))
}
