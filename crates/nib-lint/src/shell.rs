//! Project Bash phases without running scripts or evaluating interpolations.

use std::{cell::OnceCell, collections::BTreeSet};

use nib_analysis::{
  nixon::{
    TextRange,
    TextSize,
    ast::{AstNode as _, StringExpression},
  },
  string::{self, Part},
};

use crate::bash::{self, Command, Word};

// Only literal bytes map back to editable source. Escapes and placeholders
// for Nix expressions have no direct mapping.
#[derive(Default)]
pub(crate) struct Script {
  pub(crate) text: String,
  origins:         Vec<u32>,
  expressions:     Vec<(usize, nib_analysis::nixon::ElementId)>,
  tree:            OnceCell<Option<tree_sitter::Tree>>,
  facts:           OnceCell<Facts>,
}

impl Script {
  pub(crate) fn project(string: StringExpression<'_, '_>) -> Option<Self> {
    // Keep an incomplete or generated phase from dominating editor latency.
    if string.syntax().range().len().as_usize() > 128 * 1024 {
      return None;
    }
    let mut script = Self::default();
    for part in string::decode(string)? {
      match part {
        Part::Interpolation(expr) => {
          script
            .expressions
            .push((script.text.len(), expr.expression()?.syntax().id()));
          script.synthetic("__nib_expr__");
        },
        Part::Literal { text, start } => {
          script.text.push_str(text);
          script
            .origins
            .extend(start..start + u32::try_from(text.len()).ok()?);
        },
        Part::Escape(text) => script.synthetic(text),
      }
    }
    Some(script)
  }

  fn synthetic(&mut self, text: &str) {
    self.text.push_str(text);
    self.origins.resize(self.text.len(), u32::MAX);
  }

  pub(crate) fn expression(&self, offset: usize) -> Option<nib_analysis::nixon::ElementId> {
    let index = self
      .expressions
      .binary_search_by_key(&offset, |(p, _)| *p)
      .ok()?;
    Some(self.expressions[index].1)
  }

  pub(crate) fn static_text<'a>(&self, word: &Word<'a>) -> Option<&'a str> {
    self.literal_range(word)?;
    word.literal
  }

  pub(crate) fn literal_range(&self, word: &Word<'_>) -> Option<TextRange> {
    self.source_range(word.range.clone())
  }

  pub(crate) fn cursor(&self, offset: TextSize) -> Option<usize> {
    let pos = offset.get();
    self
      .origins
      .iter()
      .enumerate()
      .find_map(|(i, &byte)| {
        if byte == pos {
          Some(i)
        } else if byte.checked_add(1) == Some(pos) {
          Some(i + 1)
        } else {
          None
        }
      })
      .filter(|&i| self.text.is_char_boundary(i))
  }

  pub(crate) fn source_range(&self, range: std::ops::Range<usize>) -> Option<TextRange> {
    let offsets = self.origins.get(range)?;
    let start = *offsets.first()?;
    let end = start.checked_add(offsets.len().try_into().ok()?)?;
    if offsets.iter().copied().ne(start..end) {
      return None;
    }
    Some(TextRange::new(TextSize::new(start), TextSize::new(end)))
  }

  fn root(&self) -> Option<tree_sitter::Node<'_>> {
    Some(
      self
        .tree
        .get_or_init(|| bash::parse(&self.text))
        .as_ref()?
        .root_node(),
    )
  }

  pub(crate) fn facts(&self) -> &Facts {
    self.facts.get_or_init(|| {
      let mut facts = Facts::default();
      facts.record(self);
      facts
    })
  }

  // Deferred ShellCheck jobs only need text and source mapping.
  pub(crate) fn release_analysis(&mut self) {
    self.expressions.clear();
    self.tree.take();
    self.facts.take();
  }

  // Later commands may see a different directory or modified files.
  pub(crate) fn first_command(&self) -> Option<Command<'_>> {
    let root = self.root()?;
    if root.has_error() {
      return None;
    }
    let first = root
      .named_children(&mut root.walk())
      .find(|n| !n.is_extra())?;
    let name = first.child_by_field_name("name")?;
    if name.start_byte() != first.start_byte() || first.child_by_field_name("redirect").is_some() {
      return None;
    }
    Command::read(&self.text, first)
  }

  // Command checks need a complete, statically readable phase.
  pub(crate) fn commands(&self) -> Option<Vec<Command<'_>>> {
    let root = self.root()?;
    if root.has_error() {
      return None;
    }
    let mut commands = Vec::new();
    for node in bash::nodes(root, |n| {
      !matches!(
        n.kind(),
        "command" | "command_substitution" | "process_substitution" | "heredoc_body"
      )
    }) {
      if node.kind() == "function_definition" {
        return None;
      }
      if let Some(cmd) = Command::read(&self.text, node) {
        if matches!(cmd.name.literal, Some("alias" | "eval" | "source" | ".")) {
          return None;
        }
        commands.push(cmd);
      }
    }
    Some(commands)
  }
}

// Positive evidence is useful even in an incomplete script. Absence of
// calls is only evidence when the command names could all be resolved.
#[derive(Default)]
pub(crate) struct Facts {
  // Only unconditional, top-level statements have a comparable order.
  pub hook_calls:  Vec<(String, TextRange)>,
  pub assignments: Vec<(String, TextRange, bool)>,
  pub has_command: bool,
  pub usage:       bash::Usage,
  pub writes:      BTreeSet<String>,
}

impl Facts {
  pub(crate) fn record(&mut self, script: &Script) {
    let Some(root) = script.root() else {
      self.usage.uncertain = true;
      return;
    };
    let text = &script.text;
    self.usage.uncertain |= root.has_error();
    for node in bash::nodes(root, |_| true) {
      self.usage.uncertain |= node.kind() == "function_definition";
      if let Some(name) = bash::parameter(text, node) {
        self.usage.reads.insert(name.to_owned());
      }
      if node.kind() == "variable_assignment"
        && let Some(name) = node.child_by_field_name("name")
      {
        let key = &text[name.byte_range()];
        self.writes.insert(key.to_owned());
        if node.parent() == Some(root)
          && let Some(range) = script.source_range(name.byte_range())
          && let Some(raw) = text[node.byte_range()]
            .strip_prefix(key)
            .and_then(|s| s.strip_prefix('='))
          && matches!(raw, "" | "\"\"" | "''" | "1" | "true")
        {
          self
            .assignments
            .push((key.to_owned(), range, matches!(raw, "1" | "true")));
        }
      }
      let Some(command) = Command::read(text, node) else {
        continue;
      };
      self.has_command = true;
      if let Some(hook) = self.usage.record(&command, |word| script.static_text(word))
        && node.parent() == Some(root)
        && let Some(range) = script.literal_range(&command.args[0])
      {
        self.hook_calls.push((hook.to_owned(), range));
      }
    }
  }
}
