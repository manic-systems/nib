//! `# nib: ignore` covers diagnostics starting on the same line or, for a
//! standalone comment, the next line. `ignore-file` covers the whole file.
//! Both accept a bracketed rule list. `# deadnix: skip` covers dead code
//! on the next line. Syntax diagnostics always survive.

use std::collections::HashMap;

use nib_analysis::{
  LineIndex,
  Parsed,
  PositionEncoding,
  nixon::{Element, SyntaxKind, TextSize},
};

use crate::{Category, Diagnostic, RuleMeta};

// An omitted list matches every rule.
type Rules = Option<Vec<String>>;

#[derive(Debug, Default)]
pub(crate) struct Suppressions {
  file:    Vec<Rules>,
  lines:   HashMap<u32, Vec<Rules>>,
  deadnix: Vec<u32>,
}

enum Directive {
  Ignore(Rules),
  IgnoreFile(Rules),
  DeadnixSkip,
}

impl Suppressions {
  pub(crate) fn collect(parsed: &Parsed, line_index: &LineIndex) -> Self {
    let mut suppressions = Self::default();
    let source = parsed.text();
    for element in parsed.root().descendants() {
      let Element::Token(token) = element else {
        continue;
      };
      if token.kind() != SyntaxKind::LineComment {
        continue;
      }
      let Some(directive) = parse_directive(token.text()) else {
        continue;
      };
      let line = line_of(line_index, source, token.range().start());
      let alone = line_index
        .line_start(line)
        .and_then(|start| source.get(start.as_usize()..token.range().start().as_usize()))
        .is_some_and(|before| before.trim().is_empty());
      match directive {
        Directive::Ignore(rules) => {
          if alone {
            suppressions
              .lines
              .entry(line + 1)
              .or_default()
              .push(rules.clone());
          }
          suppressions.lines.entry(line).or_default().push(rules);
        },
        Directive::IgnoreFile(rules) => suppressions.file.push(rules),
        Directive::DeadnixSkip => suppressions.deadnix.push(line + 1),
      }
    }
    suppressions
  }

  pub(crate) fn suppresses(&self, diagnostic: &Diagnostic, meta: &RuleMeta, line: u32) -> bool {
    if meta.is_syntax() {
      return false;
    }
    let matches = |rules: &Rules| {
      rules
        .as_ref()
        .is_none_or(|rules| rules.iter().any(|rule| rule == diagnostic.rule))
    };
    self.file.iter().any(matches)
      || self
        .lines
        .get(&line)
        .is_some_and(|entries| entries.iter().any(matches))
      || (meta.category == Category::DeadCode && self.deadnix.contains(&line))
  }
}

pub(crate) fn line_of(line_index: &LineIndex, source: &str, offset: TextSize) -> u32 {
  line_index
    .position(source, offset, PositionEncoding::Utf8)
    .line
}

pub(crate) fn is_deadnix_skip(comment: &str) -> bool {
  comment
    .strip_prefix('#')
    .map(str::trim)
    .and_then(|body| body.strip_prefix("deadnix:"))
    .is_some_and(|rest| rest.trim() == "skip")
}

fn parse_directive(comment: &str) -> Option<Directive> {
  if is_deadnix_skip(comment) {
    return Some(Directive::DeadnixSkip);
  }
  let rest = comment
    .strip_prefix('#')?
    .trim()
    .strip_prefix("nib:")?
    .trim_start();
  if let Some(rest) = rest.strip_prefix("ignore-file") {
    return parse_rules(rest).map(Directive::IgnoreFile);
  }
  let rest = rest.strip_prefix("ignore")?;
  parse_rules(rest).map(Directive::Ignore)
}

// A reason can follow the optional rule list.
fn parse_rules(rest: &str) -> Option<Rules> {
  if let Some(list) = rest.strip_prefix('[') {
    let (list, _) = list.split_once(']')?;
    let rules = list
      .split(',')
      .map(str::trim)
      .filter(|rule| !rule.is_empty())
      .map(str::to_owned)
      .collect();
    return Some(Some(rules));
  }
  // `ignore` must stand alone, so `# nib: ignored` is just a comment.
  (rest.is_empty() || rest.starts_with(char::is_whitespace)).then_some(None)
}
