//! Bash syntax with byte ranges in the original script.

use std::{collections::BTreeSet, ops::Range};

use tree_sitter::{Node, Parser, Tree};

pub(crate) fn parse(text: &str) -> Option<Tree> {
  let mut parser = Parser::new();
  parser
    .set_language(&tree_sitter_bash::LANGUAGE.into())
    .ok()?;
  parser.parse(text, None)
}

/// Parses a setup hook, tolerating Nixpkgs placeholders such as
/// `@interpreter@`.
///
/// On syntax errors, retries with equal-width identifiers. Keeps the original
/// tree if the retry fails or still has errors. Returns `None` if the initial
/// parse produces no tree.
#[must_use]
pub fn parse_hook(text: &str) -> Option<Tree> {
  let tree = parse(text)?;
  if !tree.root_node().has_error() || !text.contains('@') {
    return Some(tree);
  }
  let mut bytes = text.as_bytes().to_vec();
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'@' {
      let mut end = i + 1;
      while bytes
        .get(end)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
      {
        end += 1;
      }
      if end > i + 1 && bytes.get(end) == Some(&b'@') {
        bytes[i] = b'_';
        bytes[end] = b'_';
        i = end;
      }
    }
    i += 1;
  }
  let masked = std::str::from_utf8(&bytes).ok()?;
  if masked != text
    && let Some(retry) = parse(masked)
    && !retry.root_node().has_error()
  {
    return Some(retry);
  }
  Some(tree)
}

/// Visits `root` and its descendants in preorder.
/// A false `descend` result skips the children but still yields the node.
pub fn nodes<'a>(
  root: Node<'a>,
  descend: impl Fn(Node<'a>) -> bool,
) -> impl Iterator<Item = Node<'a>> {
  let mut cursor = root.walk();
  let mut done = false;
  std::iter::from_fn(move || {
    if done {
      return None;
    }
    let node = cursor.node();
    if !descend(node) || !cursor.goto_first_child() {
      while !cursor.goto_next_sibling() {
        if !cursor.goto_parent() {
          done = true;
          break;
        }
      }
    }
    Some(node)
  })
}

/// Returns the unquoted word if its literal value is a single source slice.
#[must_use]
pub fn literal<'a>(text: &'a str, node: Node<'_>) -> Option<&'a str> {
  let node = if node.kind() == "command_name" {
    node.named_child(0)?
  } else {
    node
  };
  let raw = text.get(node.byte_range())?;
  match node.kind() {
    "word" | "number" if node.named_child_count() == 0 && !raw.contains('\\') => Some(raw),
    "raw_string" => raw.strip_prefix('\'')?.strip_suffix('\''),
    "string"
      if !raw.contains('\\')
        && node
          .named_children(&mut node.walk())
          .all(|c| c.kind() == "string_content") =>
    {
      raw.strip_prefix('"')?.strip_suffix('"')
    },
    _ => None,
  }
}

/// A word in a command, before any expansions.
pub struct Word<'a> {
  pub(crate) range: Range<usize>,
  pub(crate) raw:   &'a str,
  /// Unquoted value when known literally.
  pub literal:      Option<&'a str>,
}

impl<'a> Word<'a> {
  fn read(text: &'a str, node: Node<'_>) -> Self {
    Self {
      range:   node.byte_range(),
      raw:     &text[node.byte_range()],
      literal: literal(text, node),
    }
  }
}

/// A simple command without redirects or leading environment assignments.
pub struct Command<'a> {
  /// Command word.
  pub name: Word<'a>,
  /// Positional arguments, including dynamic words.
  pub args: Vec<Word<'a>>,
}

impl<'a> Command<'a> {
  // stdenv's concatTo takes an output name, then input variable names
  // with optional defaults. A computed input cannot establish absence.
  pub(crate) fn concat_inputs(&self) -> impl Iterator<Item = Option<&'a str>> + '_ {
    self.args.iter().skip(1).map(|word| {
      word
        .literal
        .map(|s| s.split_once('=').map_or(s, |(key, _)| key))
    })
  }

  /// Reads a named command with no syntax errors in its subtree.
  ///
  /// # Panics
  ///
  /// Panics if a command word cannot be sliced from `text`.
  #[must_use]
  pub fn read(text: &'a str, node: Node<'_>) -> Option<Self> {
    if node.kind() != "command" || node.has_error() {
      return None;
    }
    let name = Word::read(text, node.child_by_field_name("name")?);
    let args = node
      .children_by_field_name("argument", &mut node.walk())
      .map(|n| Word::read(text, n))
      .collect();
    Some(Self { name, args })
  }
}

/// Shell references shared by phase scripts and setup functions.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct Usage {
  /// Direct arguments to `runHook` and `runOneHook`.
  pub hooks:            BTreeSet<String>,
  /// Expanded parameters and variables passed by name.
  pub reads:            BTreeSet<String>,
  pub(crate) calls:     BTreeSet<String>,
  pub(crate) uncertain: bool,
}

impl Usage {
  // A projected script must validate words against its Nix source map.
  // Return single-argument runHook calls for the phase ordering check.
  pub(crate) fn record<'a>(
    &mut self,
    cmd: &Command<'a>,
    literal: impl Fn(&Word<'a>) -> Option<&'a str>,
  ) -> Option<&'a str> {
    let Some(name) = literal(&cmd.name) else {
      self.uncertain |= !cmd.name.raw.trim_matches('"').starts_with("$out/");
      return None;
    };
    self.calls.insert(name.to_owned());
    match name {
      "concatTo" => {
        for key in cmd.concat_inputs() {
          if let Some(key) = key {
            self.reads.insert(key.to_owned());
          } else {
            self.uncertain = true;
          }
        }
      },
      "runHook" | "runOneHook" => {
        if let Some(hook) = cmd.args.first().and_then(literal) {
          self.hooks.insert(hook.to_owned());
          return (name == "runHook" && cmd.args.len() == 1).then_some(hook);
        }
        self.uncertain = true;
      },
      "eval" | "source" | "." | "alias" | "command" => self.uncertain = true,
      _ => {},
    }
    None
  }

  // Literal hook targets replace the dispatcher's internal eval.
  pub(crate) fn targets(&self) -> impl Iterator<Item = &String> {
    self
      .calls
      .iter()
      .filter(|name| !matches!(name.as_str(), "runHook" | "runOneHook"))
      .chain(&self.hooks)
  }
}

/// Variable name in a parameter expansion, excluding any array subscript.
///
/// # Panics
///
/// Panics if the name range cannot be sliced from `text`.
#[must_use]
pub fn parameter<'a>(text: &'a str, node: Node<'_>) -> Option<&'a str> {
  if !matches!(node.kind(), "expansion" | "simple_expansion") {
    return None;
  }
  let mut key = node.named_child(0)?;
  if key.kind() == "subscript" {
    key = key.child_by_field_name("name")?;
  }
  (key.kind() == "variable_name").then(|| &text[key.byte_range()])
}

/// Returns the name and array node of a `name+=(...)` assignment.
/// Indexed writes and replacement assignments do not register hooks.
///
/// # Panics
///
/// Panics if the matched name range cannot be sliced from `text`.
#[must_use]
pub fn appended_array<'s, 't>(text: &'s str, node: Node<'t>) -> Option<(&'s str, Node<'t>)> {
  if node.kind() != "variable_assignment" {
    return None;
  }
  let name = node.child_by_field_name("name")?;
  let value = node.child_by_field_name("value")?;
  (name.kind() == "variable_name"
    && value.kind() == "array"
    && text.get(name.end_byte()..value.start_byte()) == Some("+="))
  .then(|| (&text[name.byte_range()], value))
}
