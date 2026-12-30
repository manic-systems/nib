use nib_analysis::{callee, source::Source};

use super::{flag_text, is_identifier, leading_text, lists, skips, walk_files};
use crate::{
  build::{Build, Flag},
  rules::prelude::*,
};

const FLAGS: &[&str] = &["-skip", "--skip", "-test.skip", "--test.skip"];

pub(super) fn standard_check(build: &Build<'_>) -> bool {
  let go_builder = build.drv.name.starts_with("buildGo") && build.drv.name.ends_with("Module");
  if !go_builder
    || !super::standard_check(build)
    // buildPhase defines buildGoDir, which forwards checkFlags to go test.
    || callee::has_entry(build.drv.attrs, "buildPhase")
  {
    return false;
  }
  // `doCheck = args.doCheck or (!buildTestBinaries);` in buildGoModule.
  callee::has_entry(build.drv.attrs, "doCheck")
    || !callee::has_entry(build.drv.attrs, "buildTestBinaries")
    || build.flag("buildTestBinaries") == Flag::Explicit(false)
}

struct Occurrence<'a> {
  node:        Node<'a, 'a>,
  branch:      usize,
  conditional: bool,
}

fn occurrences<'a>(list: List<'a, 'a>, branch: usize, conditional: bool) -> Vec<Occurrence<'a>> {
  let mut items = list.items();
  let mut result = Vec::new();
  while let Some(item) = items.next() {
    let node = item.syntax();
    let Some(text) = leading_text(node) else {
      continue;
    };
    if text == "--" {
      break;
    }
    if FLAGS.contains(&text.as_str()) {
      if flag_text(node).is_some() {
        let Some(_arg) = items.next() else { break };
        result.push(Occurrence {
          node,
          branch,
          conditional,
        });
      }
      continue;
    }
    for token in text.split_ascii_whitespace() {
      if token == "--" {
        break;
      }
      let is_skip = FLAGS.contains(&token)
        || token
          .split_once('=')
          .is_some_and(|(key, _)| FLAGS.contains(&key));
      if is_skip {
        result.push(Occurrence {
          node,
          branch,
          conditional,
        });
      }
    }
  }
  result
}

// `go test`'s `flag.String` overwrites `-skip` on every occurrence, so only
// the last `-skip` takes effect.
pub(super) fn unmatchable<'a>(context: &mut Context<'a>, build: &Build<'a>) {
  let occurrences: Vec<_> = lists(context, build, "checkFlags")
    .into_iter()
    .enumerate()
    .flat_map(|(i, branch)| occurrences(branch.list, i, branch.conditional))
    .collect();
  if occurrences.len() < 2 {
    return;
  }
  for (i, occ) in occurrences.iter().enumerate() {
    if let Some(winner) = occurrences[i + 1..]
      .iter()
      .rfind(|later| !later.conditional || later.branch == occ.branch)
    {
      let diagnostic = context
        .report(
          trimmed_range(occ.node),
          "overwritten by a later `go test -skip` flag, so it disables nothing",
        )
        .note("`go test` only honours the last `-skip`; combine patterns with `|`");
      if winner.node.id() != occ.node.id() {
        diagnostic.note_at(trimmed_range(winner.node), "this flag takes precedence");
      }
    } else if occ.conditional
      && let Some(earlier) = occurrences[..i].iter().rfind(|prev| !prev.conditional)
    {
      context
        .report(
          trimmed_range(occ.node),
          "overwrites an earlier `go test -skip` flag when enabled",
        )
        .note("`go test` only honours the last `-skip`; combine patterns with `|`")
        .note_at(trimmed_range(earlier.node), "earlier `-skip` flag");
    }
  }
}

pub(super) fn missing<'a>(context: &mut Context<'a>, build: &Build<'a>) {
  let candidates: Vec<_> = lists(context, build, "checkFlags")
    .into_iter()
    .flat_map(|branch| skips(branch.list, FLAGS, true))
    .filter_map(|skip| {
      let name = literal_name(&skip.pattern)?.to_owned();
      Some((skip, name))
    })
    .collect();
  if candidates.is_empty() {
    return;
  }
  let Some(root) = Source::root(context.db, context.file, build.drv) else {
    return;
  };
  let mut tests = Vec::new();
  let walked = walk_files(
    &root,
    |name| {
      matches!(name, ".git" | "vendor" | "testdata" | "examples" | "Godeps")
        || name.starts_with('_')
    },
    |name| name.ends_with("_test.go"),
    |_, bytes| {
      if let Some(bytes) = bytes {
        extract_tests(&String::from_utf8_lossy(bytes), &mut tests);
      }
    },
  );
  if walked.is_none() || tests.is_empty() {
    return;
  }
  for (skip, name) in candidates {
    if !tests
      .iter()
      .any(|test| matches_name(test, &name, &skip.pattern))
    {
      skip.report_missing(context);
    }
  }
}

// Extract top-level Go test function names, ignoring comments and raw strings.
fn extract_tests(source: &str, out: &mut Vec<String>) {
  let bytes = source.as_bytes();
  let mut i = 0;
  let mut at_line_start = true;
  let mut in_block_comment = false;
  let mut in_raw_string = false;

  while i < bytes.len() {
    if in_block_comment {
      if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
        in_block_comment = false;
        at_line_start = false;
        i += 2;
      } else {
        i += 1;
      }
      continue;
    }
    if in_raw_string {
      if bytes[i] == b'`' {
        in_raw_string = false;
        at_line_start = false;
      }
      i += 1;
      continue;
    }
    if at_line_start {
      while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r') {
        i += 1;
      }
      if i >= bytes.len() {
        break;
      }
      if bytes[i] == b'\n' {
        i += 1;
        continue;
      }
      if let Some(name) = source[i..].lines().next().and_then(test_name) {
        out.push(name.to_owned());
      }
      at_line_start = false;
    }
    match bytes[i] {
      b'\n' => {
        at_line_start = true;
        i += 1;
      },
      b'/' if bytes.get(i + 1) == Some(&b'/') => {
        while i < bytes.len() && bytes[i] != b'\n' {
          i += 1;
        }
      },
      b'/' if bytes.get(i + 1) == Some(&b'*') => {
        in_block_comment = true;
        i += 2;
      },
      b'`' => {
        in_raw_string = true;
        i += 1;
      },
      b'"' | b'\'' => {
        let quote = bytes[i];
        i += 1;
        while i < bytes.len() && bytes[i] != quote && bytes[i] != b'\n' {
          if bytes[i] == b'\\' {
            i += 1;
          }
          i += 1;
        }
        if i < bytes.len() && bytes[i] == quote {
          i += 1;
        }
      },
      _ => i += 1,
    }
  }
}

fn test_name(line: &str) -> Option<&str> {
  let rest = line.strip_prefix("func")?;
  if !rest.starts_with(char::is_whitespace) {
    return None;
  }
  let (name, _) = rest.trim_start().split_once('(')?;
  let name = name.trim_end();
  (name != "TestMain"
    && is_identifier(name)
    && ["Test", "Fuzz", "Benchmark", "Example"]
      .iter()
      .any(|prefix| name.starts_with(prefix)))
  .then_some(name)
}

fn literal_name(pattern: &str) -> Option<&str> {
  let name = pattern.strip_prefix('^').unwrap_or(pattern);
  let name = name.strip_suffix('$').unwrap_or(name);
  (name.len() > 3 && is_identifier(name)).then_some(name)
}

fn matches_name(test: &str, name: &str, pattern: &str) -> bool {
  match (pattern.starts_with('^'), pattern.ends_with('$')) {
    (true, true) => test == name,
    (true, false) => test.starts_with(name),
    (false, true) => test.ends_with(name),
    (false, false) => test.contains(name),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn extract_tests_ignores_comments_raw_strings_and_test_main() {
    let source = r#"
package pkg

import "testing"

func TestMain(m *testing.M) {}

/*
func TestCommented(t *testing.T) {}
*/

var snippet = `
func TestRawString(t *testing.T) {}
`

func (s *Suite) TestMethod() {}
func TestReal(t *testing.T) {}
func BenchmarkReal(b *testing.B) {}
"#;
    let mut names = Vec::new();
    extract_tests(source, &mut names);
    assert_eq!(names, vec!["TestReal", "BenchmarkReal"]);
  }
}
