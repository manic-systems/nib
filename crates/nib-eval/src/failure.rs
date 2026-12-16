//! Structured evaluation errors from Nix logs or plain text.
//!
//! Traces are innermost first. Pseudo-files such as `«string»` point into
//! the query itself and supply no source position.

use std::{fmt, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A one-based source position with columns measured in bytes.
#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Position {
  pub file:   PathBuf,
  /// The line, from 1.
  pub line:   u32,
  /// The column, from 1.
  pub column: u32,
}

/// One frame of an error trace.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Frame {
  /// What was being done, such as evaluating an attribute or calling a
  /// function.
  pub message:  String,
  /// Where, when Nix says.
  pub position: Option<Position>,
}

/// An evaluation error reported by Nix.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EvalFailure {
  /// The message, without the `error:` prefix.
  pub message:  String,
  /// The innermost position in a file: the error's own, or else that of
  /// the innermost frame that has one.
  pub position: Option<Position>,
  /// The trace, innermost frame first.
  pub trace:    Vec<Frame>,
}

impl fmt::Display for EvalFailure {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.message)?;
    if let Some(position) = &self.position {
      write!(
        formatter,
        " at {}:{}:{}",
        position.file.display(),
        position.line,
        position.column
      )?;
    }
    Ok(())
  }
}

impl EvalFailure {
  /// Returns a failure with only a message.
  #[must_use]
  pub fn message(message: impl Into<String>) -> Self {
    Self {
      message:  message.into(),
      position: None,
      trace:    Vec::new(),
    }
  }
}

/// Parses the last error record, falling back to plain text.
///
/// Returns `None` if neither format yields an error.
#[must_use]
pub fn parse(stderr: &str) -> Option<EvalFailure> {
  parse_records(stderr).or_else(|| parse_text(stderr))
}

/// Reads the last error record of `--log-format internal-json` output.
#[must_use]
pub fn parse_records(stderr: &str) -> Option<EvalFailure> {
  let record = stderr.lines().filter_map(record).rev().find(|record| {
    record.get("action").and_then(Value::as_str) == Some("msg")
      && record.get("level").and_then(Value::as_u64) == Some(0)
  })?;
  let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(strip_ansi);
  let message = text(&record, "raw_msg")
    .or_else(|| {
      text(&record, "msg").map(|msg| {
        msg
          .trim_start()
          .strip_prefix("error:")
          .unwrap_or(&msg)
          .trim()
          .to_owned()
      })
    })
    .unwrap_or_default();
  let own = record_position(&record);
  let trace = record
    .get("trace")
    .and_then(Value::as_array)
    .map_or_default(|frames| {
      frames
        .iter()
        .filter_map(|frame| {
          let message = text(frame, "raw_msg")?;
          let position = record_position(frame);
          // A frame in nib's own expression says nothing to the user.
          if position.is_none() && has_pseudo_file(frame) {
            return None;
          }
          Some(Frame {
            message: message.trim().to_owned(),
            position,
          })
        })
        .collect::<Vec<_>>()
    });
  Some(finish(message.trim().to_owned(), own, trace))
}

pub(crate) fn record(line: &str) -> Option<Value> {
  serde_json::from_str(line.strip_prefix("@nix ")?).ok()
}

fn record_position(record: &Value) -> Option<Position> {
  let line = record.get("line").and_then(Value::as_u64)?;
  let column = record.get("column").and_then(Value::as_u64).unwrap_or(1);
  let file = record.get("file").and_then(Value::as_str)?;
  let suffix = format!(":{line}:{column}");
  let file = file.strip_suffix(&suffix).unwrap_or(file);
  position(file, line, column)
}

fn has_pseudo_file(record: &Value) -> bool {
  record
    .get("file")
    .and_then(Value::as_str)
    .is_some_and(|file| file.starts_with('«'))
}

// CppNix and Lix may append the line and column to the file name too.
fn position(file: &str, line: u64, column: u64) -> Option<Position> {
  if !file.starts_with('/') {
    return None;
  }
  Some(Position {
    file:   PathBuf::from(file),
    line:   u32::try_from(line).ok()?,
    column: u32::try_from(column).ok()?,
  })
}

fn finish(message: String, own: Option<Position>, trace: Vec<Frame>) -> EvalFailure {
  let position = own.or_else(|| trace.iter().find_map(|frame| frame.position.clone()));
  EvalFailure {
    message,
    position,
    trace,
  }
}

/// Parses plain-text Nix errors, reversing the outermost-first trace.
///
/// Skips leading warnings and source excerpts. Returns `None` without
/// a recognised error message.
#[must_use]
pub fn parse_text(stderr: &str) -> Option<EvalFailure> {
  let clean = strip_ansi(stderr);
  let lines = clean.lines().collect::<Vec<_>>();
  let start = lines
    .iter()
    .position(|line| line.trim_start().starts_with("error:"))?;
  let mut frames = Vec::new();
  let mut message: Option<String> = None;
  let mut own = None;
  let mut pending: Option<Frame> = None;
  for line in &lines[start..] {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix('…') {
      frames.extend(pending.take());
      pending = Some(Frame {
        message:  rest.trim().to_owned(),
        position: None,
      });
    } else if let Some(rest) = trimmed.strip_prefix("error:") {
      frames.extend(pending.take());
      if !rest.trim().is_empty() || message.is_none() {
        message = Some(rest.trim().to_owned());
        own = None;
      }
    } else if let Some(rest) = trimmed.strip_prefix("at ") {
      let parsed = parse_at(rest);
      match pending.as_mut() {
        Some(frame) if frame.position.is_none() => frame.position = parsed,
        _ if message.as_ref().is_some_and(|text| !text.is_empty()) => {
          own = own.or(parsed);
        },
        _ => {},
      }
    } else if trimmed.starts_with("(stack trace truncated")
      || is_excerpt(trimmed)
      || trimmed.is_empty()
    {
      // Code excerpts and notes are not part of the message.
    } else if let Some(text) = message.as_mut().filter(|text| !text.is_empty()) {
      // A message that continues on the next lines, such as the list of
      // failed assertions.
      text.push('\n');
      text.push_str(trimmed);
    }
  }
  frames.extend(pending);
  frames.reverse();
  let message = message?;
  Some(finish(message, own, frames))
}

fn is_excerpt(trimmed: &str) -> bool {
  trimmed
    .split_once('|')
    .is_some_and(|(number, _)| number.chars().all(|c| c.is_ascii_digit()))
}

fn parse_at(rest: &str) -> Option<Position> {
  let rest = rest.trim().trim_end_matches(':');
  let (rest, column) = rest.rsplit_once(':')?;
  let (file, line) = rest.rsplit_once(':')?;
  position(file, line.parse().ok()?, column.parse().ok()?)
}

/// Removes ANSI escape sequences.
#[must_use]
pub fn strip_ansi(text: &str) -> String {
  let mut clean = String::with_capacity(text.len());
  let mut chars = text.chars().peekable();
  while let Some(c) = chars.next() {
    if c == '\u{1b}' {
      if chars.peek() == Some(&'[') {
        chars.next();
        // A control sequence ends with a byte in `@` to `~`.
        for next in chars.by_ref() {
          if ('@'..='~').contains(&next) {
            break;
          }
        }
      }
      continue;
    }
    clean.push(c);
  }
  clean
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn strips_colour() {
    assert_eq!(
      strip_ansi("attribute '\u{1b}[35;1mmissing\u{1b}[0m' missing"),
      "attribute 'missing' missing"
    );
  }

  #[test]
  fn pseudo_files_have_no_position() {
    assert_eq!(parse_at("«string»:1:5:"), None);
    assert_eq!(
      parse_at("/a/b.nix:3:7:"),
      Some(Position {
        file:   PathBuf::from("/a/b.nix"),
        line:   3,
        column: 7,
      })
    );
  }

  #[test]
  fn parses_json_records() {
    let warning = serde_json::json!({
      "action": "msg",
      "level": 1,
      "msg": "warning: ignore me",
    });
    let error = serde_json::json!({
      "action": "msg",
      "level": 0,
      "file": null,
      "line": null,
      "column": null,
      "raw_msg": "attribute '\u{1b}[35;1mmissing\u{1b}[0m' missing",
      "trace": [
        { "file": "«string»", "line": 1, "column": 1, "raw_msg": "in query" },
        { "file": "/a.nix:2:10", "line": 2, "column": 10, "raw_msg": "while calling 'f'" },
        { "file": null, "line": null, "column": null, "raw_msg": "while doing the thing" },
        { "file": "/a.nix:6:3", "line": 6, "column": 3, "raw_msg": "while evaluating 'x'" },
      ],
    });
    let stderr = format!("@nix {warning}\n@nix {error}\n");
    let parsed = parse_records(&stderr);
    assert_eq!(
      parsed,
      Some(EvalFailure {
        message:  "attribute 'missing' missing".to_owned(),
        position: Some(Position {
          file:   PathBuf::from("/a.nix"),
          line:   2,
          column: 10,
        }),
        trace:    vec![
          Frame {
            message:  "while calling 'f'".to_owned(),
            position: Some(Position {
              file:   PathBuf::from("/a.nix"),
              line:   2,
              column: 10,
            }),
          },
          Frame {
            message:  "while doing the thing".to_owned(),
            position: None,
          },
          Frame {
            message:  "while evaluating 'x'".to_owned(),
            position: Some(Position {
              file:   PathBuf::from("/a.nix"),
              line:   6,
              column: 3,
            }),
          },
        ],
      })
    );
  }

  #[test]
  fn parses_plain_text_traces_and_multiline_messages() {
    let stderr = "\
warning: something
error:
       … while evaluating attribute 'value'
         at /a.nix:2:3:
            1| {
            2|   value = throw ''
             |   ^

       … while calling the 'throw' builtin
         at /a.nix:2:11:
            2|   value = throw ''
             |           ^

       error: first line
       second line
";
    assert_eq!(
      parse_text(stderr),
      Some(EvalFailure {
        message:  "first line\nsecond line".to_owned(),
        position: Some(Position {
          file:   PathBuf::from("/a.nix"),
          line:   2,
          column: 11,
        }),
        trace:    vec![
          Frame {
            message:  "while calling the 'throw' builtin".to_owned(),
            position: Some(Position {
              file:   PathBuf::from("/a.nix"),
              line:   2,
              column: 11,
            }),
          },
          Frame {
            message:  "while evaluating attribute 'value'".to_owned(),
            position: Some(Position {
              file:   PathBuf::from("/a.nix"),
              line:   2,
              column: 3,
            }),
          },
        ],
      })
    );
  }
}
