//! The declared types of the builtins, from `builtins.types`.

use std::{
  collections::BTreeMap,
  sync::{Arc, OnceLock},
};

use super::{model::Type, text::parse_signature};

const TABLE: &str = include_str!("builtins.types");

/// Returns the cached builtin signatures, omitting unparseable entries.
#[must_use]
pub fn builtin_types() -> &'static BTreeMap<String, Type> {
  static TYPES: OnceLock<BTreeMap<String, Type>> = OnceLock::new();
  TYPES.get_or_init(|| {
    table_lines()
      .filter_map(|(name, line)| {
        let mut ty = parse_signature(line)?;
        if let Type::Function(f) = &mut ty
          && let Some(sig) = &mut Arc::make_mut(f).signature
        {
          sig.builtin = Some(name);
        }
        Some((name.to_owned(), ty))
      })
      .collect()
  })
}

/// Returns the declared type of `builtins.<name>`.
#[must_use]
pub fn builtin_type(name: &str) -> Option<Type> {
  builtin_types().get(name).cloned()
}

/// Yields each builtin name and its full signature line, skipping comments.
pub fn table_lines() -> impl Iterator<Item = (&'static str, &'static str)> {
  TABLE
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty() && !line.starts_with('#'))
    .map(|line| {
      let name = line.split_once("::").map_or(line, |(name, _)| name.trim());
      (name, line)
    })
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeSet, fs, path::Path};

  use super::{builtin_types, table_lines};
  use crate::default_builtins;

  fn recorded() -> BTreeSet<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nib-eval/tests/fixtures");
    let mut names = BTreeSet::new();
    for version in ["cppnix-2.36", "lix-2.95"] {
      let path = root.join(version).join("attr-names.json");
      let text = fs::read_to_string(&path).unwrap_or_default();
      assert!(!text.is_empty(), "missing {}", path.display());
      // A JSON list of strings; the names have no escapes.
      names.extend(text.split('"').skip(1).step_by(2).map(str::to_owned));
    }
    names
  }

  #[test]
  fn every_builtin_has_a_type() {
    let mut known = recorded();
    known.extend(default_builtins());
    let table = table_lines()
      .map(|(name, _)| name.to_owned())
      .collect::<BTreeSet<_>>();
    let missing = known.difference(&table).collect::<Vec<_>>();
    let unknown = table.difference(&known).collect::<Vec<_>>();
    assert!(missing.is_empty(), "builtins without a type: {missing:?}");
    assert!(unknown.is_empty(), "types of no builtin: {unknown:?}");
    let unparsed = table_lines()
      .filter(|(name, _)| !builtin_types().contains_key(*name))
      .collect::<Vec<_>>();
    assert!(unparsed.is_empty(), "unparsable entries: {unparsed:?}");
  }
}
