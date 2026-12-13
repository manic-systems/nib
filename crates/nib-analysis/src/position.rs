//! Conversion between byte offsets and line/column positions.

use nixon::{TextRange, TextSize};

/// The unit in which [`Position::character`] counts columns.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum PositionEncoding {
  /// Columns count UTF-8 bytes.
  Utf8,
  /// Columns count UTF-16 code units, the LSP default.
  #[default]
  Utf16,
  /// Columns count Unicode scalar values.
  Utf32,
}

impl PositionEncoding {
  fn width(self, character: char) -> u32 {
    match self {
      Self::Utf8 => to_u32(character.len_utf8()),
      Self::Utf16 => to_u32(character.len_utf16()),
      Self::Utf32 => 1,
    }
  }
}

/// A zero-based line and column in a source file.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Position {
  /// The zero-based line number.
  pub line:      u32,
  /// The zero-based column, counted in a [`PositionEncoding`].
  pub character: u32,
}

impl Position {
  /// Creates a position from a line and column.
  #[must_use]
  pub const fn new(line: u32, character: u32) -> Self {
    Self { line, character }
  }
}

/// The start and end offsets of every line in a source file.
///
/// `\n`, `\r\n`, and a lone `\r` all terminate lines. A source with `n` line
/// terminators has `n + 1` lines, so an empty source has one empty line.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LineIndex {
  lines: Box<[TextRange]>,
}

impl LineIndex {
  /// Indexes the lines of `source`.
  #[must_use]
  pub fn new(source: &str) -> Self {
    let bytes = source.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
      let terminator = match bytes[index] {
        b'\r' if bytes.get(index + 1) == Some(&b'\n') => 2,
        b'\n' | b'\r' => 1,
        _ => {
          index += 1;
          continue;
        },
      };
      lines.push(TextRange::new(to_size(start), to_size(index)));
      index += terminator;
      start = index;
    }
    lines.push(TextRange::new(to_size(start), to_size(bytes.len())));
    Self {
      lines: lines.into_boxed_slice(),
    }
  }

  /// Returns the number of lines.
  #[must_use]
  pub fn line_count(&self) -> u32 {
    to_u32(self.lines.len())
  }

  /// Returns the byte range of `line`, excluding its terminator.
  #[must_use]
  pub fn line_range(&self, line: u32) -> Option<TextRange> {
    self.lines.get(line as usize).copied()
  }

  /// Returns the byte offset at which `line` starts.
  #[must_use]
  pub fn line_start(&self, line: u32) -> Option<TextSize> {
    self.line_range(line).map(TextRange::start)
  }

  /// Converts a byte offset into a position.
  ///
  /// `source` must be the text this index was built from. Offsets inside a
  /// multi-byte character round down to its start, offsets inside a line
  /// terminator map to the end of the line, and offsets past the end of the
  /// source map to its end.
  ///
  /// # Panics
  ///
  /// May panic if a different source puts the line start inside a character.
  #[must_use]
  pub fn position(&self, source: &str, offset: TextSize, encoding: PositionEncoding) -> Position {
    let offset = offset.as_usize().min(source.len());
    let line = self
      .lines
      .partition_point(|range| range.start().as_usize() <= offset)
      .saturating_sub(1);
    let range = self.lines[line];
    let mut end = offset.min(range.end().as_usize());
    while !source.is_char_boundary(end) {
      end -= 1;
    }
    let text = &source[range.start().as_usize()..end];
    let character = match encoding {
      PositionEncoding::Utf8 => to_u32(text.len()),
      PositionEncoding::Utf16 | PositionEncoding::Utf32 => {
        text
          .chars()
          .map(|character| encoding.width(character))
          .sum()
      },
    };
    Position {
      line: to_u32(line),
      character,
    }
  }

  /// Converts a position into a byte offset.
  ///
  /// `source` must be the text this index was built from. Returns `None` if
  /// the line does not exist. A column past the end of the line clamps to
  /// the line end, and a column inside a character rounds down to its start.
  ///
  /// # Panics
  ///
  /// May panic if a different source makes the line range invalid.
  #[must_use]
  pub fn offset(
    &self,
    source: &str,
    position: Position,
    encoding: PositionEncoding,
  ) -> Option<TextSize> {
    let range = self.line_range(position.line)?;
    let start = range.start().as_usize();
    let text = &source[start..range.end().as_usize()];
    let mut column = 0;
    for (index, character) in text.char_indices() {
      column += encoding.width(character);
      if column > position.character {
        return Some(to_size(start + index));
      }
    }
    Some(range.end())
  }
}

fn to_size(value: usize) -> TextSize {
  TextSize::new(to_u32(value))
}

// Larger offsets cannot be represented by nixon.
fn to_u32(value: usize) -> u32 {
  u32::try_from(value).unwrap_or(u32::MAX)
}
