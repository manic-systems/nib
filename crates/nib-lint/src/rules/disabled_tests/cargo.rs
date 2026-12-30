use std::path::Path;

use nib_analysis::{callee, origin, resolve::unparenthesise, source::Source};

use super::{flag_text, has_word, is_identifier, lists, skips, walk_files};
use crate::{
  build::{Build, Flag},
  rules::prelude::*,
};

pub(super) fn standard_check(build: &Build<'_>) -> bool {
  build.drv.name == "buildRustPackage"
    && super::standard_check(build)
    && (!callee::has_entry(build.drv.attrs, "dontCargoCheck")
      || build.flag("dontCargoCheck") == Flag::Explicit(false))
}

// cargoCheckHook inserts `--` between cargoTestFlags and checkFlags.
pub(in crate::rules) fn misplaced_skip(context: &mut Context<'_>, build: &Build<'_>) {
  if !standard_check(build) {
    return;
  }
  let Some(value) = callee::binding(build.drv.attrs, "cargoTestFlags").and_then(Binding::value)
  else {
    return;
  };
  scan_cargo_flags(context, value);
}

// Returns true if this expression may have supplied `--` (either literally or
// through an opaque expression), so later flags cannot be proven misplaced.
fn scan_cargo_flags(context: &mut Context<'_>, value: Expression<'_, '_>) -> bool {
  match Expression::cast(unparenthesise(value.syntax())) {
    Some(Expression::LetIn(expr)) => {
      expr
        .body()
        .is_none_or(|body| scan_cargo_flags(context, body))
    },
    Some(Expression::With(with)) => {
      with
        .body()
        .is_none_or(|body| scan_cargo_flags(context, body))
    },
    Some(Expression::Binary(op)) if op.operator() == Some(BinaryOperator::Concatenate) => {
      op.left().is_none_or(|left| scan_cargo_flags(context, left))
        || op
          .right()
          .is_none_or(|right| scan_cargo_flags(context, right))
    },
    Some(Expression::Apply(call)) => {
      if let Some(Expression::Apply(inner)) = call.function()
        && let Some(head) = inner.function()
        && origin::of(context.db, context.file, head.syntax().id()).library("lists", "optionals")
        && let Some(arg) = call.argument()
      {
        return scan_cargo_flags(context, arg);
      }
      true
    },
    Some(Expression::List(list)) => {
      for item in list.items() {
        let Some(text) = flag_text(item.syntax()) else {
          return true;
        };
        for arg in text.split_ascii_whitespace() {
          if arg == "--" {
            return true;
          }
          if arg == "--skip" || arg.starts_with("--skip=") {
            let note = if arg == "--skip" {
              "move `--skip` and its argument from `cargoTestFlags` to `checkFlags`"
            } else {
              "move `--skip=...` from `cargoTestFlags` to `checkFlags`"
            };
            context
              .report(
                trimmed_range(item.syntax()),
                "`--skip` is a test harness flag, not a Cargo flag",
              )
              .note(note);
            break;
          }
        }
      }
      false
    },
    _ => true,
  }
}

pub(super) fn missing<'a>(context: &mut Context<'a>, build: &Build<'a>) {
  if callee::has_entry(build.drv.attrs, "cargoPatches") {
    return;
  }
  let branches = lists(context, build, "checkFlags");
  let candidates: Vec<_> = branches
    .iter()
    .flat_map(|branch| skips(branch.list, &["--skip"], false))
    .filter(|skip| {
      skip
        .pattern
        .split("::")
        .all(|part| !part.is_empty() && is_identifier(part))
    })
    .collect();
  if candidates.is_empty() {
    return;
  }
  let Some(root) = Source::root(context.db, context.file, build.drv) else {
    return;
  };
  let mut source = String::new();
  let mut custom_harness = false;
  let walked = walk_files(
    &root,
    |name| matches!(name, ".git" | "target"),
    |name| name == "Cargo.toml" || Path::new(name).extension().is_some_and(|ext| ext == "rs"),
    |name, bytes| {
      let Some(bytes) = bytes else { return };
      let text = String::from_utf8_lossy(bytes);
      if name == "Cargo.toml" {
        custom_harness |= has_custom_harness(&text);
      } else {
        source.push_str(&text);
        source.push('\n');
      }
    },
  );
  if walked.is_none() || custom_harness || !has_test_attr(&source) || has_generated_tests(&source) {
    return;
  }
  let exact = branches
    .iter()
    .filter(|branch| !branch.conditional)
    .flat_map(|branch| branch.list.items())
    .filter_map(|item| flag_text(item.syntax()))
    .any(|text| text.split_ascii_whitespace().any(|arg| arg == "--exact"));
  for skip in candidates {
    if !may_match(&source, &skip.pattern, exact) {
      skip.report_missing(context);
    }
  }
}

fn has_test_attr(source: &str) -> bool {
  source.contains("#[test]") || source.contains("::test]") || source.contains("::test(")
}

fn has_generated_tests(source: &str) -> bool {
  [
    "include!(",
    "#[rstest",
    "#[test_case",
    "paste!",
    "proptest!",
    "test_each_file!",
    "datatest",
  ]
  .iter()
  .any(|marker| source.contains(marker))
    || macro_defines_test(source)
}

// A macro_rules! block that emits a test attribute can synthesize test names
// that do not appear literally in the source.
fn macro_defines_test(source: &str) -> bool {
  for (start, _) in source.match_indices("macro_rules!") {
    let rest = &source[start + "macro_rules!".len()..];
    let Some(open_pos) = rest.find(['{', '(', '[']) else {
      continue;
    };
    let open = rest.as_bytes()[open_pos];
    let close = match open {
      b'{' => b'}',
      b'(' => b')',
      _ => b']',
    };
    let mut depth = 0usize;
    let mut end = rest.len();
    for (i, &b) in rest.as_bytes()[open_pos..].iter().enumerate() {
      if b == open {
        depth += 1;
      } else if b == close {
        depth -= 1;
        if depth == 0 {
          end = open_pos + i + 1;
          break;
        }
      }
    }
    if has_test_attr(&rest[open_pos..end]) {
      return true;
    }
  }
  false
}

fn has_custom_harness(toml: &str) -> bool {
  toml.lines().any(|line| {
    let line = line.split('#').next().unwrap_or(line);
    line
      .split_once('=')
      .is_some_and(|(k, v)| k.trim() == "harness" && v.trim() == "false")
  })
}

// A module path is rarely written out in full. Check each component, even
// across files, rather than requiring a literal `mod::test` in the source.
fn may_match(source: &str, pattern: &str, exact: bool) -> bool {
  pattern.split("::").all(|part| {
    if exact {
      has_word(source, part)
    } else {
      source.contains(part)
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn libtest_filters() {
    let source = "mod client { #[test] fn reconnect_slow() {} }";
    assert!(may_match(source, "client::reconnect", false));
    assert!(!may_match(source, "client::reconnect", true));
    assert!(may_match(source, "client::reconnect_slow", true));
    assert!(!may_match(source, "server::reconnect_slow", false));
    assert!(!may_match(source, "Reconnect", false));
    assert!(!may_match(source, "reconnect_slow_1", false));
  }

  #[test]
  fn macro_test_detection() {
    assert!(!macro_defines_test(
      "macro_rules! helper { () => { 1 }; } #[test] fn real() {}"
    ));
    assert!(macro_defines_test(
      "macro_rules! gen_test { ($n:ident) => { #[test] fn $n() {} }; }"
    ));
    assert!(macro_defines_test(
      "macro_rules! gen_async { ($n:ident) => { #[tokio::test(flavor = \"multi_thread\")] async \
       fn $n() {} }; }"
    ));
  }
}
