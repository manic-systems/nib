use std::path::{Path, PathBuf};

use nib_analysis::{
  Db,
  FileStatus,
  flake::{enclosing_flakes, flake_of, source_root},
  index::summary,
  resolve::{Paths, normalise, unparenthesise},
  workspace::is_ignored,
};

use super::{prelude::*, support::function_name};

define_rule! {
  FLAKE_INVISIBLE_PATH {
    name: "flake-invisible-path",
    summary: "Missing or ignored flake path",
    category: Correctness,
    check: file(check),
  }
}

enum Problem {
  Missing,
  NoDefault,
  Ignored,
}

fn check(context: &mut Context<'_>) {
  let db = context.db();
  let file = context.file();
  let path = normalise(file.path(db));
  // Cheap questions first: whether any path is invisible at all. Whether
  // the file is flake code follows imports through the whole flake.
  let Some(dir) = enclosing_flakes(db, &path)
    .first()
    .and_then(|flake| flake.path(db).parent().map(Path::to_owned))
  else {
    return;
  };
  let root = source_root(db, &dir);
  let summary = summary(db, file);
  let mut found = Vec::<(TextRange, PathBuf, Problem)>::new();
  for import in summary.imports.iter() {
    if let Some(problem) = problem(db, &root, &import.path, true) {
      found.push((import.range, import.path.clone(), problem));
    }
  }
  for literal in summary.paths.iter() {
    if found.iter().any(|(range, ..)| *range == literal.range) {
      continue;
    }
    if let Some(problem) = problem(db, &root, &literal.path, false) {
      found.push((literal.range, literal.path.clone(), problem));
    }
  }
  if found.is_empty() || flake_of(db, file).is_none() {
    return;
  }
  let guarded = guarded_paths(context);
  let prefixes = prefixes(context);
  found.sort_by_key(|(range, ..)| range.start());
  for (range, target, problem) in found {
    if guarded.contains(&target) || prefixes.contains(&range) {
      continue;
    }
    let written = context.text()[range.start().as_usize()..range.end().as_usize()].to_owned();
    match problem {
      Problem::Missing => {
        context.report(range, format!("`{written}` does not exist"));
      },
      Problem::NoDefault => {
        context.report(range, format!("`{written}` has no `default.nix`"));
      },
      Problem::Ignored => {
        context
          .report(range, format!("Git ignores `{written}`"))
          .note("flakes only see tracked files in Git repositories");
      },
    }
  }
}

// Importing a directory also requires its `default.nix`.
fn problem(db: &dyn Db, root: &Path, path: &Path, import: bool) -> Option<Problem> {
  if !path.starts_with(root) {
    return None;
  }
  let status = db.stat(path).status(db);
  match status {
    FileStatus::Missing => return Some(Problem::Missing),
    FileStatus::Directory if import => {
      let default = path.join("default.nix");
      if db.stat(&default).status(db) == FileStatus::Missing {
        return Some(Problem::NoDefault);
      }
      if is_ignored(db, root, &default, false) {
        return Some(Problem::Ignored);
      }
    },
    _ => {},
  }
  is_ignored(db, root, path, status == FileStatus::Directory).then_some(Problem::Ignored)
}

// In `./patch- + version + ".patch"` the literal is only a prefix.
fn prefixes(context: &Context<'_>) -> Vec<TextRange> {
  context
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .filter_map(BinaryOperation::cast)
    .filter(|binary| binary.operator() == Some(BinaryOperator::Add))
    .filter_map(BinaryOperation::left)
    .map(|left| trimmed_range(unparenthesise(left.syntax())))
    .collect()
}

// These functions explicitly tolerate missing paths.
const GUARDS: &[&str] = &["pathExists", "__pathExists", "maybeMissing"];

fn guarded_paths(context: &Context<'_>) -> Vec<PathBuf> {
  let parsed = context.parsed();
  let paths = Paths::new(context.db(), context.file(), parsed, context.scopes());
  parsed
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .filter_map(Apply::cast)
    .filter(|apply| {
      apply
        .function()
        .map(|function| unparenthesise(function.syntax()))
        .and_then(Expression::cast)
        .and_then(function_name)
        .is_some_and(|name| GUARDS.contains(&&*name))
    })
    .filter_map(|apply| paths.of(apply.argument()?.syntax()))
    .collect()
}
