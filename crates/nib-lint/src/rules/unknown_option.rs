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
    let unknown = keys
      .into_iter()
      .filter(|key| {
        !reported
          .iter()
          .any(|outer| outer.scope == key.scope && key.path.starts_with(&outer.path))
      })
      .filter(|key| {
        eval::resolve(db, key.scope, Arc::clone(&key.path))
          .and_then(|path| eval::name(db, Root::Options(key.scope), path))
          == Some(Name::Missing)
      })
      .collect::<Vec<_>>();
    if let Some(key) = unknown.first() {
      let message = missing(context, key);
      context.report(key.range, message);
    }
    reported.extend(unknown);
  }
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
