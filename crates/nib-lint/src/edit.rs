//! Source edits in byte offsets relative to the original text.
//! Pass syntax elements from the same source as the edit.

pub use nib_analysis::syntax::{
  element_trimmed_range,
  first_significant_token,
  last_significant_token,
  trim_range,
  trimmed_range,
};
use nib_analysis::{
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextRange,
    TextSize,
    TokenNode,
    ast::{
      AstNode as _,
      AttributeEntry,
      AttributeSet,
      BinaryOperation,
      BinaryOperator,
      Expression,
      LetIn,
      Select,
      UnaryOperation,
      UnaryOperator,
    },
  },
  syntax::is_comment,
};

use crate::TextEdit;

/// Applies edits and reparses with the requested pipe operator setting.
///
/// Returns `None` for invalid edits, unchanged text or syntax errors.
/// Existing validation errors may remain only on untouched ranges.
#[must_use]
pub fn checked(
  text: &str,
  edits: &[TextEdit],
  pipe_operators: bool,
) -> Option<nib_analysis::Parsed> {
  let result = apply(text, edits)?;
  if result == text {
    return None;
  }
  let parsed = nib_analysis::Parsed::new(result.into(), pipe_operators);
  if crate::rules::has_syntax_errors(&parsed) {
    return None;
  }
  if !parsed.document().is_valid() {
    // An unrelated duplicate key shouldn't disable all actions. Only carry
    // errors through untouched spans, accounting for edits before them.
    let before = nib_analysis::Parsed::new(text.into(), pipe_operators);
    let unchanged = before
      .document()
      .diagnostics()
      .iter()
      .filter_map(|diagnostic| {
        let range = diagnostic.range();
        let mut start = range.start().as_usize();
        for edit in edits {
          if edit.range.end() <= range.start() {
            start = start - edit.range.len().as_usize() + edit.replacement.len();
          } else if edit.range.start() < range.end() {
            return None;
          }
        }
        Some((
          diagnostic.kind(),
          span(start, start + range.len().as_usize()),
        ))
      })
      .collect::<Vec<_>>();
    if parsed
      .document()
      .diagnostics()
      .iter()
      .any(|d| !unchanged.contains(&(d.kind(), d.range())))
    {
      return None;
    }
  }
  Some(parsed)
}

/// Applies all edits against the original `text` without parsing the result.
///
/// Returns `None` for invalid UTF-8 ranges, overlapping edits or edits
/// that start at the same byte. See [`TextEdit::overlaps`].
#[must_use]
pub fn apply(text: &str, edits: &[TextEdit]) -> Option<String> {
  let sorted = validated(text, edits)?;
  let mut output = String::with_capacity(text.len());
  let mut cursor = 0;
  for edit in sorted {
    output.push_str(&text[cursor..edit.range.start().as_usize()]);
    output.push_str(&edit.replacement);
    cursor = edit.range.end().as_usize();
  }
  output.push_str(&text[cursor..]);
  Some(output)
}

pub(crate) fn validated<'a>(text: &str, edits: &'a [TextEdit]) -> Option<Vec<&'a TextEdit>> {
  let mut sorted = edits.iter().collect::<Vec<_>>();
  sorted.sort_unstable_by_key(|edit| edit.range.start());
  let mut previous: Option<&TextEdit> = None;
  for &edit in &sorted {
    text.get(edit.range.start().as_usize()..edit.range.end().as_usize())?;
    if previous.is_some_and(|other| other.overlaps(edit)) {
      return None;
    }
    previous = Some(edit);
  }
  Some(sorted)
}

/// Replaces the trimmed range of `node` with `replacement`.
#[must_use]
pub fn replace_node(node: Node<'_, '_>, replacement: impl Into<String>) -> TextEdit {
  TextEdit::replace(trimmed_range(node), replacement)
}

/// Returns the trimmed source text of `node`.
///
/// # Panics
///
/// Panics if the accessed source ranges are invalid for `source`.
#[must_use]
pub fn trimmed_text<'src>(source: &'src str, node: Node<'_, '_>) -> &'src str {
  let range = trimmed_range(node);
  &source[range.start().as_usize()..range.end().as_usize()]
}

/// Deletes a binding, inherited name or list item.
///
/// Removes whole lines for a standalone entry, including a trailing `#`
/// comment. Inline entries take adjacent whitespace when possible.
///
/// # Panics
///
/// Panics if the accessed source ranges are invalid for `source`.
#[must_use]
pub fn remove_entry(source: &str, element: Element<'_, '_>) -> TextEdit {
  let range = element_trimmed_range(element);
  let (start, end) = (range.start().as_usize(), range.end().as_usize());
  // A trailing `#` comment describes the entry on its line, so it goes too.
  let after = source[end..line_end(source, end)].trim_start();
  if starts_line(source, start) && (after.is_empty() || after.starts_with('#')) {
    return TextEdit::delete(whole_lines(source, start, end));
  }
  let (first, last) = match element {
    Element::Token(token) => (Some(token), Some(token)),
    Element::Node(node) => (first_significant_token(node), last_significant_token(node)),
  };
  let previous = first.and_then(TokenNode::prev_token);
  let next = last.and_then(TokenNode::next_token);
  if let Some(previous) = previous
    && previous.kind() == SyntaxKind::Whitespace
    && !previous
      .prev_token()
      .is_some_and(|token| token.kind().is_trivia())
  {
    return TextEdit::delete(TextRange::new(previous.range().start(), range.end()));
  }
  if let Some(next) = next
    && next.kind() == SyntaxKind::Whitespace
  {
    return TextEdit::delete(TextRange::new(range.start(), next.range().end()));
  }
  TextEdit::delete(range)
}

/// Inserts `entry` before the target and its leading comments.
///
/// Preserves indentation, blank lines and inline layout. Returns `None`
/// if the target lacks a significant token or a required preceding gap.
///
/// # Panics
///
/// Panics if the accessed source ranges are invalid for `source`.
#[must_use]
pub fn insert_before_entry(source: &str, before: Node<'_, '_>, entry: &str) -> Option<TextEdit> {
  let mut first = first_significant_token(before)?;
  for token in std::iter::successors(first.prev_token(), |t| t.prev_token()) {
    if token.kind() == SyntaxKind::Whitespace {
      continue;
    }
    if !is_comment(token.kind()) || !starts_own_line(token) {
      break;
    }
    first = token;
  }
  let pos = first.range().start();
  let indent = &source[line_start(source, pos.as_usize())..pos.as_usize()];
  if !indent.trim().is_empty() {
    return Some(TextEdit::insert(pos, format!("{entry} ")));
  }
  let gap = first.prev_token()?.text();
  let newline = if gap.contains("\r\n") { "\r\n" } else { "\n" };
  let blank = if gap.matches('\n').count() > 1 {
    newline
  } else {
    ""
  };
  Some(TextEdit::insert(
    pos,
    format!("{entry}{newline}{blank}{indent}"),
  ))
}

/// Inserts a binding or `inherit`, including its semicolon, after `after`.
///
/// Starts a matching line after any trailing `#` comment. Uses a space
/// when another entry follows on the same line.
///
/// # Panics
///
/// Panics if the accessed source ranges are invalid for `source`.
#[must_use]
pub fn insert_after_entry(source: &str, after: Node<'_, '_>, entry: &str) -> TextEdit {
  let range = trimmed_range(after);
  let (start, end) = (range.start().as_usize(), range.end().as_usize());
  let line_end = line_end(source, end);
  let rest = source[end..line_end].trim_start();
  if rest.is_empty() || rest.starts_with('#') {
    let indent = &source[line_start(source, start)..start];
    let indent = &indent[..indent.len() - indent.trim_start().len()];
    return TextEdit::insert(size(line_end), format!("\n{indent}{entry}"));
  }
  TextEdit::insert(range.end(), format!(" {entry}"))
}

/// Appends a binding or `inherit`, including its semicolon, to `set`.
///
/// Returns `None` for recursive sets or when an empty set lacks delimiters
/// or contains comments.
///
/// # Panics
///
/// Panics if the accessed source ranges are invalid for `source`.
#[must_use]
pub fn insert_entry(source: &str, set: AttributeSet<'_, '_>, entry: &str) -> Option<TextEdit> {
  if nib_analysis::syntax::is_recursive_set(set) {
    return None;
  }
  if let Some(last) = set.entries().last() {
    return Some(insert_after_entry(source, entry_node(last), entry));
  }
  let open = first_significant_token(set.syntax())?;
  let close = last_significant_token(set.syntax())?;
  let inside = TextRange::new(open.range().end(), close.range().start());
  if !source[inside.start().as_usize()..inside.end().as_usize()]
    .trim()
    .is_empty()
  {
    return None;
  }
  Some(TextEdit::replace(inside, format!(" {entry} ")))
}

/// Returns the node of a binding or `inherit`.
#[must_use]
pub fn entry_node<'doc, 'src>(entry: AttributeEntry<'doc, 'src>) -> Node<'doc, 'src> {
  match entry {
    AttributeEntry::Binding(binding) => binding.syntax(),
    AttributeEntry::Inherit(inherit) => inherit.syntax(),
  }
}

/// Removes the `let … in` prefix and keeps the body.
///
/// Returns `None` if the prefix or body cannot be located or removal would
/// discard a comment on its own line.
#[must_use]
pub fn unwrap_let(let_in: LetIn<'_, '_>) -> Option<TextEdit> {
  let let_token = let_in.let_token()?;
  let start = let_token.range().start();
  let body = first_significant_token(let_in.body()?.syntax())?;
  let end = body.range().start();
  // Comments trailing a binding go with it, as in `remove_entry`; comments
  // on their own lines would be lost.
  let has_own_line_comment = std::iter::successors(Some(let_token), |token| token.next_token())
    .take_while(|token| token.range().start() < end)
    .filter(|token| token.range().end() <= end)
    .filter(|token| is_comment(token.kind()))
    .any(starts_own_line);
  (!has_own_line_comment).then(|| TextEdit::delete(TextRange::new(start, end)))
}

fn starts_own_line(token: TokenNode<'_, '_>) -> bool {
  for previous in std::iter::successors(token.prev_token(), |token| token.prev_token()) {
    if previous.kind() != SyntaxKind::Whitespace {
      return false;
    }
    if previous.text().contains('\n') {
      return true;
    }
  }
  true
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Associativity {
  Left,
  Right,
  None,
}

// Atoms bind tightest, functions and control expressions loosest.
fn precedence(node: Node<'_, '_>) -> i8 {
  let Some(expression) = Expression::cast(node) else {
    return i8::MAX;
  };
  match expression {
    Expression::Select(_) => 14,
    Expression::Apply(_) => 13,
    Expression::Unary(unary) => {
      match unary.operator() {
        Some(UnaryOperator::Negate) => 12,
        Some(UnaryOperator::Not) => 7,
        None => i8::MAX,
      }
    },
    Expression::HasAttribute(_) => 11,
    Expression::Binary(binary) => {
      binary
        .operator()
        .map_or(i8::MAX, |operator| binary_precedence(operator).0)
    },
    Expression::IfThenElse(_)
    | Expression::Assert(_)
    | Expression::With(_)
    | Expression::Lambda(_)
    | Expression::LetIn(_) => -1,
    _ => 15,
  }
}

const fn binary_precedence(operator: BinaryOperator) -> (i8, Associativity) {
  match operator {
    BinaryOperator::Concatenate => (10, Associativity::Right),
    BinaryOperator::Multiply | BinaryOperator::Divide => (9, Associativity::Left),
    BinaryOperator::Add | BinaryOperator::Subtract => (8, Associativity::Left),
    BinaryOperator::Update => (6, Associativity::Right),
    BinaryOperator::Less
    | BinaryOperator::Greater
    | BinaryOperator::LessEqual
    | BinaryOperator::GreaterEqual => (5, Associativity::None),
    BinaryOperator::Equal | BinaryOperator::NotEqual => (4, Associativity::None),
    BinaryOperator::And => (3, Associativity::Left),
    BinaryOperator::Or => (2, Associativity::Left),
    BinaryOperator::Implication => (1, Associativity::Right),
    BinaryOperator::PipeInto => (0, Associativity::Left),
    BinaryOperator::PipeFrom => (0, Associativity::Right),
  }
}

/// Whether prefixing a logical negation requires parentheses.
#[must_use]
pub fn needs_negation_parentheses(expression: Node<'_, '_>) -> bool {
  precedence(expression) < 7
}

/// Whether `expression` needs parentheses to replace `slot` in `parent`.
#[must_use]
pub fn needs_parentheses(
  expression: Node<'_, '_>,
  parent: Node<'_, '_>,
  slot: Node<'_, '_>,
) -> bool {
  let strength = precedence(expression);
  let is_first = parent.child_nodes().next() == Some(slot);
  match parent.kind() {
    SyntaxKind::BinaryOperation => {
      let Some(operator) = BinaryOperation::cast(parent).and_then(BinaryOperation::operator) else {
        return false;
      };
      let (required, associativity) = binary_precedence(operator);
      let keeps_side = match associativity {
        Associativity::Left => is_first,
        Associativity::Right => !is_first,
        Associativity::None => false,
      };
      strength < required || (strength == required && !keeps_side)
    },
    SyntaxKind::UnaryOperation => {
      let required = match UnaryOperation::cast(parent).and_then(UnaryOperation::operator) {
        Some(UnaryOperator::Negate) => 12,
        _ => 7,
      };
      strength < required
    },
    SyntaxKind::HasAttribute => is_first && strength <= 11,
    SyntaxKind::Apply => {
      if is_first {
        strength < 13
      } else {
        strength < 14
      }
    },
    SyntaxKind::Select => {
      if is_first {
        // `(a.b).c` is `a.b.c`, but `(a.b or x).c` is not `a.b or x.c`.
        let plain_select =
          Select::cast(expression).is_some_and(|select| select.or_token().is_none());
        strength < 15 && !plain_select
      } else {
        strength < 14
      }
    },
    SyntaxKind::List => strength < 14,
    _ => false,
  }
}

/// Byte offset immediately after the preceding newline, or zero.
///
/// # Panics
///
/// Panics if `offset` is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn line_start(source: &str, offset: usize) -> usize {
  source[..offset].rfind('\n').map_or(0, |index| index + 1)
}

/// Byte offset of the first line feed at or after `offset`, or the text length.
///
/// # Panics
///
/// Panics if `offset` is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn line_end(source: &str, offset: usize) -> usize {
  source[offset..]
    .find('\n')
    .map_or(source.len(), |index| offset + index)
}

/// Whether only whitespace precedes `offset` on its line.
///
/// # Panics
///
/// Panics if `offset` is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn starts_line(source: &str, offset: usize) -> bool {
  source[line_start(source, offset)..offset].trim().is_empty()
}

/// Spans the lines containing `start` through `end`, including the final
/// newline.
///
/// # Panics
///
/// Panics if either offset is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn whole_lines(source: &str, start: usize, end: usize) -> TextRange {
  let last = line_end(source, end);
  let through = if last < source.len() { last + 1 } else { last };
  span(line_start(source, start), through)
}

/// Advances past spaces and tabs starting at `offset`.
///
/// # Panics
///
/// Panics if `offset` is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn skip_horizontal(source: &str, offset: usize) -> usize {
  offset
    + source[offset..]
      .chars()
      .take_while(|character| matches!(character, ' ' | '\t'))
      .count()
}

/// Moves back over spaces and tabs immediately before `offset`.
///
/// # Panics
///
/// Panics if `offset` is out of bounds or splits a UTF-8 character.
#[must_use]
pub fn skip_horizontal_back(source: &str, offset: usize) -> usize {
  offset
    - source[..offset]
      .chars()
      .rev()
      .take_while(|character| matches!(character, ' ' | '\t'))
      .count()
}

/// Builds a byte range, clamping each offset to [`u32::MAX`].
#[must_use]
pub fn span(start: usize, end: usize) -> TextRange {
  TextRange::new(size(start), size(end))
}

/// Converts a byte offset to [`TextSize`], saturating at [`u32::MAX`].
#[must_use]
pub fn size(offset: usize) -> TextSize {
  TextSize::new(u32::try_from(offset).unwrap_or(u32::MAX))
}

#[cfg(test)]
mod tests {
  use nib_analysis::nixon::{TextRange, TextSize};

  use super::*;

  fn range(start: u32, end: u32) -> TextRange {
    TextRange::new(TextSize::new(start), TextSize::new(end))
  }

  #[test]
  fn validation_tracks_existing_errors_through_edits() {
    let text = "{ a = 1; b = 2; b = 3; }";
    assert!(checked(text, &[TextEdit::replace(range(2, 3), "longer")], false).is_some());
    assert!(checked(text, &[TextEdit::replace(range(2, 3), "b")], false).is_none());
    assert!(checked(text, &[TextEdit::delete(range(2, 3))], false).is_none());
  }

  #[test]
  fn applies_disjoint_and_touching_edits() {
    let edits = [
      TextEdit::replace(range(4, 5), "c"),
      TextEdit::delete(range(0, 2)),
      TextEdit::insert(TextSize::new(2), "x"),
    ];
    assert_eq!(apply("a.b = 1;", &edits).as_deref(), Some("xb c 1;"));
  }

  #[test]
  fn rejects_edits_starting_at_one_offset() {
    let insert_and_delete = [
      TextEdit::insert(TextSize::new(0), "a = { "),
      TextEdit::delete(range(0, 2)),
    ];
    assert_eq!(apply("a.b = 1;", &insert_and_delete), None);
    let two_inserts = [
      TextEdit::insert(TextSize::new(1), "x"),
      TextEdit::insert(TextSize::new(1), "y"),
    ];
    assert_eq!(apply("ab", &two_inserts), None);
  }

  #[test]
  fn rejects_overlapping_and_out_of_bounds_edits() {
    let overlapping = [TextEdit::delete(range(0, 3)), TextEdit::delete(range(2, 4))];
    assert_eq!(apply("abcdef", &overlapping), None);
    assert_eq!(apply("ab", &[TextEdit::delete(range(1, 9))]), None);
    assert_eq!(apply("ü", &[TextEdit::delete(range(0, 1))]), None);
  }
}
