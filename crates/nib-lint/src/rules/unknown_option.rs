use std::{collections::BTreeMap, fmt::Write as _, sync::Arc};

use nib_analysis::{
  module::{OptionKey, definitions, dotted, is_module},
  types::{Name, Root, eval},
};

use super::{prelude::*, similar::closest};

define_rule! {
  UNKNOWN_OPTION {
    name: "unknown-option",
    summary: "Unknown module option",
    category: Correctness,
    check: file(check),
  }
}

fn check(context: &mut Context<'_>) {
  let db = context.db();
  let file = context.file();
  // Bail out early if this file has no known module scope (a directory
  // containing modules may also contain non-module files).
  if eval::file_scopes(db, file).modules.is_empty() || !is_module(db, file) {
    return;
  }
  let found = definitions(db, file);
  // One name can be an option of several scopes, by its place in the file.
  let mut names = BTreeMap::<_, Vec<&OptionKey>>::new();
  for key in &found.keys {
    names
      .entry((key.range.start(), key.range.end()))
      .or_default()
      .push(key);
  }
  let mut reported: Vec<&OptionKey> = Vec::new();
  for keys in names.into_values() {
    let scopes = keys.len();
    let known = keys
      .into_iter()
      .filter(|key| {
        !reported
          .iter()
          .any(|outer| outer.scope == key.scope && key.path.starts_with(&outer.path))
      })
      .filter_map(|key| {
        let path = eval::resolve(db, key.scope, Arc::clone(&key.path))?;
        Some((key, eval::name(db, Root::Options(key.scope), path)?))
      })
      .collect::<Vec<_>>();
    reported.extend(report(context, &known, scopes));
  }
}

enum Wrong<'a> {
  Missing,
  Renamed(&'a str),
  Removed(&'a str),
}

fn wrong(name: &Name) -> Option<Wrong<'_>> {
  match name {
    Name::Missing => Some(Wrong::Missing),
    Name::Option {
      renamed_to: Some(to),
      ..
    } => Some(Wrong::Renamed(to)),
    Name::Option {
      removed: Some(message),
      ..
    } => Some(Wrong::Removed(message)),
    _ => None,
  }
}

// Emits the most severe diagnostic across all `scopes` containing this option
// path, returning failing keys so nested bindings under them are suppressed.
fn report<'a>(
  context: &mut Context<'_>,
  known: &[(&'a OptionKey, Name)],
  scopes: usize,
) -> Vec<&'a OptionKey> {
  let wrong = known
    .iter()
    .filter_map(|(key, name)| Some((*key, wrong(name)?)))
    .collect::<Vec<_>>();
  if wrong.is_empty() {
    return Vec::new();
  }
  if let Some((key, _)) = wrong
    .iter()
    .find(|(_, wrong)| matches!(wrong, Wrong::Missing))
  {
    let message = missing(context, key);
    context.report(key.range, message);
  } else if let Some((key, to)) = wrong.iter().find_map(|(key, wrong)| {
    match wrong {
      Wrong::Renamed(to) => Some((key, to)),
      _ => None,
    }
  }) {
    // The new name has to be right wherever the file is a module.
    let agreed = wrong
      .iter()
      .filter(|(_, other)| matches!(other, Wrong::Renamed(other) if other == to))
      .count();
    let fix = (agreed == scopes)
      .then(|| rename(key, to))
      .flatten()
      .map(|edit| Fix::unsafe_(format!("Use `{to}`"), vec![edit]));
    context
      .report(
        key.range,
        format!("`{}` was renamed to `{to}`", dotted(&key.path)),
      )
      .maybe_fix(fix);
  } else if let Some((key, Wrong::Removed(message))) = wrong.first() {
    context.report(
      key.range,
      format!("`{}` was removed: {}", dotted(&key.path), message.trim()),
    );
  }
  wrong.into_iter().map(|(key, _)| key).collect()
}

fn missing(context: &Context<'_>, key: &OptionKey) -> String {
  let mut message = format!("unknown option `{}`", dotted(&key.path));
  let db = context.db();
  let suggestion = eval::resolve(db, key.scope, Arc::clone(&key.path)).and_then(|path| {
    let (name, parent) = path.split_last()?;
    let names = eval::names(db, Root::Options(key.scope), parent.into())?;
    closest(name, names.iter().map(String::as_str)).map(str::to_owned)
  });
  if let Some(suggestion) = suggestion {
    let _ = write!(message, ". Did you mean `{suggestion}`?");
  }
  message
}

// Replace only a complete key whose new path fits the enclosing sets
// and needs no quoting.
fn rename(key: &OptionKey, to: &str) -> Option<TextEdit> {
  let new = to.split('.').collect::<Vec<_>>();
  let plain = |name: &&str| {
    name
      .chars()
      .next()
      .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
      && name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '\''))
  };
  if key.range.end() != key.names.end()
    || new.len() <= key.first
    || !new
      .iter()
      .zip(&key.path[..key.first])
      .all(|(new, old)| old.name() == Some(new))
    || !new[key.first..].iter().all(plain)
  {
    return None;
  }
  Some(TextEdit::replace(key.names, new[key.first..].join(".")))
}
