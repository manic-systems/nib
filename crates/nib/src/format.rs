//! `nib check --format json` emits one array sorted by file and position.
//! Each diagnostic has this shape.
//!
//! ```text
//! {
//!   "path": "pkgs/a.nix",            // as the file was named or found
//!   "rule": "unused-binding",
//!   "severity": "warning",           // "error", "warning" or "hint"
//!   "message": "...",
//!   "range": { "start": P, "end": P },
//!   "notes": [ { "message": "...", "range": R } ],   // "range" is optional
//!   "fixes": [ {
//!     "title": "...",
//!     "safety": "safe",              // or "unsafe"
//!     "edits": [ { "range": R, "replacement": "..." } ]
//!   } ],
//!   "tags": [ "unnecessary" ]        // or "deprecated"
//! }
//! ```
//!
//! `R` is a range with `start` and `end` positions. Each position `P` has
//! the form `{ "line": 1, "column": 1, "offset": 0 }`. Lines and Unicode
//! scalar columns start at one. Byte offsets start at zero. Edits refer
//! to the original source.

use std::{fmt::Write as _, sync::Arc};

use nib_analysis::{
  LineIndex,
  nixon::{TextRange, TextSize},
};
use nib_lint::{Diagnostic, Severity, Style, Tag, render::position, render_diagnostic};
use serde_json::{Value, json};

pub(crate) fn pretty(value: &impl serde::Serialize) -> Result<String, serde_json::Error> {
  serde_json::to_string_pretty(value).map(|text| text + "\n")
}

pub(crate) struct FileReport {
  pub display:     String,
  pub text:        Arc<str>,
  pub index:       Arc<LineIndex>,
  pub diagnostics: Vec<Diagnostic>,
}

impl FileReport {
  fn point(&self, offset: TextSize) -> (u32, u32, usize) {
    let (line, column) = position(&self.text, &self.index, offset);
    (line, column, offset.as_usize())
  }

  fn range(&self, range: TextRange) -> Value {
    let point = |offset| {
      let (line, column, offset) = self.point(offset);
      json!({ "line": line, "column": column, "offset": offset })
    };
    json!({ "start": point(range.start()), "end": point(range.end()) })
  }
}

#[must_use]
pub(crate) fn counts(reports: &[FileReport]) -> [usize; 3] {
  let mut counts = [0; 3];
  for diagnostic in reports.iter().flat_map(|report| &report.diagnostics) {
    counts[match diagnostic.severity {
      Severity::Error => 0,
      Severity::Warning => 1,
      Severity::Hint => 2,
    }] += 1;
  }
  counts
}

#[must_use]
pub(crate) fn summary(reports: &[FileReport]) -> String {
  let [errors, warnings, hints] = counts(reports);
  let total = errors + warnings + hints;
  if total == 0 {
    return String::from("All checks passed.\n");
  }
  let files = reports
    .iter()
    .filter(|report| !report.diagnostics.is_empty())
    .count();
  let plural =
    |count: usize, word: &str| format!("{count} {word}{}", if count == 1 { "" } else { "s" });
  let issues = [(errors, "error"), (warnings, "warning"), (hints, "hint")]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, word)| plural(count, word))
    .collect::<Vec<_>>()
    .join(", ");
  format!("{issues} in {}.\n", plural(files, "file"))
}

#[must_use]
pub(crate) fn human(reports: &[FileReport], style: Style) -> String {
  let mut output = String::new();
  for report in reports {
    for diagnostic in &report.diagnostics {
      render_diagnostic(
        &mut output,
        &report.display,
        &report.text,
        &report.index,
        diagnostic,
        style,
      );
      output.push('\n');
    }
  }
  output
}

// Vim can read these lines with `errorformat=%f:%l:%c: %t%*[^:]: %m`.
#[must_use]
pub(crate) fn errfmt(reports: &[FileReport]) -> String {
  let mut output = String::new();
  for report in reports {
    for diagnostic in &report.diagnostics {
      let (line, column) = position(&report.text, &report.index, diagnostic.range.start());
      let _ = writeln!(
        output,
        "{}:{line}:{column}: {}: {} [{}]",
        report.display,
        diagnostic.severity,
        one_line(&diagnostic.message),
        diagnostic.rule
      );
    }
  }
  output
}

// Keep each diagnostic on one line.
fn one_line(text: &str) -> String {
  text.replace(['\r', '\n'], " ")
}

// GitHub requires escaping %, CR and LF in messages, plus : and , in
// properties.
#[must_use]
pub(crate) fn github(reports: &[FileReport]) -> String {
  let mut output = String::new();
  for report in reports {
    for diagnostic in &report.diagnostics {
      let level = match diagnostic.severity {
        Severity::Error => "error",
        Severity::Warning => "warning",
        Severity::Hint => "notice",
      };
      let (line, col, _) = report.point(diagnostic.range.start());
      let (end_line, end_column, _) = report.point(diagnostic.range.end());
      let _ = writeln!(
        output,
        "::{level} file={},line={line},col={col},endLine={end_line},endColumn={end_column},\
         title={}::{}",
        escape(&report.display, true),
        escape(diagnostic.rule, true),
        escape(&diagnostic.message, false),
      );
    }
  }
  output
}

fn escape(text: &str, property: bool) -> String {
  let mut output = String::with_capacity(text.len());
  for character in text.chars() {
    match character {
      '%' => output.push_str("%25"),
      '\r' => output.push_str("%0D"),
      '\n' => output.push_str("%0A"),
      ':' if property => output.push_str("%3A"),
      ',' if property => output.push_str("%2C"),
      other => output.push(other),
    }
  }
  output
}

const fn tag_name(tag: Tag) -> &'static str {
  match tag {
    Tag::Unnecessary => "unnecessary",
    Tag::Deprecated => "deprecated",
  }
}

pub(crate) fn json(reports: &[FileReport]) -> Result<String, serde_json::Error> {
  let mut items = Vec::new();
  for report in reports {
    for diagnostic in &report.diagnostics {
      items.push(json!({
        "path": report.display,
        "rule": diagnostic.rule,
        "severity": diagnostic.severity.as_str(),
        "message": diagnostic.message,
        "range": report.range(diagnostic.range),
        "notes": diagnostic.notes.iter().map(|note| {
          let mut item = json!({ "message": note.message });
          if let Some(range) = note.range {
            item["range"] = report.range(range);
          }
          item
        }).collect::<Vec<_>>(),
        "fixes": diagnostic.fixes.iter().map(|fix| json!({
          "title": fix.title,
          "safety": fix.safety.as_str(),
          "edits": fix.edits.iter().map(|edit| json!({
            "range": report.range(edit.range),
            "replacement": edit.replacement,
          })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "tags": tags(&diagnostic.tags),
      }));
    }
  }
  pretty(&items)
}

fn tags(tags: &[Tag]) -> Vec<&'static str> {
  tags.iter().copied().map(tag_name).collect()
}
