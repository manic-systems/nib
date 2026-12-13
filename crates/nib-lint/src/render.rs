//! Plain and ANSI diagnostic output.

use std::fmt::Write as _;

use nib_analysis::{
  LineIndex,
  PositionEncoding,
  nixon::{TextRange, TextSize},
};

use crate::{Diagnostic, Severity};

/// Whether output carries ANSI escape sequences.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Style {
  /// No escape sequences.
  Plain,
  /// Severity, carets and note labels are coloured.
  Ansi,
}

impl Style {
  fn paint(self, code: &str, text: &str) -> String {
    match self {
      Self::Plain => text.to_owned(),
      Self::Ansi => format!("\x1b[{code}m{text}\x1b[0m"),
    }
  }

  const fn severity_code(severity: Severity) -> &'static str {
    match severity {
      Severity::Error => "1;31",
      Severity::Warning => "1;33",
      Severity::Hint => "1;36",
    }
  }
}

/// One-based line and column at `offset`, counting Unicode scalar values.
///
/// Rounds down within a character and clamps offsets past the end of `text`.
///
/// # Panics
///
/// May panic if `index` comes from different text and a line starts inside a
/// character.
#[must_use]
pub fn position(text: &str, index: &LineIndex, offset: TextSize) -> (u32, u32) {
  let position = index.position(text, offset, PositionEncoding::Utf32);
  (position.line + 1, position.character + 1)
}

/// Appends the diagnostic, up to four source lines, notes and fix titles to
/// `output`.
///
/// # Panics
///
/// May panic if a line range in `index` cannot be sliced from `text`.
pub fn render_diagnostic(
  output: &mut String,
  path: &str,
  text: &str,
  index: &LineIndex,
  diagnostic: &Diagnostic,
  style: Style,
) {
  let (line, column) = position(text, index, diagnostic.range.start());
  let code = Style::severity_code(diagnostic.severity);
  let label = style.paint(
    code,
    &format!("{}[{}]", diagnostic.severity, diagnostic.rule),
  );
  let _ = writeln!(
    output,
    "{path}:{line}:{column}: {label}: {}",
    diagnostic.message
  );
  excerpt(output, text, index, diagnostic.range, style, code);
  let equals = style.paint("1;36", "=");
  for note in &diagnostic.notes {
    match note.range {
      Some(range) => {
        let (line, column) = position(text, index, range.start());
        let _ = writeln!(
          output,
          "  {equals} note ({line}:{column}): {}",
          note.message
        );
      },
      None => {
        let _ = writeln!(output, "  {equals} note: {}", note.message);
      },
    }
  }
  for fix in &diagnostic.fixes {
    let _ = writeln!(
      output,
      "  {equals} fix ({}): {}",
      fix.safety.as_str(),
      fix.title
    );
  }
}

fn excerpt(
  output: &mut String,
  text: &str,
  index: &LineIndex,
  range: TextRange,
  style: Style,
  code: &str,
) {
  const MAX_LINES: u32 = 4;
  let start = index.position(text, range.start(), PositionEncoding::Utf32);
  let end = index.position(text, range.end(), PositionEncoding::Utf32);
  let last = end.line.min(start.line + MAX_LINES - 1);
  let width = (last + 1).to_string().len();
  let _ = writeln!(output, "{:width$} |", "");
  for line in start.line..=last {
    let Some(line_range) = index.line_range(line) else {
      break;
    };
    let content =
      text[line_range.start().as_usize()..line_range.end().as_usize()].replace('\t', " ");
    let length = u32::try_from(content.chars().count()).unwrap_or(u32::MAX);
    let from = if line == start.line {
      start.character
    } else {
      let indent = content
        .chars()
        .take_while(|character| character.is_whitespace())
        .count();
      u32::try_from(indent).unwrap_or(0)
    };
    let to = if line == end.line {
      end.character
    } else {
      length
    };
    let carets = to.saturating_sub(from).max(1);
    let _ = writeln!(output, "{:>width$} | {content}", line + 1);
    let _ = writeln!(
      output,
      "{:width$} | {}{}",
      "",
      " ".repeat(from as usize),
      style.paint(code, &"^".repeat(carets as usize))
    );
  }
  if last < end.line {
    let _ = writeln!(output, "{:width$} | ...", "");
  }
}
