//! Register cursor actions with their commands in `CURSOR_ACTIONS` so
//! the server can both offer and execute them.

pub(crate) mod create_file;
pub(crate) mod fetch_input;
pub(crate) mod fill_hash;
mod package;
mod phases;
mod providers;
use std::collections::{HashMap, HashSet};

use gen_lsp_types as lsp;
use nib_analysis::{
  Database,
  Db as _,
  LineIndex,
  Parsed,
  PositionEncoding,
  callee,
  nixon::{
    SyntaxKind,
    TextRange,
    TextSize,
    TokenAtOffset,
    ast::{AstNode as _, Binding},
  },
  packages,
  phase,
};
use nib_lint::{FixMode, FixSafety, fix_to_fixpoint, rule_meta};
pub(super) use providers::add_native_input;

use super::{command::Command, diagnostic::to_lsp, refactor::refactorings};
use crate::{Client, Document, Error, Handler, Lines, Snapshot, ide::cursor::Analysis};

/// Code action kind for applying all safe lint fixes in a document.
pub const FIX_ALL: lsp::CodeActionKind = lsp::CodeActionKind::new("source.fixAll.nib");

/// One analysis shared by all cursor actions on the same document.
pub(super) struct Cursor<'a> {
  snapshot:  &'a Snapshot,
  document:  &'a Document,
  analysis:  &'a Analysis,
  range:     TextRange,
  drv:       Option<callee::Derivation<'a>>,
  attribute: Option<std::borrow::Cow<'a, str>>,
}

impl Cursor<'_> {
  fn on_package_input(&self) -> bool {
    self.attribute.as_deref().is_some_and(|key| {
      matches!(key, "name" | "pname") || phase::inputs().any(|i| key == i.native || key == i.host)
    })
  }
}

fn quick_fix(command: lsp::Command) -> lsp::CodeAction {
  lsp::CodeAction {
    title: command.title.clone(),
    kind: Some(lsp::CodeActionKind::QuickFix),
    command: Some(command),
    ..Default::default()
  }
}

fn command(title: String, name: &str, arguments: Vec<serde_json::Value>) -> lsp::Command {
  lsp::Command {
    title,
    command: name.to_owned(),
    tooltip: None,
    arguments: Some(arguments),
  }
}

/// An action on what the cursor names, rather than on a diagnostic.
pub(crate) struct CursorAction {
  actions:     fn(&Cursor<'_>) -> Vec<lsp::CodeAction>,
  pub command: Option<(&'static str, Command)>,
}

pub(crate) const CURSOR_ACTIONS: &[CursorAction] = &[
  CursorAction {
    actions: providers::actions,
    command: Some((providers::COMMAND, providers::run)),
  },
  CursorAction {
    actions: phases::actions,
    command: Some((phases::COMMAND, phases::run)),
  },
  CursorAction {
    actions: package::actions,
    command: Some((package::COMMAND, package::run)),
  },
  CursorAction {
    actions: create_file::actions,
    command: None,
  },
  CursorAction {
    actions: fetch_input::actions,
    command: Some((fetch_input::COMMAND, fetch_input::run)),
  },
  CursorAction {
    actions: fill_hash::actions,
    command: Some((fill_hash::COMMAND, fill_hash::run)),
  },
];

/// The kinds of the refactorings, which no diagnostic asks for.
const REFACTORINGS: [lsp::CodeActionKind; 3] = [
  lsp::CodeActionKind::RefactorRewrite,
  lsp::CodeActionKind::RefactorExtract,
  lsp::CodeActionKind::RefactorInline,
];

pub(crate) struct CodeActions;

impl Handler for CodeActions {
  type Request = lsp::CodeActionRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.code_action_provider = Some(lsp::CodeActionProvider::CodeActionOptions(
      lsp::CodeActionOptions {
        code_action_kinds:          Some(vec![
          lsp::CodeActionKind::QuickFix,
          lsp::CodeActionKind::RefactorRewrite,
          lsp::CodeActionKind::RefactorExtract,
          lsp::CodeActionKind::RefactorInline,
          FIX_ALL,
        ]),
        documentation:              None,
        resolve_provider:           None,
        work_done_progress_options: lsp::WorkDoneProgressOptions::default(),
      },
    ));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::CodeActionParams,
  ) -> Result<Option<Vec<lsp::CodeActionResponse>>, Error> {
    let only = params.context.only.as_deref();
    let document = snapshot.document(&params.text_document.uri)?.clone();
    let lines = document.lines(snapshot.encoding());
    let range = lines.text_range(params.range)?;
    let diagnostics = snapshot.lint(&document);
    let analysis = Analysis::of(&snapshot, &document);

    let mut actions = Vec::new();
    if wanted(only, &lsp::CodeActionKind::QuickFix) {
      let mut suppressions = HashSet::new();
      for diagnostic in diagnostics
        .iter()
        .filter(|diagnostic| touches(diagnostic.range, range))
      {
        let converted = to_lsp(&document, &lines, diagnostic);
        fixes(
          &mut actions,
          &document,
          &lines,
          diagnostic,
          &converted,
          snapshot.db.settings().pipe_operators(&snapshot.db),
        );
        let suppressible = rule_meta(diagnostic.rule).is_some_and(|meta| !meta.is_syntax());
        if suppressible && let Some(analysis) = &analysis {
          suppress(
            &mut actions,
            &mut suppressions,
            &document,
            &lines,
            &analysis.parsed,
            diagnostic,
            &converted,
          );
        }
      }
      // Actions on what the cursor names rather than on diagnostics.
      if let Some(analysis) = &analysis {
        let drv = packages::returned(&snapshot.db, document.file, &analysis.parsed);
        let attribute = drv.and_then(|drv| {
          let binding = drv
            .attrs
            .syntax()
            .child_nodes()
            .filter_map(Binding::cast)
            .find(|b| b.syntax().range().contains_range(range))?;
          Some(callee::single_name(binding)?.0)
        });
        let cursor = Cursor {
          snapshot: &snapshot,
          document: &document,
          analysis,
          range,
          drv,
          attribute,
        };
        for action in CURSOR_ACTIONS {
          actions.extend((action.actions)(&cursor));
        }
      }
    }

    if REFACTORINGS.iter().any(|kind| wanted(only, kind))
      && let Some(analysis) = &analysis
    {
      let pipe_operators = snapshot.db.settings().pipe_operators(&snapshot.db);
      for refactoring in refactorings(&snapshot.db, document.file, analysis, range, pipe_operators)
      {
        if wanted(only, &refactoring.kind) {
          let edits = refactoring
            .edits
            .iter()
            .map(|edit| lines.edit(edit))
            .collect();
          actions.push(action(
            refactoring.title,
            refactoring.kind,
            &document,
            edits,
            None,
            None,
          ));
        }
      }
    }

    let fixable = diagnostics.iter().any(|diagnostic| {
      diagnostic
        .fixes
        .iter()
        .any(|fix| fix.safety == FixSafety::Safe)
    });
    if fixable && wanted(only, &FIX_ALL) {
      let sources = snapshot
        .db
        .files()
        .into_iter()
        .map(|file| (file.path(&snapshot.db).clone(), file.text(&snapshot.db)))
        .collect::<Vec<_>>();
      let mut db = Database::new();
      let settings = snapshot.db.settings();
      db.set_settings(
        settings.globals(&snapshot.db).clone(),
        settings.pipe_operators(&snapshot.db),
      );
      db.set_builtins(
        settings.builtins(&snapshot.db).clone(),
        settings.impure_builtins(&snapshot.db).clone(),
      );
      db.set_inputs(settings.inputs(&snapshot.db).clone());
      // The fixpoint runs in its own database, so the snapshot can go and
      // edits arriving meanwhile do not wait for it.
      drop(snapshot);
      let mut target = None;
      for (path, text) in sources {
        let file = db.set_file(path.clone(), text);
        if path == document.path {
          target = Some(file);
        }
      }
      if let Some(file) = target {
        let outcome = fix_to_fixpoint(&mut db, file, &document.config.lint, FixMode::Safe);
        if let Some(edit) = lines.minimal_edit(&outcome.text) {
          actions.push(action(
            "Apply all safe fixes".to_owned(),
            FIX_ALL,
            &document,
            vec![edit],
            None,
            None,
          ));
        }
      }
    }
    document.ensure_current()?;
    Ok(Some(
      actions
        .into_iter()
        .map(lsp::CodeActionResponse::CodeAction)
        .collect(),
    ))
  }
}

fn wanted(only: Option<&[lsp::CodeActionKind]>, kind: &lsp::CodeActionKind) -> bool {
  let Some(only) = only else {
    return true;
  };
  only.iter().any(|requested| {
    let (requested, kind) = (requested.as_str(), kind.as_str());
    kind == requested
      || kind
        .strip_prefix(requested)
        .is_some_and(|rest| rest.starts_with('.'))
  })
}

/// Returns whether two ranges overlap or touch, so a cursor at either end
/// of a diagnostic still offers its fixes.
fn touches(diagnostic: TextRange, requested: TextRange) -> bool {
  diagnostic.start() <= requested.end() && requested.start() <= diagnostic.end()
}

fn action(
  title: String,
  kind: lsp::CodeActionKind,
  document: &Document,
  edits: Vec<lsp::TextEdit>,
  diagnostic: Option<&lsp::Diagnostic>,
  is_preferred: Option<bool>,
) -> lsp::CodeAction {
  lsp::CodeAction {
    title,
    kind: Some(kind),
    diagnostics: diagnostic.map(|diagnostic| vec![diagnostic.clone()]),
    is_preferred,
    disabled: None,
    edit: Some(super::workspace_edit(HashMap::from([(
      document.uri.clone(),
      edits,
    )]))),
    command: None,
    data: None,
    tags: None,
  }
}

/// Prefer the first safe fix and label unsafe ones explicitly.
fn fixes(
  actions: &mut Vec<lsp::CodeAction>,
  document: &Document,
  lines: &Lines,
  diagnostic: &nib_lint::Diagnostic,
  converted: &lsp::Diagnostic,
  pipe_operators: bool,
) {
  let mut preferred = false;
  for fix in &diagnostic.fixes {
    if nib_lint::edit::checked(&document.text, &fix.edits, pipe_operators).is_none() {
      continue;
    }
    let (title, is_preferred) = match fix.safety {
      FixSafety::Safe => {
        let first = !preferred;
        preferred = true;
        (fix.title.clone(), first.then_some(true))
      },
      FixSafety::Unsafe => (format!("{} (unsafe)", fix.title), None),
    };
    let edits = fix.edits.iter().map(|edit| lines.edit(edit)).collect();
    actions.push(action(
      title,
      lsp::CodeActionKind::QuickFix,
      document,
      edits,
      Some(converted),
      is_preferred,
    ));
  }
}

/// Adds the actions suppressing `diagnostic` for its line and for the
/// file, once per rule and line.
fn suppress(
  actions: &mut Vec<lsp::CodeAction>,
  seen: &mut HashSet<(&'static str, Option<u32>)>,
  document: &Document,
  lines: &Lines,
  parsed: &Parsed,
  diagnostic: &nib_lint::Diagnostic,
  converted: &lsp::Diagnostic,
) {
  let rule = diagnostic.rule;
  let text = lines.text();
  let index = lines.index();
  let line = index
    .position(text, diagnostic.range.start(), PositionEncoding::Utf8)
    .line;
  if seen.insert((rule, Some(line)))
    && let Some(edit) = line_suppression(text, index, parsed, line, rule)
  {
    actions.push(action(
      format!("Suppress `{rule}` for this line"),
      lsp::CodeActionKind::QuickFix,
      document,
      vec![lines.edit(&edit)],
      Some(converted),
      None,
    ));
  }
  if seen.insert((rule, None)) {
    let edit = file_suppression(text, index, parsed, rule);
    actions.push(action(
      format!("Suppress `{rule}` for this file"),
      lsp::CodeActionKind::QuickFix,
      document,
      vec![lines.edit(&edit)],
      Some(converted),
      None,
    ));
  }
}

/// Returns the edit adding `rule` to an `ignore` comment alone on the line
/// above `line`, or inserting one there with the line's indentation.
///
/// Returns `None` when `line` starts inside a string or comment, where a
/// new line would change the text rather than add a comment.
fn line_suppression(
  text: &str,
  index: &LineIndex,
  parsed: &Parsed,
  line: u32,
  rule: &str,
) -> Option<nib_lint::TextEdit> {
  let range = index.line_range(line)?;
  if inside_literal(parsed, range.start()) {
    return None;
  }
  if let Some(above) = line
    .checked_sub(1)
    .and_then(|above| index.line_range(above))
    && let Some(edit) = extend_comment(text, parsed, above, "ignore", rule)
  {
    return Some(edit);
  }
  let content = &text[range.start().as_usize()..range.end().as_usize()];
  let indent = &content[..content.len() - content.trim_start().len()];
  Some(nib_lint::TextEdit::insert(
    range.start(),
    format!("{indent}# nib: ignore[{rule}]{}", line_ending(text)),
  ))
}

/// Returns the edit adding `rule` to an existing `ignore-file` comment, or
/// inserting one at the top of the file, after a `#!` line.
fn file_suppression(
  text: &str,
  index: &LineIndex,
  parsed: &Parsed,
  rule: &str,
) -> nib_lint::TextEdit {
  for line in 0..index.line_count() {
    if let Some(range) = index.line_range(line)
      && let Some(edit) = extend_comment(text, parsed, range, "ignore-file", rule)
    {
      return edit;
    }
  }
  let line = u32::from(text.starts_with("#!"));
  let offset = index
    .line_start(line)
    .unwrap_or_else(|| crate::convert::text_size(text.len()));
  let ending = line_ending(text);
  // A file without a line break after its `#!` line needs one first.
  let prefix = if line == 1 && index.line_count() == 1 {
    ending
  } else {
    ""
  };
  nib_lint::TextEdit::insert(
    offset,
    format!("{prefix}# nib: ignore-file[{rule}]{ending}"),
  )
}

/// Returns the edit adding `rule` to a `# nib: <directive>[...]` comment
/// that is alone on the line `range`.
fn extend_comment(
  text: &str,
  parsed: &Parsed,
  range: TextRange,
  directive: &str,
  rule: &str,
) -> Option<nib_lint::TextEdit> {
  let content = &text[range.start().as_usize()..range.end().as_usize()];
  let comment = content.trim_start();
  let start = range.start().as_usize() + content.len() - comment.len();
  let token = parsed
    .token_at_offset(crate::convert::text_size(start))
    .right_biased()?;
  if token.kind() != SyntaxKind::LineComment || token.range().start().as_usize() != start {
    return None;
  }
  let body = comment.strip_prefix('#')?.trim_start();
  let rest = body.strip_prefix("nib:")?.trim_start();
  let list = rest.strip_prefix(directive)?.strip_prefix('[')?;
  let close = list.find(']')?;
  let close = start + comment.len() - list.len() + close;
  let separator = if list[..list.find(']')?].trim().is_empty() {
    ""
  } else {
    ", "
  };
  Some(nib_lint::TextEdit::insert(
    crate::convert::text_size(close),
    format!("{separator}{rule}"),
  ))
}

/// Returns whether `offset` lies inside a string's literal text or inside
/// a comment, as opposed to between tokens of code.
fn inside_literal(parsed: &Parsed, offset: TextSize) -> bool {
  let token = match parsed.token_at_offset(offset) {
    TokenAtOffset::Single(token) | TokenAtOffset::Between(_, token) => token,
    TokenAtOffset::None => return false,
  };
  let range = token.range();
  if range.start() < offset && offset < range.end() && token.kind() != SyntaxKind::Whitespace {
    return true;
  }
  for node in token.ancestors() {
    match node.kind() {
      SyntaxKind::Interpolation => return false,
      SyntaxKind::String => return true,
      _ => {},
    }
  }
  false
}

fn line_ending(text: &str) -> &'static str {
  if text.contains("\r\n") { "\r\n" } else { "\n" }
}
