//! Conversions between byte offsets and LSP positions, and paths and URIs.

use std::{
  path::{Path, PathBuf},
  sync::Arc,
};

use gen_lsp_types as lsp;
use nib_analysis::{
  LineIndex,
  Position,
  PositionEncoding,
  nixon::{TextRange, TextSize},
};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};

use crate::Error;

/// Document text and line index with the negotiated column encoding.
#[derive(Clone, Debug)]
pub struct Lines {
  text:     Arc<str>,
  index:    Arc<LineIndex>,
  encoding: PositionEncoding,
}

impl Lines {
  /// Uses `index` to locate lines in `text`. The index must match the text.
  #[must_use]
  pub const fn new(text: Arc<str>, index: Arc<LineIndex>, encoding: PositionEncoding) -> Self {
    Self {
      text,
      index,
      encoding,
    }
  }

  /// Returns the text.
  #[must_use]
  pub fn text(&self) -> &str {
    &self.text
  }

  /// Returns the line table.
  #[must_use]
  pub fn index(&self) -> &LineIndex {
    &self.index
  }

  /// Returns the encoding used to count columns.
  #[must_use]
  pub const fn encoding(&self) -> PositionEncoding {
    self.encoding
  }

  /// Converts a byte offset to a protocol position.
  ///
  /// Clamps to the line end or EOF and rounds down to a UTF-8 boundary.
  #[must_use]
  pub fn position(&self, offset: TextSize) -> lsp::Position {
    let position = self.index.position(&self.text, offset, self.encoding);
    lsp::Position {
      line:      position.line,
      character: position.character,
    }
  }

  /// Converts a byte range to a protocol range.
  #[must_use]
  pub fn range(&self, range: TextRange) -> lsp::Range {
    lsp::Range {
      start: self.position(range.start()),
      end:   self.position(range.end()),
    }
  }

  /// Converts a protocol position to a byte offset.
  ///
  /// Columns past the line end clamp to it. A column inside a character
  /// rounds down to its start. The line immediately after the last maps to
  /// EOF for clients that append there.
  ///
  /// # Errors
  ///
  /// Returns [`Error::invalid_params`] for any later line.
  pub fn offset(&self, position: lsp::Position) -> Result<TextSize, Error> {
    let converted = Position::new(position.line, position.character);
    if let Some(offset) = self.index.offset(&self.text, converted, self.encoding) {
      return Ok(offset);
    }
    if position.line == self.index.line_count() {
      return Ok(text_size(self.text.len()));
    }
    Err(Error::invalid_params(format!(
      "position {}:{} is outside the document",
      position.line, position.character
    )))
  }

  /// Converts a protocol range to a byte range.
  ///
  /// # Errors
  ///
  /// Returns [`Error::invalid_params`] if [`Self::offset`] rejects either
  /// endpoint or the converted end precedes the start.
  pub fn text_range(&self, range: lsp::Range) -> Result<TextRange, Error> {
    let (start, end) = (self.offset(range.start)?, self.offset(range.end)?);
    if start > end {
      return Err(Error::invalid_params("range ends before it starts"));
    }
    Ok(TextRange::new(start, end))
  }

  /// Converts a lint edit to a protocol edit.
  #[must_use]
  pub fn edit(&self, edit: &nib_lint::TextEdit) -> lsp::TextEdit {
    lsp::TextEdit {
      range:    self.range(edit.range),
      new_text: edit.replacement.clone(),
    }
  }

  /// Returns one whole-line edit producing `new`, or `None` for unchanged text.
  #[must_use]
  pub fn minimal_edit(&self, new: &str) -> Option<lsp::TextEdit> {
    minimal_edit(&self.text, new).map(|edit| self.edit(&edit))
  }
}

/// Returns one edit transforming `old` into `new`, or `None` for equal texts.
///
/// Keeps common leading and trailing lines intact so the edit cannot
/// split a line terminator. Byte offsets saturate at `u32::MAX`.
#[must_use]
pub fn minimal_edit(old: &str, new: &str) -> Option<nib_lint::TextEdit> {
  if old == new {
    return None;
  }
  let old_lines = old.split_inclusive('\n').collect::<Vec<_>>();
  let new_lines = new.split_inclusive('\n').collect::<Vec<_>>();
  let prefix = old_lines
    .iter()
    .zip(&new_lines)
    .take_while(|(left, right)| left == right)
    .count();
  let limit = old_lines.len().min(new_lines.len()) - prefix;
  let suffix = old_lines
    .iter()
    .rev()
    .zip(new_lines.iter().rev())
    .take(limit)
    .take_while(|(left, right)| left == right)
    .count();
  let length = |lines: &[&str]| lines.iter().map(|line| line.len()).sum();
  let start: usize = length(&old_lines[..prefix]);
  let old_end = old.len() - length(&old_lines[old_lines.len() - suffix..]);
  let new_end = new.len() - length(&new_lines[new_lines.len() - suffix..]);
  Some(nib_lint::TextEdit::replace(
    TextRange::new(text_size(start), text_size(old_end)),
    &new[start..new_end],
  ))
}

/// Applies `didChange` events in order and returns the resulting text.
///
/// Each range addresses the text left by the preceding change.
///
/// # Errors
///
/// Returns [`Error::invalid_params`] if [`Lines::text_range`] rejects a range.
pub fn apply_changes(
  text: &str,
  changes: Vec<lsp::TextDocumentContentChangeEvent>,
  encoding: PositionEncoding,
) -> Result<String, Error> {
  let mut text = text.to_owned();
  for change in changes {
    match change {
      lsp::TextDocumentContentChangeEvent::TextDocumentContentChangePartial(partial) => {
        let lines = Lines::new(
          Arc::from(text.as_str()),
          Arc::new(LineIndex::new(&text)),
          encoding,
        );
        let range = lines.text_range(partial.range)?;
        text.replace_range(
          range.start().as_usize()..range.end().as_usize(),
          &partial.text,
        );
      },
      lsp::TextDocumentContentChangeEvent::TextDocumentContentChangeWholeDocument(whole) => {
        text = whole.text;
      },
    }
  }
  Ok(text)
}

/// Maps UTF-8, UTF-16 and UTF-32 to nib encodings. Returns `None` for custom
/// kinds.
#[must_use]
pub const fn encoding_from_lsp(kind: &lsp::PositionEncodingKind) -> Option<PositionEncoding> {
  match kind {
    lsp::PositionEncodingKind::UTF8 => Some(PositionEncoding::Utf8),
    lsp::PositionEncodingKind::UTF16 => Some(PositionEncoding::Utf16),
    lsp::PositionEncodingKind::UTF32 => Some(PositionEncoding::Utf32),
    lsp::PositionEncodingKind::Custom(_) => None,
  }
}

/// Converts nib's encoding to the protocol's.
#[must_use]
pub const fn encoding_to_lsp(encoding: PositionEncoding) -> lsp::PositionEncodingKind {
  match encoding {
    PositionEncoding::Utf8 => lsp::PositionEncodingKind::UTF8,
    PositionEncoding::Utf16 => lsp::PositionEncodingKind::UTF16,
    PositionEncoding::Utf32 => lsp::PositionEncodingKind::UTF32,
  }
}

/// Decodes a local `file://` URI to a lexically normalised path.
///
/// Ignores query and fragment. Returns `None` for other schemes, authorities
/// besides the empty host and `localhost`, relative paths, malformed percent
/// escapes or invalid UTF-8.
#[must_use]
pub fn uri_to_path(uri: &lsp::Uri) -> Option<PathBuf> {
  let rest = uri.0.strip_prefix("file://")?;
  // The authority must be empty or `localhost`; anything else names a
  // remote host this process cannot read.
  let path = rest.strip_prefix("localhost").unwrap_or(rest);
  if !path.starts_with('/') {
    return None;
  }
  let path = path.split(['?', '#']).next().unwrap_or(path);
  // The decoder passes malformed escapes through unchanged.
  if path.split('%').skip(1).any(|s| {
    !s.as_bytes()
      .get(..2)
      .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
  }) {
    return None;
  }
  let decoded = percent_decode_str(path).decode_utf8().ok()?;
  Some(nib_analysis::resolve::normalise(Path::new(
    decoded.as_ref(),
  )))
}

/// Percent-encodes an absolute path as a `file:` URI.
///
/// Replaces invalid UTF-8 with the Unicode replacement character.
#[must_use]
pub fn path_to_uri(path: &Path) -> lsp::Uri {
  const ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');
  let path = path.to_string_lossy();
  let encoded = utf8_percent_encode(&path, ESCAPE);
  lsp::Uri(format!("file://{encoded}"))
}

/// Returns the database key for a document.
///
/// Uses [`uri_to_path`] when possible and the verbatim URI otherwise.
#[must_use]
pub fn database_path(uri: &lsp::Uri) -> PathBuf {
  uri_to_path(uri).unwrap_or_else(|| PathBuf::from(&uri.0))
}

/// Converts a byte count to [`TextSize`], saturating at `u32::MAX`.
#[must_use]
pub fn text_size(value: usize) -> TextSize {
  TextSize::new(u32::try_from(value).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn minimal_edit_keeps_common_lines() {
    let edit = minimal_edit("a\nb\nc\n", "a\nB\nc\n");
    assert_eq!(
      edit,
      Some(nib_lint::TextEdit::replace(
        TextRange::new(TextSize::new(2), TextSize::new(4)),
        "B\n"
      ))
    );
    assert_eq!(minimal_edit("a\n", "a\n"), None);
    let appended = minimal_edit("a\n", "a\na\n");
    assert_eq!(
      appended,
      Some(nib_lint::TextEdit::replace(
        TextRange::new(TextSize::new(2), TextSize::new(2)),
        "a\n"
      ))
    );
  }

  #[test]
  fn file_uris_round_trip() {
    let path = Path::new("/tmp/a b/ü.nix");
    let uri = path_to_uri(path);
    assert_eq!(uri.0, "file:///tmp/a%20b/%C3%BC.nix");
    assert_eq!(uri_to_path(&uri).as_deref(), Some(path));
    assert_eq!(uri_to_path(&lsp::Uri::from("untitled:Untitled-1")), None);
  }
}
