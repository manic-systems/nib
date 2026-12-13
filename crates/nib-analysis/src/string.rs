//! Decode Nix strings while keeping the source offsets of literal text.

use nixon::{
  SyntaxKind,
  ast::{AstNode as _, Interpolation, StringExpression, StringPart},
};

use crate::syntax::first_significant_token;

/// One part of a string after escape and indentation processing.
#[derive(Clone, Copy)]
pub enum Part<'doc, 'src> {
  /// Bytes copied from the source at `start`.
  Literal {
    /// Text as written.
    text:  &'src str,
    /// Byte offset in the file.
    start: u32,
  },
  /// Text without a one-to-one source mapping.
  Escape(&'src str),
  /// An unevaluated expression.
  Interpolation(Interpolation<'doc, 'src>),
}

/// Decodes a string, leaving interpolations intact. An incomplete escape
/// has no value.
#[must_use]
pub fn decode<'doc, 'src>(string: StringExpression<'doc, 'src>) -> Option<Vec<Part<'doc, 'src>>> {
  let indented = first_significant_token(string.syntax())?.kind() == SyntaxKind::IndentedQuote;
  let mut parts = Vec::new();
  for (i, part) in string.parts().enumerate() {
    match part {
      StringPart::Interpolation(expr) => parts.push(Part::Interpolation(expr)),
      StringPart::Fragment(token) => {
        let mut text = token.text();
        if indented && i == 0 {
          text = text
            .trim_start_matches(' ')
            .strip_prefix('\n')
            .unwrap_or(text);
        }
        fragment(text, token.range().end().get(), indented, &mut parts)?;
      },
    }
  }
  if indented {
    strip_indent(&mut parts)?;
  }
  Some(parts)
}

/// Decodes the contents of a double-quoted name. Rejects unescaped quotes
/// and interpolations.
#[must_use]
pub fn unescape(text: &str) -> Option<String> {
  let mut parts = Vec::new();
  fragment(text, u32::try_from(text.len()).ok()?, false, &mut parts)?;
  let mut value = String::with_capacity(text.len());
  for part in parts {
    match part {
      Part::Literal { text, .. } if text.contains('"') || text.contains("${") => return None,
      Part::Literal { text, .. } | Part::Escape(text) => value.push_str(text),
      Part::Interpolation(_) => return None,
    }
  }
  Some(value)
}

fn fragment<'src>(
  mut rest: &'src str,
  end: u32,
  indented: bool,
  parts: &mut Vec<Part<'_, 'src>>,
) -> Option<()> {
  while !rest.is_empty() {
    let next = if indented {
      rest.find("''")
    } else {
      rest.find(['\\', '\r'])
    };
    let (plain, escape) = rest.split_at(next.unwrap_or(rest.len()));
    let mut start = end - u32::try_from(rest.len()).ok()?;
    for text in plain.split_inclusive('\n') {
      parts.push(Part::Literal { text, start });
      start += u32::try_from(text.len()).ok()?;
    }
    if escape.is_empty() {
      break;
    }
    if !indented && let Some(after) = escape.strip_prefix('\r') {
      parts.push(Part::Escape("\n"));
      rest = after.strip_prefix('\n').unwrap_or(after);
      continue;
    }
    if indented && let Some(after) = escape.strip_prefix("'''") {
      parts.push(Part::Escape("''"));
      rest = after;
      continue;
    }
    let escaped = if indented {
      let after = escape.strip_prefix("''")?;
      after.strip_prefix('\\').unwrap_or(after)
    } else {
      escape.strip_prefix('\\')?
    };
    let (ch, after) = escaped.split_at(escaped.chars().next()?.len_utf8());
    // The dollar in ''${var} is contiguous with the rest of the expansion.
    parts.push(match ch {
      "$" => {
        Part::Literal {
          text:  ch,
          start: end - u32::try_from(escaped.len()).ok()?,
        }
      },
      "n" => Part::Escape("\n"),
      "t" => Part::Escape("\t"),
      "r" => Part::Escape("\r"),
      _ => Part::Escape(ch),
    });
    rest = after;
  }
  Some(())
}

// Each literal spans at most one line. Nix counts an escape as content
// when measuring indentation, even if it decodes to a space or newline.
fn strip_indent(parts: &mut [Part<'_, '_>]) -> Option<()> {
  if let [
    ..,
    Part::Literal { text: before, .. },
    Part::Literal { text, .. },
  ] = parts
    && before.ends_with('\n')
    && text.trim_start_matches(' ').is_empty()
  {
    *text = "";
  }
  let mut minimum = usize::MAX;
  let mut at_start = true;
  for part in parts.iter() {
    let Part::Literal { text, .. } = part else {
      if at_start {
        minimum = 0;
      }
      at_start = false;
      continue;
    };
    if at_start {
      let content = text.trim_start_matches(' ');
      if !text.is_empty() && content != "\n" {
        minimum = minimum.min(text.len() - content.len());
      }
    }
    at_start = text.ends_with('\n');
  }

  let mut remaining = minimum;
  for part in parts {
    match part {
      Part::Literal { text, start } => {
        let content = text.trim_start_matches(' ');
        let spaces = text.len() - content.len();
        let skip = remaining.min(spaces);
        *text = &text[skip..];
        *start += u32::try_from(skip).ok()?;
        remaining = if text.ends_with('\n') { minimum } else { 0 };
      },
      Part::Escape("\n") => remaining = minimum,
      Part::Escape(_) | Part::Interpolation(_) => remaining = 0,
    }
  }
  Some(())
}
