//! Declare only names supported by the package. Only output paths are
//! known to be safe for shell word splitting.

use std::{collections::BTreeSet, fmt::Write as _, sync::Arc};

use nib_analysis::{LineIndex, Position, PositionEncoding, callee::Derivation};
use serde::Deserialize;

use crate::{
  Diagnostic,
  Severity,
  hooks::{Model, Variables},
  shell::Script,
};

define_rule! {
  SHELLCHECK {
    name: "shellcheck",
    summary: "ShellCheck findings in Bash phases and hooks",
    category: Correctness,
    default: Off(Warning),
    origin: "ShellCheck",
    check: shellcheck,
  }
}

pub(crate) struct Environment {
  options:   String,
  variables: Variables,
}

impl Environment {
  pub(crate) fn load(model: &Model, drv: Derivation<'_>) -> Self {
    let mut options = String::new();
    // The checkout's GNU tools make these portability checks redundant.
    for package in &model.common_path {
      match package.as_str() {
        "coreutils" => options.push_str("# shellcheck disable=SC2336\n"),
        "findutils" => options.push_str("# shellcheck disable=SC2185\n"),
        _ => {},
      }
    }
    options.extend(model.options());
    Self {
      options,
      variables: model.variables(drv),
    }
  }

  pub(crate) fn job(&self, mut script: Script) -> Job {
    script.release_analysis();
    // Passing every stdenv variable slows down even trivial phases. Only
    // emit identifiers present in this script. Never interpolate raw Nix.
    let mut prelude = self.options.clone();
    let words = script
      .text
      .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
      .filter(|word| word.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
      .collect::<BTreeSet<_>>();
    for name in words {
      if self.variables.outputs.iter().any(|output| output == name) {
        let _ = writeln!(prelude, "export {name}=/nix/store/nib-{name}");
      } else if self.variables.names.contains(name) {
        let _ = writeln!(prelude, "declare -x {name}");
      }
    }
    // runPhase and _callImplicitHook evaluate strings inside functions,
    // where local and return are valid.
    prelude.push_str("__nib_phase() {\n");
    Job { script, prelude }
  }
}

pub(crate) struct Job {
  script:  Script,
  prelude: String,
}

#[derive(Deserialize)]
struct Report {
  comments: Vec<Comment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Comment {
  file:       String,
  line:       u32,
  column:     u32,
  end_line:   u32,
  end_column: u32,
  level:      String,
  code:       u32,
  message:    String,
}

impl Job {
  pub(crate) fn check(
    self,
    run: &mut impl FnMut(&str) -> Option<Arc<str>>,
    diagnostics: &mut Vec<Diagnostic>,
  ) {
    let text = &self.script.text;
    // Keep shebangs and file-wide ShellCheck directives at the start.
    let start = text
      .split_inclusive('\n')
      .take_while(|line| line.trim().is_empty() || line.trim_start().starts_with('#'))
      .map(str::len)
      .sum::<usize>();
    if start == text.len() || self.prelude.len() > 128 * 1024 {
      return;
    }
    let mut input = text.clone();
    input.insert_str(start, &self.prelude);
    input.push_str("\n}\n__nib_phase\n");
    let Some(json) = run(&input) else { return };
    let Ok(report) = serde_json::from_str::<Report>(&json) else {
      return;
    };
    let index = LineIndex::new(&input);
    let offset = |line: u32, column: u32| {
      let position = Position::new(line.checked_sub(1)?, column.checked_sub(1)?);
      let byte = index
        .offset(&input, position, PositionEncoding::Utf32)?
        .as_usize();
      let original = byte.checked_sub(self.prelude.len())?;
      (original >= start).then_some(original)
    };
    for comment in report.comments {
      if comment.file != "-"
        || comment.message.contains("__nib_expr__")
        || comment.message.contains("__nib_phase")
      {
        continue;
      }
      let (Some(from), Some(to)) = (
        offset(comment.line, comment.column),
        offset(comment.end_line, comment.end_column),
      ) else {
        continue;
      };
      let Some(range) = self.script.source_range(from..to) else {
        continue;
      };
      diagnostics.push(Diagnostic {
        rule: SHELLCHECK.meta.name,
        severity: match comment.level.as_str() {
          "error" => Severity::Error,
          "warning" => Severity::Warning,
          _ => Severity::Hint,
        },
        range,
        message: format!("SC{}: {}", comment.code, comment.message),
        notes: Vec::new(),
        fixes: Vec::new(),
        tags: Vec::new(),
      });
    }
  }
}
