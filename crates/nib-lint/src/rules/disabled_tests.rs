use std::{fs, path::Path};

use nib_analysis::{
  callee,
  origin,
  resolve::unparenthesise,
  source::Source,
  string::{self, Part},
};

use super::prelude::*;
use crate::{
  build::{Build, Flag},
  edit::{line_end, starts_line, whole_lines},
};

pub(super) mod cargo;
mod go;

const KEY: &str = "disabledTests";

define_rule! {
  UNMATCHABLE_DISABLED_TEST {
    name: "unmatchable-disabled-test",
    summary: "Test exclusion that the test runner cannot match",
    category: Correctness,
    default: On(Warning),
    check: derivation(unmatchable),
  }
}

define_rule! {
  MISSING_DISABLED_TEST {
    name: "missing-disabled-test",
    summary: "Disabled test missing from the local source",
    category: Correctness,
    default: Off(Warning),
    check: derivation(missing),
  }
}

fn unmatchable<'a>(context: &mut Context<'a>, build: &Build<'a>) {
  if go::standard_check(build) {
    go::unmatchable(context, build);
    return;
  }
  for (entry, text) in entries(context, build) {
    let Some(test) = node_id_test(&text) else {
      continue;
    };
    context
      .report(
        trimmed_range(entry.syntax()),
        format!("`{text}` never matches, so it disables nothing"),
      )
      .note("`disabledTests` takes single names, `disabledTestPaths` takes `path.py::Class::test`")
      .fix(Fix::unsafe_(format!("Match `{test}` in any class"), vec![
        replace_node(entry.syntax(), format!("\"{test}\"")),
      ]));
  }
}

fn missing<'a>(context: &mut Context<'a>, build: &Build<'a>) {
  if !build.standard_dispatch()
    || [
      "patchPhase",
      "patches",
      "preUnpack",
      "prePatch",
      "postPatch",
      "preCheck",
    ]
    .iter()
    .any(|k| callee::has_entry(build.drv.attrs, k))
  {
    return;
  }
  if cargo::standard_check(build) {
    cargo::missing(context, build);
    return;
  }
  if go::standard_check(build) {
    go::missing(context, build);
    return;
  }
  let mut candidates = entries(context, build);
  candidates.retain(|(_, text)| node_id_test(text).is_none() && is_plain_name(text));
  // Resolving the root also rejects custom unpacking.
  if candidates.is_empty() || Source::root(context.db, context.file, build.drv).is_none() {
    return;
  }
  // pytest can collect tests outside `sourceRoot`, so read the whole tree.
  let Some(source) = Source::of(context.db, context.file, build.drv) else {
    return;
  };
  let mut text = String::new();
  if walk_files(
    &source.path,
    |name| name == ".git",
    |_| true,
    |name, bytes| {
      text.push_str(name);
      text.push('\n');
      if let Some(bytes) = bytes {
        text.push_str(&String::from_utf8_lossy(bytes));
        text.push('\n');
      }
    },
  )
  .is_none()
  {
    return;
  }
  text.make_ascii_lowercase();
  // Some releases leave their tests out.
  if !text.contains("def test") || inherits_unknown_tests(&text) {
    return;
  }
  for (entry, name) in candidates {
    let lower = name.to_lowercase();
    if text.contains(&lower) || may_be_generated(&lower, &text) {
      continue;
    }
    let edit = remove_entry(context.text(), Element::Node(entry.syntax()));
    context
      .report(
        trimmed_range(entry.syntax()),
        format!("no test in the source matches `{name}`"),
      )
      .note("upstream may have renamed the test")
      .fix(Fix::unsafe_("Remove the entry", vec![edit]));
  }
}

/// Literal entries that reach pytest's `-k` through `pytestCheckHook`.
fn entries<'a>(context: &Context<'a>, build: &Build<'a>) -> Vec<(Expression<'a, 'a>, String)> {
  let branches = lists(context, build, KEY);
  if branches.is_empty() {
    return Vec::new();
  }
  let hooked = build
    .hooks()
    .native_inputs
    .iter()
    .any(|input| input.rsplit('.').next() == Some("pytestCheckHook"));
  if !hooked || build.blocked_reader(KEY).is_some() {
    return Vec::new();
  }
  branches
    .into_iter()
    .flat_map(|branch| branch.list.items())
    .filter_map(|item| Some((item, flag_text(item.syntax())?)))
    .collect()
}

struct Branch<'a> {
  list:        List<'a, 'a>,
  conditional: bool,
}

// Keep list boundaries in source order: a flag must not consume an argument
// from a different conditional branch.
fn lists<'a>(context: &Context<'a>, build: &Build<'a>, key: &str) -> Vec<Branch<'a>> {
  let Some(value) = callee::binding(build.drv.attrs, key).and_then(Binding::value) else {
    return Vec::new();
  };
  let mut result = Vec::new();
  let mut stack = vec![(value, false)];
  while let Some((value, conditional)) = stack.pop() {
    match Expression::cast(unparenthesise(value.syntax())) {
      Some(Expression::List(list)) => {
        result.push(Branch { list, conditional });
      },
      Some(Expression::LetIn(expr)) => {
        if let Some(body) = expr.body() {
          stack.push((body, conditional));
        }
      },
      Some(Expression::With(with)) => {
        if let Some(body) = with.body() {
          stack.push((body, conditional));
        }
      },
      Some(Expression::Binary(op)) if op.operator() == Some(BinaryOperator::Concatenate) => {
        if let Some(right) = op.right() {
          stack.push((right, conditional));
        }
        if let Some(left) = op.left() {
          stack.push((left, conditional));
        }
      },
      // lib.optionals condition [ ... ]
      Some(Expression::Apply(call)) => {
        if let Some(Expression::Apply(inner)) = call.function()
          && let Some(head) = inner.function()
          && origin::of(context.db, context.file, head.syntax().id()).library("lists", "optionals")
          && let Some(arg) = call.argument()
        {
          stack.push((arg, true));
        }
      },
      _ => {},
    }
  }
  result
}

fn standard_check(build: &Build<'_>) -> bool {
  build.standard_dispatch()
    && !callee::has_entry(build.drv.attrs, "checkPhase")
    && build.flag("doCheck") != Flag::Explicit(false)
}

struct Skip<'a> {
  flag:      Node<'a, 'a>,
  value:     Node<'a, 'a>,
  pattern:   String,
  removable: bool,
}

impl Skip<'_> {
  fn report_missing(&self, context: &mut Context<'_>) {
    let fix = self.removable.then(|| {
      let (title, edits) = if self.flag.id() == self.value.id() {
        ("Remove the skip flag", vec![remove_entry(
          context.text(),
          Element::Node(self.value),
        )])
      } else {
        (
          "Remove the skip flag and its argument",
          remove_skip_pair(context.text(), self.flag, self.value),
        )
      };
      Fix::unsafe_(title, edits)
    });
    let diagnostic = context
      .report(
        trimmed_range(self.value),
        format!("no test in the source matches `{}`", self.pattern),
      )
      .note("upstream may have renamed the test");
    if let Some(fix) = fix {
      diagnostic.fix(fix);
    }
  }
}

fn remove_skip_pair(source: &str, flag: Node<'_, '_>, value: Node<'_, '_>) -> Vec<TextEdit> {
  let flag_range = trimmed_range(flag);
  let value_range = trimmed_range(value);
  let start = flag_range.start().as_usize();
  let end = value_range.end().as_usize();
  let after = source[end..line_end(source, end)].trim_start();
  let between = &source[flag_range.end().as_usize()..value_range.start().as_usize()];
  if starts_line(source, start)
    && (after.is_empty() || after.starts_with('#'))
    && between.trim().is_empty()
  {
    return vec![TextEdit::delete(whole_lines(source, start, end))];
  }
  let mut edits = vec![remove_entry(source, Element::Node(value))];
  let flag_edit = remove_entry(source, Element::Node(flag));
  if flag_edit.overlaps(&edits[0]) {
    edits[0].range = TextRange::new(flag_edit.range.start(), edits[0].range.end());
  } else {
    edits.push(flag_edit);
  }
  edits
}

// `literal_string` rejects `$` and escapes, which appear in Go patterns.
fn flag_text(node: Node<'_, '_>) -> Option<String> {
  let string = StringExpression::cast(unparenthesise(node))?;
  let mut value = String::new();
  for part in string::decode(string)? {
    match part {
      Part::Literal { text, .. } | Part::Escape(text) => value.push_str(text),
      Part::Interpolation(_) => return None,
    }
  }
  Some(value)
}

/// Leading literal text of a string expression before any interpolation.
fn leading_text(node: Node<'_, '_>) -> Option<String> {
  let string = StringExpression::cast(unparenthesise(node))?;
  let mut value = String::new();
  for part in string::decode(string)? {
    match part {
      Part::Literal { text, .. } | Part::Escape(text) => value.push_str(text),
      Part::Interpolation(_) => break,
    }
  }
  Some(value)
}

fn skips<'a>(list: List<'a, 'a>, flags: &[&str], stop_at_separator: bool) -> Vec<Skip<'a>> {
  let mut items = list.items();
  let mut result = Vec::new();
  while let Some(item) = items.next() {
    let flag = item.syntax();
    let Some(text) = flag_text(flag) else {
      continue;
    };
    if stop_at_separator && text == "--" {
      break;
    }
    if flags.contains(&text.as_str()) {
      let Some(next) = items.next() else { break };
      if let Some(pattern) = flag_text(next.syntax())
        && !pattern.is_empty()
        && !pattern.contains(char::is_whitespace)
      {
        result.push(Skip {
          flag,
          value: next.syntax(),
          pattern,
          removable: true,
        });
      }
      continue;
    }
    let token_count = text.split_ascii_whitespace().count();
    let mut tokens = text.split_ascii_whitespace();
    while let Some(token) = tokens.next() {
      if stop_at_separator && token == "--" {
        break;
      }
      let (pattern, removable) = if flags.contains(&token) {
        (tokens.next(), token_count == 2)
      } else if let Some((key, value)) = token.split_once('=')
        && flags.contains(&key)
      {
        (Some(value), token_count == 1)
      } else {
        continue;
      };
      if let Some(pattern) = pattern
        && !pattern.is_empty()
      {
        result.push(Skip {
          flag,
          value: flag,
          pattern: pattern.to_owned(),
          removable,
        });
      }
    }
  }
  result
}

/// Returns the last part of `Class::test` or `path.py::Class::test`.
///
/// `-k` compares an entry with the name of each file, class and test, and
/// none of those contains `::`. Test parameters can, as in `test[std::string]`.
fn node_id_test(entry: &str) -> Option<&str> {
  let id = entry.split('[').next()?;
  let (parents, test) = id.rsplit_once("::")?;
  let named = |s: &str| {
    s.bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
  };
  let is_id = test.starts_with("test")
    && is_identifier(test)
    && parents.split("::").all(|s| !s.is_empty() && named(s));
  is_id.then(|| &entry[parents.len() + 2..])
}

// Entries can also be expressions such as `a and not b`. Short names match
// almost anything.
fn is_plain_name(entry: &str) -> bool {
  entry.len() > 3 && is_identifier(entry)
}

fn is_identifier(s: &str) -> bool {
  !s.starts_with(|c: char| c.is_ascii_digit())
    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// Frameworks derive names from the function, such as `test_a_1_x`,
// `test_a0` or `test_a__with_jit` from `test_a`.
fn may_be_generated(name: &str, source: &str) -> bool {
  let unnumbered = name.trim_end_matches(|c: char| c.is_ascii_digit());
  name
    .match_indices('_')
    .map(|(i, _)| name[..i].trim_end_matches('_'))
    .chain((unnumbered != name).then_some(unnumbered))
    .filter(|stem| stem.len() > 5)
    .any(|stem| has_word(source, stem))
}

/// Whether a test class has a base that `source` does not define. Such a base
/// can bring tests of its own.
fn inherits_unknown_tests(source: &str) -> bool {
  source.match_indices("class ").any(|(i, keyword)| {
    let line_start = source[..i].rfind('\n').map_or(0, |n| n + 1);
    let Some((name, rest)) = source[i + keyword.len()..].split_once('(') else {
      return false;
    };
    if !source[line_start..i].trim().is_empty() || !is_identifier(name) || !name.contains("test") {
      return false;
    }
    let bases = rest.split(')').next().unwrap_or_default();
    bases.split(',').map(str::trim).any(|base| {
      let base = base.split('[').next().unwrap_or_default();
      let base = base.rsplit('.').next().unwrap_or_default();
      // `metaclass=...` is not a base, and TestCase classes define no tests.
      is_identifier(base)
        && !base.is_empty()
        && !base.ends_with("testcase")
        && !matches!(base, "object" | "abc" | "generic" | "protocol")
        && !source.contains(&format!("class {base}("))
        && !source.contains(&format!("class {base}:"))
    })
  })
}

fn has_word(text: &str, word: &str) -> bool {
  let part = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
  text.match_indices(word).any(|(i, _)| {
    !text.as_bytes()[..i].last().is_some_and(part)
      && !text.as_bytes()[i + word.len()..].first().is_some_and(part)
  })
}

/// Walks `root`, invoking `visit` with `(name, None)` for visited directories
/// and `(name, Some(bytes))` for included files. Returns `None` if any entry is
/// unreadable or total read bytes exceed 64 MiB.
fn walk_files(
  root: &Path,
  skip_dir: impl Fn(&str) -> bool,
  include_file: impl Fn(&str) -> bool,
  mut visit: impl FnMut(&str, Option<&[u8]>),
) -> Option<()> {
  const LIMIT: u64 = 64 * 1024 * 1024;
  let mut total = 0u64;
  let mut pending = vec![root.to_owned()];
  while let Some(dir) = pending.pop() {
    for entry in fs::read_dir(dir).ok()? {
      let entry = entry.ok()?;
      let kind = entry.file_type().ok()?;
      let name = entry.file_name();
      let name = name.to_string_lossy();
      if kind.is_dir() {
        if !skip_dir(&name) {
          visit(&name, None);
          pending.push(entry.path());
        }
        continue;
      }
      if !kind.is_file() || !include_file(&name) {
        continue;
      }
      let len = entry.metadata().ok()?.len();
      total = total.checked_add(len)?;
      if total > LIMIT {
        return None;
      }
      let bytes = fs::read(entry.path()).ok()?;
      visit(&name, Some(&bytes));
    }
  }
  Some(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn node_ids() {
    assert_eq!(node_id_test("TestA::test_b"), Some("test_b"));
    assert_eq!(
      node_id_test("tests/test_a.py::TestA::test_b[x::y]"),
      Some("test_b[x::y]")
    );
    for name in [
      "test_b",
      "TestA",
      "test_b[std::string]",
      "std::string",
      "::test_b",
      "a::b",
    ] {
      assert_eq!(node_id_test(name), None, "{name}");
    }
  }

  #[test]
  fn generated_names() {
    let source = "def test_solve(self): ...\ndef test_solver_two(): ...";
    assert!(may_be_generated("test_solve__with_jit", source));
    assert!(may_be_generated("test_solve_1_small", source));
    assert!(may_be_generated("test_solve12", source));
    assert!(!may_be_generated("test_solver_three", source));
  }

  #[test]
  fn inherited_tests() {
    let known = "class base:\n  pass\nclass testa(base, parameterized.testcase, metaclass=m):\n";
    assert!(!inherits_unknown_tests(known));
    assert!(!inherits_unknown_tests(
      "class other(dep.mixin):\n# a class test(dep.mixin)\n"
    ));
    assert!(inherits_unknown_tests(
      "class testa(\n  dep.testmixin,\n  absltest.testcase,\n):\n"
    ));
  }
}
