//! Offer string conversions only when the text and interpolations round-trip.

use std::sync::Arc;

use nib_analysis::{
  Parsed,
  nixon::{
    Node,
    SyntaxKind,
    ast::{AstNode as _, StringExpression},
  },
  string::{self, Part},
  syntax::{first_significant_token, trimmed_range},
};
use nib_lint::TextEdit;

use super::{Refactoring, Request, line_indent};
use crate::ide::cursor::{best_token, slice};

#[derive(Clone, Debug, Eq, PartialEq)]
enum Piece {
  Text(String),
  /// An interpolation, as written from `${` to `}`.
  Interpolation(String),
}

pub(super) fn offer(request: &Request<'_>) -> Option<Refactoring> {
  let token = best_token(&request.analysis.parsed, request.range.start())?;
  // The innermost string: one inside an interpolation is the one meant.
  let string = token
    .ancestors()
    .find(|node| node.kind() == SyntaxKind::String)?;
  let range = trimmed_range(string);
  if !range.contains_range(request.range) {
    return None;
  }
  if string.parent().is_some_and(|parent| {
    matches!(
      parent.kind(),
      SyntaxKind::AttributePath | SyntaxKind::Inherit
    )
  }) {
    return None;
  }
  let text = request.text();
  let source = slice(text, range);
  // Only double-quoted strings normalise raw carriage returns.
  if source.contains('\r') {
    return None;
  }
  let indented = first_significant_token(string)?.kind() == SyntaxKind::IndentedQuote;
  let value = decode(string, text)?;
  let readable = value.iter().all(|piece| {
    match piece {
      Piece::Text(text) => {
        !text
          .chars()
          .any(|character| character.is_control() && !"\n\t\r".contains(character))
      },
      Piece::Interpolation(_) => true,
    }
  });
  if !readable {
    return None;
  }
  let (title, converted) = if indented {
    ("Use double-quoted string", encode_quoted(&value))
  } else {
    let indent = line_indent(text, range.start());
    if value
      .iter()
      .any(|piece| matches!(piece, Piece::Text(text) if text.contains('\r')))
    {
      // Expressible as `''\r`, but no clearer than the escape it replaces.
      return None;
    }
    ("Use indented string", encode_indented(&value, indent)?)
  };
  // An escape right after the opening `''`, as in `''''\'''` for `"'"`, is
  // correct but unreadable.
  if !indented && !value.is_empty() && converted.starts_with("''''") {
    return None;
  }
  let reparsed = Parsed::new(Arc::from(converted.as_str()), true);
  let root = reparsed.root().child_nodes().next()?;
  if !reparsed.document().is_valid()
    || root.kind() != SyntaxKind::String
    || slice(&converted, trimmed_range(root)) != converted
  {
    return None;
  }
  (decode(root, &converted)? == value).then(|| {
    Refactoring::new(title, gen_lsp_types::CodeActionKind::RefactorRewrite, vec![
      TextEdit::replace(range, converted),
    ])
  })
}

fn decode(node: Node<'_, '_>, source: &str) -> Option<Vec<Piece>> {
  let mut pieces = Vec::new();
  for part in string::decode(StringExpression::cast(node)?)? {
    match part {
      Part::Interpolation(expr) => {
        pieces.push(Piece::Interpolation(
          slice(source, trimmed_range(expr.syntax())).to_owned(),
        ));
      },
      Part::Literal { text, .. } | Part::Escape(text) => {
        if let Some(Piece::Text(last)) = pieces.last_mut() {
          last.push_str(text);
        } else if !text.is_empty() {
          pieces.push(Piece::Text(text.to_owned()));
        }
      },
    }
  }
  Some(pieces)
}

fn encode_quoted(value: &[Piece]) -> String {
  let mut output = String::from("\"");
  for (index, piece) in value.iter().enumerate() {
    let text = match piece {
      Piece::Interpolation(code) => {
        output.push_str(code);
        continue;
      },
      Piece::Text(text) => text,
    };
    let before_interpolation = matches!(value.get(index + 1), Some(Piece::Interpolation(_)));
    nib_analysis::syntax::push_quoted(&mut output, text, before_interpolation);
  }
  output.push('"');
  output
}

/// Encodes a value as a `''...''` string whose content lines are indented
/// two spaces past `indent`, or returns `None` when the result would hide
/// or escape blanks.
fn encode_indented(value: &[Piece], indent: &str) -> Option<String> {
  // Split into lines of pieces.
  let mut lines: Vec<Vec<Piece>> = vec![Vec::new()];
  for piece in value {
    match piece {
      Piece::Interpolation(_) => {
        if let Some(line) = lines.last_mut() {
          line.push(piece.clone());
        }
      },
      Piece::Text(text) => {
        for (index, segment) in text.split('\n').enumerate() {
          if index > 0 {
            lines.push(Vec::new());
          }
          if !segment.is_empty()
            && let Some(line) = lines.last_mut()
          {
            line.push(Piece::Text(segment.to_owned()));
          }
        }
      },
    }
  }
  let single = lines.len() == 1;
  let prefix = if single {
    String::new()
  } else {
    format!("{indent}  ")
  };
  // A line starts at the common indentation when it does not start with a
  // space; without one, nothing would fix where indentation ends.
  let anchored = lines.iter().any(|line| {
    match line.first() {
      Some(Piece::Text(text)) => !text.starts_with(' '),
      Some(Piece::Interpolation(_)) => true,
      None => false,
    }
  });
  // Leading spaces would need `''\ ` to survive indentation stripping on a
  // single line or when every line has them, and trailing blanks are
  // invisible and stripped by editors: such strings stay as they are.
  let leading = single && starts_with_space(&lines[0]);
  let trailing = lines
    .iter()
    .any(|line| matches!(line.last(), Some(Piece::Text(text)) if text.ends_with([' ', '\t'])));
  let blank = lines.iter().all(Vec::is_empty);
  if leading || trailing || !single && !anchored && !blank {
    return None;
  }
  let last = lines.len() - 1;
  let mut output = String::from("''");
  if !single {
    output.push('\n');
  }
  for (number, line) in lines.iter().enumerate() {
    if number > 0 {
      output.push('\n');
    }
    if line.is_empty() {
      continue;
    }
    output.push_str(&prefix);
    for (index, piece) in line.iter().enumerate() {
      let text = match piece {
        Piece::Interpolation(code) => {
          output.push_str(code);
          continue;
        },
        Piece::Text(text) => text,
      };
      let next_is_interpolation = matches!(line.get(index + 1), Some(Piece::Interpolation(_)));
      let ends_string = number == last && index + 1 == line.len();
      encode_indented_text(&mut output, text, next_is_interpolation, ends_string);
    }
  }
  if !single && lines[last].is_empty() {
    output.push_str(indent);
  }
  output.push_str("''");
  Some(output)
}

fn starts_with_space(line: &[Piece]) -> bool {
  matches!(line.first(), Some(Piece::Text(text)) if text.starts_with(' '))
}

/// Writes literal text inside `''...''`, escaping what would end the string,
/// start an interpolation or merge with what follows.
fn encode_indented_text(
  output: &mut String,
  text: &str,
  before_interpolation: bool,
  ends_string: bool,
) {
  let mut characters = text.chars().peekable();
  while let Some(character) = characters.next() {
    let last = characters.peek().is_none();
    match character {
      '\'' if characters.peek() == Some(&'\'') => {
        characters.next();
        output.push_str("'''");
      },
      '\'' if last && ends_string => output.push_str("''\\'"),
      '$' if characters.peek() == Some(&'{') || last && before_interpolation => {
        output.push_str("''$");
      },
      '\r' => output.push_str("''\\r"),
      other => output.push(other),
    }
  }
}
