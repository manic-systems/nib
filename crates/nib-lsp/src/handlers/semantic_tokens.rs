//! Walk tokens and resolution tables in source order, counting columns
//! incrementally. Split multiline tokens unless the client supports them.

use gen_lsp_types as lsp;
use nib_analysis::{
  PositionEncoding,
  nixon::{Element, SyntaxKind, TextRange, TextSize, TokenNode},
  scope::{DefinitionId, DefinitionKind, Resolution},
};

use crate::{Client, Error, Handler, Lines, Snapshot, ide::cursor::Analysis};

const TYPES: [&str; 12] = [
  "comment",
  "keyword",
  "string",
  "number",
  "operator",
  "parameter",
  "variable",
  "property",
  "function",
  "escapeSequence",
  "path",
  "punctuation",
];

const COMMENT: u32 = 0;
const KEYWORD: u32 = 1;
const STRING: u32 = 2;
const NUMBER: u32 = 3;
const OPERATOR: u32 = 4;
const PARAMETER: u32 = 5;
const VARIABLE: u32 = 6;
const PROPERTY: u32 = 7;
const FUNCTION: u32 = 8;
const ESCAPE: u32 = 9;
const PATH: u32 = 10;
const PUNCTUATION: u32 = 11;

const MODIFIERS: [&str; 5] = [
  "declaration",
  "defaultLibrary",
  "withAttribute",
  "unresolved",
  "interpolation",
];

const DECLARATION: u32 = 1;
const DEFAULT_LIBRARY: u32 = 1 << 1;
const WITH_ATTRIBUTE: u32 = 1 << 2;
const UNRESOLVED: u32 = 1 << 3;
const INTERPOLATION: u32 = 1 << 4;

fn legend() -> lsp::SemanticTokensLegend {
  lsp::SemanticTokensLegend {
    token_types:     TYPES.iter().map(|name| (*name).to_owned()).collect(),
    token_modifiers: MODIFIERS.iter().map(|name| (*name).to_owned()).collect(),
  }
}

pub(crate) struct SemanticTokensFull;

impl Handler for SemanticTokensFull {
  type Request = lsp::SemanticTokensRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.semantic_tokens_provider = Some(
      lsp::SemanticTokensProvider::SemanticTokensOptions(lsp::SemanticTokensOptions {
        legend:                     legend(),
        range:                      Some(lsp::SemanticTokensOptionsRange::Bool(true)),
        full:                       Some(lsp::Full::Bool(true)),
        work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
      }),
    );
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::SemanticTokensParams,
  ) -> Result<Option<lsp::SemanticTokens>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(&snapshot, document) else {
      return Ok(None);
    };
    let range = analysis.whole();
    let lines = document.lines(snapshot.encoding());
    Ok(Some(tokens(&analysis, &lines, range, snapshot.client)))
  }
}

pub(crate) struct SemanticTokensRange;

impl Handler for SemanticTokensRange {
  type Request = lsp::SemanticTokensRangeRequest;

  fn capabilities(_client: &Client, _capabilities: &mut lsp::ServerCapabilities) {
    // Advertised by `SemanticTokensFull`, which owns the legend.
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::SemanticTokensRangeParams,
  ) -> Result<Option<lsp::SemanticTokens>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(&snapshot, document) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let range = lines.text_range(params.range)?;
    Ok(Some(tokens(&analysis, &lines, range, snapshot.client)))
  }
}

fn tokens(
  analysis: &Analysis,
  lines: &Lines,
  range: TextRange,
  client: Client,
) -> lsp::SemanticTokens {
  let mut token = analysis
    .parsed
    .token_at_offset(range.start())
    .right_biased();
  // Columns are counted from the first token on, so a range late in the
  // file costs one line lookup, not a scan of everything before it.
  let first = token.map_or_else(|| range.start(), |token| token.range().start());
  let position = lines.position(first);
  let mut classifier = Classifier::new(analysis, first);
  let mut encoder = Encoder {
    text:      analysis.text(),
    encoding:  client.encoding,
    multiline: client.multiline_tokens,
    offset:    first.as_usize(),
    line:      position.line,
    column:    position.character,
    previous:  (0, 0),
    data:      Vec::new(),
  };
  while let Some(current) = token {
    if current.range().start() >= range.end() && !range.is_empty() {
      break;
    }
    for (piece, kind, modifiers) in classifier.classify(current) {
      encoder.push(piece, kind, modifiers);
    }
    if range.is_empty() {
      break;
    }
    token = current.next_token();
  }
  lsp::SemanticTokens {
    result_id: None,
    data:      encoder.data,
  }
}

/// Classifies tokens in source order, walking the scope tables with them.
struct Classifier<'a> {
  analysis:  &'a Analysis,
  reference: usize,
  site:      usize,
}

impl<'a> Classifier<'a> {
  fn new(analysis: &'a Analysis, start: TextSize) -> Self {
    let map = &analysis.map;
    Self {
      analysis,
      reference: map
        .references()
        .partition_point(|reference| reference.range.start() < start),
      site: map
        .sites_by_range()
        .partition_point(|(range, _)| range.start() < start),
    }
  }

  fn reference(&mut self, range: TextRange) -> Option<&'a Resolution> {
    let references = self.analysis.map.references();
    while references
      .get(self.reference)
      .is_some_and(|reference| reference.range.start() < range.start())
    {
      self.reference += 1;
    }
    references
      .get(self.reference)
      .filter(|reference| reference.range == range)
      .map(|reference| &reference.resolution)
  }

  fn site(&mut self, range: TextRange) -> Option<DefinitionId> {
    let sites = self.analysis.map.sites_by_range();
    while sites
      .get(self.site)
      .is_some_and(|(site, _)| site.start() < range.start())
    {
      self.site += 1;
    }
    sites
      .get(self.site)
      .filter(|(site, _)| *site == range)
      .map(|(_, definition)| *definition)
  }

  fn definition(&self, definition: DefinitionId) -> u32 {
    match self.analysis.map.definition(definition).kind {
      DefinitionKind::LambdaParameter
      | DefinitionKind::LambdaAlias
      | DefinitionKind::NamedParameter => PARAMETER,
      _ if self.analysis.definition_is_function(definition) => FUNCTION,
      DefinitionKind::Rec => PROPERTY,
      DefinitionKind::Let | DefinitionKind::LegacyLet => VARIABLE,
    }
  }

  fn classify(&mut self, token: TokenNode<'_, '_>) -> Vec<(TextRange, u32, u32)> {
    let range = token.range();
    let single = |kind: u32, modifiers: u32| vec![(range, kind, modifiers)];
    match token.kind() {
      SyntaxKind::LineComment | SyntaxKind::BlockComment | SyntaxKind::DocComment => {
        single(COMMENT, 0)
      },
      SyntaxKind::IfKeyword
      | SyntaxKind::ThenKeyword
      | SyntaxKind::ElseKeyword
      | SyntaxKind::AssertKeyword
      | SyntaxKind::WithKeyword
      | SyntaxKind::LetKeyword
      | SyntaxKind::InKeyword
      | SyntaxKind::RecKeyword
      | SyntaxKind::InheritKeyword => single(KEYWORD, 0),
      SyntaxKind::OrKeyword if token.parent().kind() != SyntaxKind::AttributePath => {
        single(KEYWORD, 0)
      },
      SyntaxKind::Integer | SyntaxKind::Float => single(NUMBER, 0),
      SyntaxKind::Path | SyntaxKind::PathFragment | SyntaxKind::SearchPath => single(PATH, 0),
      SyntaxKind::Uri | SyntaxKind::Quote | SyntaxKind::IndentedQuote => single(STRING, 0),
      SyntaxKind::StringFragment => fragment(token),
      SyntaxKind::InterpolationStart => single(PUNCTUATION, INTERPOLATION),
      SyntaxKind::RightBrace if token.parent().kind() == SyntaxKind::Interpolation => {
        single(PUNCTUATION, INTERPOLATION)
      },
      SyntaxKind::Equal
      | SyntaxKind::NotEqual
      | SyntaxKind::Less
      | SyntaxKind::Greater
      | SyntaxKind::LessEqual
      | SyntaxKind::GreaterEqual
      | SyntaxKind::Plus
      | SyntaxKind::Minus
      | SyntaxKind::Star
      | SyntaxKind::Slash
      | SyntaxKind::Bang
      | SyntaxKind::And
      | SyntaxKind::Or
      | SyntaxKind::Implication
      | SyntaxKind::Update
      | SyntaxKind::Concatenate
      | SyntaxKind::Question
      | SyntaxKind::PipeFrom
      | SyntaxKind::PipeInto => single(OPERATOR, 0),
      SyntaxKind::Identifier | SyntaxKind::OrKeyword => {
        let (kind, modifiers) = self.name(token);
        single(kind, modifiers)
      },
      _ => Vec::new(),
    }
  }

  fn name(&mut self, token: TokenNode<'_, '_>) -> (u32, u32) {
    let range = token.range();
    let parent = token.parent().kind();
    if parent == SyntaxKind::Literal {
      return match self.reference(range) {
        Some(Resolution::Definition(definition)) => (self.definition(*definition), 0),
        Some(Resolution::Global) => (VARIABLE, DEFAULT_LIBRARY),
        Some(Resolution::With(_)) => (PROPERTY, WITH_ATTRIBUTE),
        Some(Resolution::Unresolved) | None => (VARIABLE, UNRESOLVED),
      };
    }
    if let Some(definition) = self.site(range) {
      return (self.definition(definition), DECLARATION);
    }
    match parent {
      SyntaxKind::Parameter | SyntaxKind::Lambda => (PARAMETER, DECLARATION),
      SyntaxKind::Inherit => (PROPERTY, DECLARATION),
      SyntaxKind::AttributePath => {
        let key = token
          .parent()
          .parent()
          .is_some_and(|path| path.kind() == SyntaxKind::Binding);
        (PROPERTY, if key { DECLARATION } else { 0 })
      },
      _ => (VARIABLE, 0),
    }
  }
}

/// Splits a string fragment into text and escape sequences.
fn fragment(token: TokenNode<'_, '_>) -> Vec<(TextRange, u32, u32)> {
  let indented = token
    .parent()
    .children()
    .filter_map(Element::as_token)
    .find(|first| !first.kind().is_trivia())
    .is_some_and(|first| first.kind() == SyntaxKind::IndentedQuote);
  let text = token.text();
  let start = token.range().start().as_usize();
  let bytes = text.as_bytes();
  let mut pieces = Vec::new();
  let mut plain = 0;
  let mut index = 0;
  while index < bytes.len() {
    let length = if indented {
      match bytes.get(index..index + 3) {
        Some([b'\'', b'\'', b'$' | b'\'']) => 3,
        Some([b'\'', b'\'', b'\\']) => 3 + char_length(text, index + 3),
        _ => 0,
      }
    } else if bytes[index] == b'\\' {
      1 + char_length(text, index + 1)
    } else {
      0
    };
    if length == 0 {
      index += 1;
      continue;
    }
    let end = (index + length).min(bytes.len());
    if plain < index {
      pieces.push((span(start + plain, start + index), STRING, 0));
    }
    pieces.push((span(start + index, start + end), ESCAPE, 0));
    plain = end;
    index = end;
  }
  if plain < bytes.len() {
    pieces.push((span(start + plain, start + bytes.len()), STRING, 0));
  }
  pieces
}

fn char_length(text: &str, index: usize) -> usize {
  text
    .get(index..)
    .and_then(|rest| rest.chars().next())
    .map_or(0, char::len_utf8)
}

fn span(start: usize, end: usize) -> TextRange {
  TextRange::new(
    crate::convert::text_size(start),
    crate::convert::text_size(end),
  )
}

/// Encodes tokens relative to each other, counting columns as it goes.
struct Encoder<'a> {
  text:      &'a str,
  encoding:  PositionEncoding,
  multiline: bool,
  /// The byte offset `line` and `column` describe.
  offset:    usize,
  line:      u32,
  column:    u32,
  previous:  (u32, u32),
  data:      Vec<lsp::SemanticToken>,
}

impl Encoder<'_> {
  fn width(&self, text: &str) -> u32 {
    let units = match self.encoding {
      PositionEncoding::Utf8 => text.len(),
      PositionEncoding::Utf16 => text.chars().map(char::len_utf16).sum(),
      PositionEncoding::Utf32 => text.chars().count(),
    };
    u32::try_from(units).unwrap_or(u32::MAX)
  }

  fn advance(&mut self, offset: usize) {
    let Some(skipped) = self.text.get(self.offset..offset) else {
      return;
    };
    match skipped.rfind('\n') {
      Some(last) => {
        let lines = skipped.bytes().filter(|byte| *byte == b'\n').count();
        self.line += u32::try_from(lines).unwrap_or(u32::MAX);
        self.column = self.width(&skipped[last + 1..]);
      },
      None => self.column += self.width(skipped),
    }
    self.offset = offset;
  }

  fn push(&mut self, range: TextRange, kind: u32, modifiers: u32) {
    let (start, end) = (range.start().as_usize(), range.end().as_usize());
    if start < self.offset || start >= end {
      return;
    }
    let Some(text) = self.text.get(start..end) else {
      return;
    };
    if self.multiline || !text.contains('\n') {
      self.advance(start);
      let length = self.width(text);
      self.emit(length, kind, modifiers);
      return;
    }
    let mut piece_start = start;
    for line in text.split_inclusive('\n') {
      let content = line.trim_end_matches(['\n', '\r']);
      if !content.is_empty() {
        self.advance(piece_start);
        let length = self.width(content);
        self.emit(length, kind, modifiers);
      }
      piece_start += line.len();
    }
  }

  fn emit(&mut self, length: u32, kind: u32, modifiers: u32) {
    let (line, column) = self.previous;
    let delta_line = self.line - line;
    let delta_start = if delta_line == 0 {
      self.column - column
    } else {
      self.column
    };
    self.data.push(lsp::SemanticToken {
      delta_line,
      delta_start,
      length,
      token_type: kind,
      token_modifiers_bitset: modifiers,
    });
    self.previous = (self.line, self.column);
  }
}
