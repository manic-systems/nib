//! Type signatures in RFC 145 doc comments and legacy Nixpkgs comments.

use nixon::{
  ElementId,
  Node,
  SyntaxKind,
  ast::{AstNode as _, Binding},
};

use super::{model::Type, text::parse_signature};
use crate::{Db, SourceFile, parse, syntax::leading_comment};

/// Returns the declared type of the binding whose value is `node`, or of the
/// file when `node` is its root.
#[must_use]
pub fn declared_type(db: &dyn Db, file: SourceFile, node: ElementId) -> Option<Type> {
  let parsed = parse(db, file);
  let value = parsed.document().element(node)?.as_node()?;
  let parent = value.parent()?;
  if parent == parsed.root() {
    return file_signature(value);
  }
  let binding = Some(parent).filter(|parent| {
    Binding::cast(*parent)
      .and_then(Binding::value)
      .is_some_and(|bound| bound.syntax() == value)
  })?;
  binding_signature(binding)
}

// RFC 145 documents a file by the comment before its expression. A legacy
// comment there can be about anything, such as the licence.
fn file_signature(root: Node<'_, '_>) -> Option<Type> {
  signature_in(leading_comment(root, false)?.text(), false)
}

/// Returns the type the doc comment of `binding` declares.
#[must_use]
pub fn binding_signature(binding: Node<'_, '_>) -> Option<Type> {
  let comment = leading_comment(binding, true)?;
  signature_in(comment.text(), comment.kind() == SyntaxKind::BlockComment)
}

/// Extracts a signature such as `map :: (a -> b) -> [a] -> [b]`.
///
/// Uses the first fenced block under `# Type`, or the section text up
/// to the next heading. Legacy comments use the `Type:` paragraph.
#[must_use]
pub fn signature_text(comment: &str, legacy: bool) -> Option<String> {
  let text = crate::syntax::render_comment(comment);
  if legacy {
    return legacy_section(&text);
  }
  let mut lines = text.lines().skip_while(|line| !is_type_heading(line));
  lines.next()?;
  let mut fenced = false;
  let mut collected = Vec::new();
  for line in lines {
    let trimmed = line.trim();
    if trimmed.starts_with("```") {
      if fenced {
        break;
      }
      fenced = true;
      collected.clear();
      continue;
    }
    if !fenced && trimmed.starts_with('#') {
      break;
    }
    // A `#` remark after part of a signature explains it.
    let code = trimmed.split_once('#').map_or(trimmed, |(code, _)| code);
    collected.push(code.trim());
  }
  let joined = collected.join(" ");
  let joined = joined.trim();
  (!joined.is_empty()).then(|| joined.to_owned())
}

/// Parses the comment's signature, returning `None` if absent or malformed.
#[must_use]
pub fn signature_in(comment: &str, legacy: bool) -> Option<Type> {
  parse_signature(&signature_text(comment, legacy)?)
}

fn is_type_heading(line: &str) -> bool {
  let line = line.trim();
  let heading = line.trim_start_matches('#');
  heading.len() < line.len() && heading.trim() == "Type"
}

// Legacy sections end at a blank line or the next Name: heading.
fn legacy_section(text: &str) -> Option<String> {
  let start = text
    .lines()
    .position(|line| line.trim_start().starts_with("Type:"))?;
  let mut collected = Vec::new();
  for (index, line) in text.lines().enumerate().skip(start) {
    let line = line.trim();
    let line = if index == start {
      line.trim_start_matches("Type:").trim()
    } else {
      line
    };
    let section = line.split_once(':').is_some_and(|(name, rest)| {
      index > start
        && !rest.starts_with(':')
        && !name.is_empty()
        && name.chars().all(char::is_alphabetic)
        && name.starts_with(char::is_uppercase)
    });
    if (line.is_empty() && !collected.is_empty()) || section {
      break;
    }
    if !line.is_empty() {
      collected.push(line);
    }
  }
  let joined = collected.join(" ");
  (!joined.is_empty()).then_some(joined)
}

#[cfg(test)]
mod tests {
  use std::path::PathBuf;

  use nixon::{Element, SyntaxKind};

  use super::{binding_signature, signature_text};
  use crate::{Database, parse, syntax::leading_comment, workspace::nix_files};

  // NIB_NIXPKGS=~/nixpkgs cargo test -p nib-analysis -- --ignored --nocapture
  // lib_coverage
  #[test]
  #[ignore = "needs a nixpkgs checkout in NIB_NIXPKGS"]
  fn lib_coverage() {
    let Some(root) = std::env::var_os("NIB_NIXPKGS").map(PathBuf::from) else {
      return;
    };
    let db = Database::new();
    let (mut sections, mut parsed, mut failed) = (0_usize, 0_usize, Vec::new());
    for path in nix_files(&root.join("lib")).flatten() {
      let file = crate::Db::load(&db, &path);
      let tree = parse(&db, file);
      for binding in tree
        .root()
        .descendants()
        .filter_map(Element::as_node)
        .filter(|node| node.kind() == SyntaxKind::Binding)
      {
        let Some(comment) = leading_comment(binding, true) else {
          continue;
        };
        let legacy = comment.kind() == SyntaxKind::BlockComment;
        let Some(text) = signature_text(comment.text(), legacy) else {
          continue;
        };
        sections += 1;
        if binding_signature(binding).is_some() {
          parsed += 1;
        } else {
          failed.push(text);
        }
      }
    }
    for text in &failed {
      println!("unparsed: {text}");
    }
    println!("lib signatures: {parsed} of {sections} parse");
    assert!(parsed * 10 >= sections * 9, "{parsed} of {sections}");
  }
}
