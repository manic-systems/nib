//! Each case in `tests/fixtures/lsp/<feature>.txt` is a workspace.
//! A marker targets the nearest preceding line that is not itself a marker.
//!
//! ```nix
//! let value = 1; in value
//! #   ^^^^^ rename amount
//! ```
//!
//! Align carets by Unicode scalar value. Here `^^^^^` covers `value`.
//! The first word names the request. The remaining text is its argument.
//! Several markers can share a target. The `#` prevents marking column one.
//! Keep markers outside multiline strings. They stay in the source so
//! snapshot line numbers match the fixture.
//!
//! Position requests use the first caret. A single caret may sit just past
//! the last character. For `code-action`, one caret places a cursor, more
//! select a range, and the argument limits the requested action kinds.
//!
//! Only marked files open in the client. The server loads other files from
//! disk. Use `lsp.toml` for [`CaseOptions`] and `eval.toml` for recorded
//! [evaluation answers](crate::evaluated). `user.toml` is the user's own
//! configuration. Both position encodings must produce the same snapshot in
//! character columns.

use std::{
  collections::BTreeMap,
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
};

use gen_lsp_types as lsp;
use lsp_server::ResponseError;
use nib_analysis::{LineIndex, nixon::TextSize, resolve::normalise};
use nib_config::{FormatCommand, Layers};
use nib_eval::{Discovery, InputSource, LookupEntry, NixUse, TackPins};
use nib_lsp::{
  BuiltinsSource,
  EvaluationSource,
  GivenBuiltins,
  InputsSource,
  Lines,
  ServerOptions,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
  Case,
  Options,
  Rendered,
  Skip,
  diff,
  error_chain,
  lsp::{
    ClientOptions,
    TestClient,
    action_edits,
    apply_edits,
    at,
    show_error,
    show_position,
    show_range,
  },
  read_sources,
  relative_path,
};

/// Position encodings required to agree on every snapshot.
pub const ENCODINGS: [lsp::PositionEncodingKind; 2] = [
  lsp::PositionEncodingKind::UTF8,
  lsp::PositionEncodingKind::UTF16,
];

/// A request and its target in the original source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
  /// The file, relative to the case directory.
  pub file:     String,
  /// The zero-based line the marker points at.
  pub line:     u32,
  /// Byte offset from the start of the file to the first marked character.
  pub start:    TextSize,
  /// Exclusive byte offset in the file. An end-of-line cursor has `end ==
  /// start`.
  pub end:      TextSize,
  /// The request name, such as `hover`.
  pub name:     String,
  /// Trimmed text after the request name, or `None` if empty.
  pub argument: Option<String>,
}

/// Rejects markers without a target line or with carets beyond its bounds.
pub fn markers(file: &str, text: &str) -> Result<Vec<Marker>, String> {
  let index = LineIndex::new(text);
  let mut found = Vec::new();
  let mut target: Option<u32> = None;
  for line in 0..index.line_count() {
    let Some(range) = index.line_range(line) else {
      continue;
    };
    let content = &text[range.start().as_usize()..range.end().as_usize()];
    let Some((column, width, name, argument)) = parse_marker(content) else {
      target = Some(line);
      continue;
    };
    let location = format!("{file}:{}", line + 1);
    let target_line = target.ok_or_else(|| format!("{location}: marker without a line above"))?;
    let target_range = index
      .line_range(target_line)
      .ok_or_else(|| format!("{location}: missing target line"))?;
    let target_text = &text[target_range.start().as_usize()..target_range.end().as_usize()];
    let byte = |characters: usize| {
      target_text
        .char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(target_text.len()))
        .nth(characters)
    };
    // Completion often needs a cursor at the end of a line.
    let at_end = width == 1 && column == target_text.chars().count();
    let end = byte(column + width).or_else(|| at_end.then_some(target_text.len()));
    let (Some(start), Some(end)) = (byte(column), end) else {
      return Err(format!(
        "{location}: the carets reach past the end of line {}",
        target_line + 1
      ));
    };
    let base = target_range.start().as_usize();
    found.push(Marker {
      file: file.to_owned(),
      line: target_line,
      start: nib_lsp::convert::text_size(base + start),
      end: nib_lsp::convert::text_size(base + end),
      name,
      argument,
    });
  }
  Ok(found)
}

/// Returns the character column, width, request name and optional argument.
pub(crate) fn parse_marker(line: &str) -> Option<(usize, usize, String, Option<String>)> {
  let comment = line.trim_start();
  let after_hash = comment.strip_prefix('#')?;
  let carets = after_hash.trim_start();
  let width = carets
    .chars()
    .take_while(|character| *character == '^')
    .count();
  if width == 0 {
    return None;
  }
  let rest = &carets[width..];
  if !rest.starts_with(char::is_whitespace) {
    return None;
  }
  let rest = rest.trim();
  let (name, argument) = rest
    .split_once(char::is_whitespace)
    .map_or((rest, ""), |(name, argument)| (name, argument.trim()));
  if name.is_empty() {
    return None;
  }
  let column = line.chars().count() - carets.chars().count();
  Some((
    column,
    width,
    name.to_owned(),
    (!argument.is_empty()).then(|| argument.to_owned()),
  ))
}

/// Renders the response to one marker.
pub type Runner = fn(&mut Context<'_>, &Marker) -> Result<String, Failure>;

/// Server errors appear in snapshots. Fixture errors, such as invalid edits,
/// fail the case.
#[derive(Debug)]
pub enum Failure {
  Server(ResponseError),
  Case(String),
}

impl From<ResponseError> for Failure {
  fn from(error: ResponseError) -> Self {
    Self::Server(error)
  }
}

impl From<String> for Failure {
  fn from(failure: String) -> Self {
    Self::Case(failure)
  }
}

/// Client and sources for a marker request.
pub struct Context<'a> {
  /// The client, connected to a server with the case open.
  pub client:  &'a mut TestClient,
  /// The URI of the marker's file.
  pub uri:     lsp::Uri,
  /// The file's text and lines in the client's encoding.
  pub lines:   Lines,
  /// Normalised case directory, rendered as `$CASE` in snapshots.
  pub dir:     PathBuf,
  /// Every `.nix` file of the case with its text.
  pub sources: &'a [(PathBuf, String)],
}

impl Context<'_> {
  /// Returns the marker's range in protocol positions.
  #[must_use]
  pub fn range(&self, marker: &Marker) -> lsp::Range {
    lsp::Range {
      start: self.lines.position(marker.start),
      end:   self.lines.position(marker.end),
    }
  }

  /// Returns the parameters of a request at the marker's position.
  #[must_use]
  pub fn at(&self, marker: &Marker) -> Value {
    at(&self.uri, self.lines.position(marker.start))
  }

  /// Returns the parameters of a request about the marker's file.
  #[must_use]
  pub fn document(&self) -> Value {
    json!({ "textDocument": { "uri": self.uri } })
  }

  /// Returns the text of `range` in the marker's file.
  #[must_use]
  pub fn text(&self, range: lsp::Range) -> Option<&str> {
    let range = self.lines.text_range(range).ok()?;
    self
      .lines
      .text()
      .get(range.start().as_usize()..range.end().as_usize())
  }

  /// Applies protocol edits to `text` in the client's encoding.
  pub fn apply(&self, text: &str, edits: &[lsp::TextEdit]) -> Result<String, String> {
    apply_edits(text, edits, self.client.encoding)
  }
}

/// Looks up a request by marker name.
#[must_use]
pub fn runner(name: &str) -> Option<Runner> {
  match name {
    "code-action" => Some(code_action),
    "completion" => Some(completion),
    "format" => Some(format),
    "hover" => Some(hover),
    "signature-help" => Some(signature_help),
    name => crate::navigation::runner(name),
  }
}

fn code_action(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let range = if is_cursor(context.lines.text(), marker) {
    let position = context.lines.position(marker.start);
    lsp::Range {
      start: position,
      end:   position,
    }
  } else {
    context.range(marker)
  };
  let only = marker.argument.as_ref().map(|kinds| {
    kinds
      .split_whitespace()
      .map(|kind| lsp::CodeActionKind::from(kind.to_owned()))
      .collect::<Vec<_>>()
  });
  let actions = context
    .client
    .code_actions(&context.uri, range, only.as_deref())?;
  let mut output = String::new();
  if actions.is_empty() {
    output.push_str("no actions\n");
  }
  for mut action in actions {
    let kind = action.kind.as_ref().map_or("", lsp::CodeActionKind::as_str);
    let preferred = if action.is_preferred == Some(true) {
      " (preferred)"
    } else {
      ""
    };
    let _ = writeln!(output, "- {} [{kind}]{preferred}", action.title);
    let case = context.dir.to_string_lossy().into_owned();
    if let Some(command) = &mut action.command {
      // JSON object order is immaterial to LSP commands.
      for argument in command.arguments.iter_mut().flatten() {
        argument.sort_all_objects();
      }
      let mut arguments = serde_json::to_string(&command.arguments).unwrap_or_default();
      // The document's URI may spell the case directory unnormalised.
      if let Some(path) = nib_lsp::convert::uri_to_path(&context.uri) {
        let normalised = nib_lsp::convert::path_to_uri(&normalise(&path));
        arguments = arguments.replace(context.uri.0.as_str(), normalised.0.as_str());
      }
      let arguments = arguments.replace(&case, "$CASE");
      let _ = writeln!(output, "  runs {} {arguments}", command.command);
    }
    let changes = action
      .edit
      .as_ref()
      .and_then(|edit| edit.document_changes.as_deref())
      .unwrap_or_default();
    for change in changes {
      if let lsp::DocumentChange::CreateFile(create) = change {
        let _ = writeln!(output, "  creates {}", create.uri.0.replace(&case, "$CASE"));
      }
    }
    let edited = show_edits(&mut output, context, &action_edits(&action, &context.uri))?;
    if kind.starts_with("refactor") {
      check_refactoring(context, &action.title, &edited)?;
    }
  }
  Ok(output)
}

/// Title fragment exempting override-sensitive refactorings from evaluation
/// checks.
pub const CHANGES_OVERRIDES: &str = "overrides see final values";

// Every refactoring must parse. Only marked, value-preserving edits also run
// through Nix.
fn check_refactoring(context: &Context<'_>, title: &str, edited: &str) -> Result<(), String> {
  let parsed = nib_analysis::Parsed::new(std::sync::Arc::from(edited), false);
  if !parsed.document().is_valid() {
    return Err(format!(
      "`{title}` gives text that does not parse:\n{edited}"
    ));
  }
  if !Options::from_env().eval
    || !context.lines.text().starts_with(crate::EVAL_MARKER)
    || title.contains(CHANGES_OVERRIDES)
  {
    return Ok(());
  }
  let path = nib_lsp::convert::uri_to_path(&context.uri)
    .map(|path| normalise(&path))
    .ok_or_else(|| format!("{} is not a file", context.uri.0))?;
  crate::check_eval(&context.dir, context.sources, &path, edited)
    .map_err(|failure| format!("`{title}` {failure}"))
}

fn format(context: &mut Context<'_>, _marker: &Marker) -> Result<String, Failure> {
  let mut params = context.document();
  params["options"] = json!({ "tabSize": 2, "insertSpaces": true });
  let edits = context
    .client
    .request_json::<lsp::DocumentFormattingRequest>(params)?
    .unwrap_or_default();
  let mut output = String::new();
  if edits.is_empty() {
    output.push_str("no edits\n");
  }
  for edit in &edits {
    let _ = writeln!(
      output,
      "edit {}: {:?}",
      show_range(&context.lines, edit.range),
      edit.new_text
    );
  }
  show_edits(&mut output, context, &edits)?;
  Ok(output)
}

fn completion(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let position = context.lines.position(marker.start);
  let mut items = context.client.completion(&context.uri, position)?;
  items.sort_by(|left, right| {
    let key =
      |item: &lsp::CompletionItem| item.sort_text.clone().unwrap_or_else(|| item.label.clone());
    key(left).cmp(&key(right))
  });
  let mut output = String::new();
  if items.is_empty() {
    output.push_str("no items\n");
  }
  let mut last_range = None;
  for item in &items {
    let Some(lsp::CompletionItemTextEdit::TextEdit(edit)) = &item.text_edit else {
      return Err(format!("`{}` has no text edit", item.label).into());
    };
    if last_range != Some(edit.range) {
      let _ = writeln!(output, "replace {}", show_range(&context.lines, edit.range));
      last_range = Some(edit.range);
    }
    let kind = item
      .kind
      .map_or_else(String::new, |kind| format!(" [{kind:?}]"));
    let detail = item
      .detail
      .as_ref()
      .map_or_else(String::new, |detail| format!(" {detail}"));
    let snippet = if item.insert_text_format == Some(lsp::InsertTextFormat::Snippet) {
      " (snippet)"
    } else {
      ""
    };
    let _ = writeln!(output, "- {}{kind}{detail}{snippet}", item.label);
    if let Some(filter) = &item.filter_text {
      let _ = writeln!(output, "    filter: {filter}");
    }
    let edited = context.apply(context.lines.text(), std::slice::from_ref(edit))?;
    let line = edited.lines().nth(marker.line as usize).unwrap_or_default();
    let _ = writeln!(output, "    => {line}");
    if let Some(documentation) = &item.documentation {
      let (format, value) = documentation_text(documentation);
      let first = value.lines().next().unwrap_or_default();
      let more = if value.lines().nth(1).is_some() {
        " …"
      } else {
        ""
      };
      let _ = writeln!(output, "    doc ({format}): {first}{more}");
    }
  }
  Ok(output)
}

fn hover(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let position = context.lines.position(marker.start);
  let Some(hover) = context.client.hover(&context.uri, position)? else {
    return Ok("no hover\n".to_owned());
  };
  let range = hover.range.map_or_else(
    || "no range".to_owned(),
    |range| show_range(&context.lines, range),
  );
  let (format, value) = match &hover.contents {
    lsp::Contents::MarkupContent(markup) => (markup.kind.as_str().to_owned(), markup.value.clone()),
    other => ("marked".to_owned(), format!("{other:?}")),
  };
  let mut output = format!("range {range} ({format})\n");
  let value = value.replace(&*context.dir.to_string_lossy(), "$CASE");
  for line in value.lines() {
    if line.is_empty() {
      output.push_str("  |\n");
    } else {
      let _ = writeln!(output, "  | {line}");
    }
  }
  Ok(output)
}

fn signature_help(context: &mut Context<'_>, marker: &Marker) -> Result<String, Failure> {
  let position = context.lines.position(marker.start);
  let Some(help) = context.client.signature_help(&context.uri, position)? else {
    return Ok("no signature\n".to_owned());
  };
  let mut output = String::new();
  for signature in &help.signatures {
    let active = match signature.active_parameter {
      Some(lsp::ActiveParameter::Int(active)) => Some(active),
      _ => None,
    };
    let _ = writeln!(output, "{}", signature.label);
    for (index, parameter) in signature.parameters.iter().flatten().enumerate() {
      let label = match &parameter.label {
        lsp::ParameterInformationLabel::String(label) => label.clone(),
        lsp::ParameterInformationLabel::Tuple((start, end)) => {
          format!("{start}..{end}")
        },
      };
      let marker = if u32::try_from(index).ok() == active {
        ">"
      } else {
        "-"
      };
      let _ = write!(output, "  {marker} {label}");
      if let Some(doc) = &parameter.documentation {
        let _ = write!(output, ": {}", documentation_text(doc).1.replace('\n', " "));
      }
      output.push('\n');
    }
    if let Some(doc) = &signature.documentation {
      for line in documentation_text(doc).1.lines().take(3) {
        let _ = writeln!(output, "  | {line}");
      }
    }
  }
  Ok(output)
}

fn documentation_text(documentation: &lsp::Documentation) -> (&str, &str) {
  match documentation {
    lsp::Documentation::String(value) => ("plain", value),
    lsp::Documentation::MarkupContent(markup) => (markup.kind.as_str(), &markup.value),
  }
}

fn show_edits(
  output: &mut String,
  context: &Context<'_>,
  edits: &[lsp::TextEdit],
) -> Result<String, String> {
  let before = context.lines.text();
  let after = context.apply(before, edits)?;
  if let Some(edit) = nib_lsp::convert::minimal_edit(before, &after) {
    let removed = &before[edit.range.start().as_usize()..edit.range.end().as_usize()];
    for line in removed.lines() {
      let _ = writeln!(output, "  -{line}");
    }
    for line in edit.replacement.lines() {
      let _ = writeln!(output, "  +{line}");
    }
  }
  Ok(after)
}

/// Requires identical snapshots across encodings. A missing formatter leaves
/// the case pending.
pub fn render_case(case: &Case) -> Result<Rendered, Skip> {
  if let Some(missing) = missing_program(&case.dir) {
    return Err(Skip::Pending(format!("`{missing}` is not installed")));
  }
  let mut rendered: Option<String> = None;
  for encoding in ENCODINGS {
    let label = String::from(encoding.clone());
    let snapshot =
      render(case, encoding).map_err(|failure| Skip::Broken(format!("{label}: {failure}")))?;
    match &rendered {
      Some(first) if *first != snapshot => {
        return Err(Skip::Broken(format!(
          "{label} renders differently\n{}",
          diff(first, &snapshot)
        )));
      },
      Some(_) => {},
      None => rendered = Some(snapshot),
    }
  }
  Ok(Rendered {
    snapshot:   rendered.unwrap_or_default(),
    violations: Vec::new(),
  })
}

/// Renders a case offering only `encoding` to the server.
pub fn render(case: &Case, encoding: lsp::PositionEncodingKind) -> Result<String, String> {
  let sources = read_sources(&case.dir)?;
  if sources.is_empty() {
    return Err("the case has no .nix files".to_owned());
  }
  let options = CaseOptions::load(&case.dir)?;
  let defaults = ClientOptions::default();
  let builtins = match &options.builtins {
    Some(name) => {
      BuiltinsSource::Given(GivenBuiltins::detected(crate::recorded::recorded_builtins(
        name,
      )?))
    },
    None => defaults.server.builtins.clone(),
  };
  let given_inputs =
    options.nixpkgs.is_some() || !options.inputs.is_empty() || options.tack.is_some();
  let mut discovery = match &options.nixpkgs {
    Some(dir) => Some(nixpkgs_only(&case.dir.join(dir))),
    None if !options.inputs.is_empty() || options.tack.is_some() => {
      Some(flake_inputs(&case.dir, &options.inputs))
    },
    None => None,
  };
  if let (Some(discovery), Some(tack)) = (&mut discovery, &options.tack) {
    discovery.tack = Some(tack.resolve(&case.dir));
  }
  let inputs = discovery.map_or_else(
    || defaults.server.inputs.clone(),
    |discovery| InputsSource::Given(Box::new(discovery)),
  );
  let mut client = TestClient::start(&ClientOptions {
    encodings: vec![encoding],
    folders: vec![case.dir.clone()],
    snippets: options.snippets.unwrap_or(defaults.snippets),
    markdown: options.markdown.unwrap_or(defaults.markdown),
    server: ServerOptions {
      builtins,
      evaluation: crate::evaluated::load(&case.dir)?
        .map_or(EvaluationSource::Off, EvaluationSource::Given),
      inputs,
      user_config: vec![case.dir.join(USER_CONFIG)],
      clock: options
        .clock
        .map(|seconds| std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds)),
      ..defaults.server.clone()
    },
    ..defaults
  })?;
  if given_inputs {
    client.wait_for_inputs()?;
  }
  if options.builtins.is_some() {
    // Recorded builtins arrive asynchronously after the handshake.
    client.wait_for_builtins()?;
  }
  let mut opened = Vec::new();
  for (path, text) in &sources {
    let relative = relative_path(&case.dir, path);
    let found = markers(&relative, text)?;
    if !found.is_empty() {
      opened.push((relative, text, found, client.open(path)?));
    }
  }
  let mut output = String::new();
  for (relative, text, found, uri) in opened {
    for marker in found {
      let run = runner(&marker.name)
        .ok_or_else(|| format!("{relative}: unknown request `{}`", marker.name))?;
      let mut context = Context {
        lines:   client.lines(text),
        uri:     uri.clone(),
        client:  &mut client,
        dir:     normalise(&case.dir),
        sources: &sources,
      };
      let location =
        if marker.start == marker.end || marker.name == "code-action" && is_cursor(text, &marker) {
          show_position(&context.lines, context.lines.position(marker.start))
        } else {
          show_range(&context.lines, context.range(&marker))
        };
      let _ = write!(output, "-- {relative}:{location} {}", marker.name);
      if let Some(argument) = &marker.argument {
        let _ = write!(output, " {argument}");
      }
      output.push('\n');
      match run(&mut context, &marker) {
        Ok(rendered) => output.push_str(&rendered),
        Err(Failure::Server(error)) => output.push_str(&show_error(&error)),
        Err(Failure::Case(failure)) => return Err(failure),
      }
      output.push('\n');
    }
  }
  client.shutdown()?;
  if output.is_empty() {
    return Err("the case has no markers".to_owned());
  }
  Ok(output)
}

/// Per-case client and server settings.
pub const CASE_OPTIONS: &str = "lsp.toml";

/// Stands in for the user's configuration files.
pub const USER_CONFIG: &str = "user.toml";

fn nixpkgs_only(dir: &Path) -> Discovery {
  Discovery {
    flake:       None,
    source:      InputSource::NixPath,
    inputs:      BTreeMap::new(),
    nested:      BTreeMap::new(),
    tack:        None,
    lookup_path: vec![LookupEntry {
      prefix: "nixpkgs".to_owned(),
      path:   normalise(dir),
    }],
    unresolved:  Vec::new(),
    warnings:    Vec::new(),
    nix:         NixUse::Disabled,
  }
}

/// Maps each flake input to a directory relative to `dir` and a lookup path
/// prefix.
#[must_use]
pub fn flake_inputs(dir: &Path, inputs: &BTreeMap<String, PathBuf>) -> Discovery {
  let inputs = inputs
    .iter()
    .map(|(name, path)| (name.clone(), normalise(&dir.join(path))))
    .collect::<BTreeMap<_, _>>();
  Discovery {
    flake: None,
    source: InputSource::Flake,
    lookup_path: inputs
      .iter()
      .map(|(name, path)| {
        LookupEntry {
          prefix: name.clone(),
          path:   path.clone(),
        }
      })
      .collect(),
    inputs,
    ..nixpkgs_only(dir)
  }
}

/// Client and server overrides from `lsp.toml`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct CaseOptions {
  /// Builtins recording under `crates/nib-eval/tests/fixtures/`.
  pub builtins: Option<String>,
  /// Snippet support, enabled by default.
  pub snippets: Option<bool>,
  /// Markdown support, enabled by default.
  pub markdown: Option<bool>,
  /// Fixed Unix time in seconds. Omit to use the system clock.
  pub clock:    Option<u64>,
  /// Case-relative directory for `<nixpkgs>`.
  pub nixpkgs:  Option<PathBuf>,
  /// Flake input names mapped to case-relative directories.
  pub inputs:   BTreeMap<String, PathBuf>,
  /// Discovered tack project.
  pub tack:     Option<TackOptions>,
}

/// Tack project paths relative to the case.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct TackOptions {
  /// The tack directory.
  pub dir:  PathBuf,
  /// The pins, by name.
  pub pins: BTreeMap<String, PathBuf>,
}

impl TackOptions {
  pub(crate) fn resolve(&self, root: &Path) -> TackPins {
    TackPins {
      dir:  normalise(&root.join(&self.dir)),
      pins: self
        .pins
        .iter()
        .map(|(name, path)| (name.clone(), normalise(&root.join(path))))
        .collect(),
    }
  }
}

impl CaseOptions {
  /// Loads `lsp.toml` or uses defaults if absent.
  pub fn load(dir: &Path) -> Result<Self, String> {
    let path = dir.join(CASE_OPTIONS);
    match fs::read_to_string(&path) {
      Ok(text) => toml::from_str(&text).map_err(|error| format!("{}: {error}", path.display())),
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
      Err(error) => Err(format!("{}: {error}", path.display())),
    }
  }
}

fn missing_program(dir: &Path) -> Option<String> {
  let user = [dir.join(USER_CONFIG)];
  let config = match Layers::user(&user).and_then(|layers| layers.finish()) {
    Ok(config) => config,
    Err(error) => {
      return Some(format!("a valid {USER_CONFIG} ({})", error_chain(&error)));
    },
  };
  let Some(FormatCommand::Argv(argv)) = config.format.command else {
    return None;
  };
  let program = argv.first()?;
  let path = std::env::var_os("PATH").unwrap_or_default();
  let found = std::env::split_paths(&path).any(|dir| dir.join(program).is_file());
  (!found).then(|| program.clone())
}

fn is_cursor(text: &str, marker: &Marker) -> bool {
  text
    .get(marker.start.as_usize()..marker.end.as_usize())
    .is_some_and(|selected| selected.chars().count() <= 1)
}
