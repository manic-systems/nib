use std::{fmt::Write as _, sync::Arc};

use nib_analysis::{
  module::{OptionKey, definitions, is_module},
  types::{Name, Root, reflect},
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
  // Cheap first: without options nothing is known.
  if reflect::name(db, Root::Config, &[]).is_none() || !is_module(db, file) {
    return;
  }
  let found = definitions(db, file);
  let mut reported: Vec<Arc<[String]>> = Vec::new();
  for key in &found.keys {
    if reported.iter().any(|path| key.path.starts_with(path)) {
      continue;
    }
    let message = match reflect::name(db, Root::Config, &key.path) {
      Some(Name::Missing) => missing(context, key),
      Some(Name::Option {
        renamed_to: Some(to),
        ..
      }) => {
        let fix = rename(key, &to).map(|edit| Fix::unsafe_(format!("Use `{to}`"), vec![edit]));
        context
          .report(
            key.range,
            format!("`{}` was renamed to `{to}`", key.path.join(".")),
          )
          .maybe_fix(fix);
        None
      },
      Some(Name::Option {
        removed: Some(message),
        ..
      }) => {
        Some(format!(
          "`{}` was removed: {}",
          key.path.join("."),
          message.trim()
        ))
      },
      _ => continue,
    };
    if let Some(message) = message {
      context.report(key.range, message);
    }
    reported.push(Arc::clone(&key.path));
  }
}

fn missing(context: &Context<'_>, key: &OptionKey) -> Option<String> {
  let (name, parent) = key.path.split_last()?;
  let mut message = format!("unknown option `{}`", key.path.join("."));
  let suggestion = reflect::names(context.db(), Root::Config, parent)
    .and_then(|names| closest(name, names.iter().map(String::as_str)).map(str::to_owned));
  if let Some(suggestion) = suggestion {
    let _ = write!(message, ". Did you mean `{suggestion}`?");
  }
  Some(message)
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
    || new[..key.first] != key.path[..key.first]
    || !new[key.first..].iter().all(plain)
  {
    return None;
  }
  Some(TextEdit::replace(key.names, new[key.first..].join(".")))
}
