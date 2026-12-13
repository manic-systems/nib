//! Complete embedded Bash commands locally. The release index suggests
//! commands without establishing what is on PATH.
use std::{collections::BTreeMap, path::Path};

use fst::{IntoStreamer as _, Set, Streamer as _};
use gen_lsp_types::CompletionItemKind as Kind;
use nib_analysis::{Db as _, arguments::nixpkgs, nixon::ast::AstNode as _, packages, syntax};
use nib_lint::{
  TextEdit,
  edit,
  hooks::{Cursor, Kind as ShellKind},
};

use super::{Found, Input, Item};
use crate::handlers::code_action::add_native_input;

const PROGRAMS: &[u8] = include_bytes!("../../data/programs.fst");
const BUILTINS: &str = include_str!("../../data/builtins.txt");
const KEYWORDS: &str = include_str!("../../data/keywords.txt");
const STDENV: &str = include_str!("../../data/stdenv.txt");

type Items = BTreeMap<String, Item>;

pub(super) fn wrapper(site: &Cursor<'_>) -> Option<Found> {
  let pos = site.wrapper?;
  let items = if pos.option {
    pos
      .options()
      .filter(|s| s.name.starts_with(site.prefix))
      .map(|s| {
        let mut item = Item::new(s.name, Kind::Constant).detail(s.label());
        item.documentation = Some(s.doc.to_owned());
        item
      })
      .collect()
  } else {
    match *pos.signature.args.get(pos.active?)? {
      "SEP" if ":".starts_with(site.prefix) => {
        vec![Item::new(":", Kind::Constant).detail("Path separator")]
      },
      "VAR" => {
        let mut vars = site.build.hooks().variables(site.build.drv).names;
        vars.insert("PATH".to_owned());
        vars
          .into_iter()
          .filter(|k| {
            k.starts_with(site.prefix) && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
          })
          .map(|k| Item::new(k, Kind::Variable).detail("Environment variable"))
          .collect()
      },
      _ => return None,
    }
  };
  Some(Found {
    range: site.range,
    items,
    incomplete: false,
  })
}

pub(super) fn hooks(site: &Cursor<'_>) -> Found {
  let items = site
    .phase
    .body()
    .into_iter()
    .flat_map(|p| site.build.body_hooks(p))
    .enumerate()
    .filter(|(_, name)| name.starts_with(site.prefix))
    .map(|(order, name)| {
      Item::new(name, Kind::Function)
        .detail(&*site.phase.name)
        .sorted(0, order)
    })
    .collect();
  Found {
    range: site.range,
    items,
    incomplete: false,
  }
}

pub(super) fn complete(input: &Input<'_>, site: &Cursor<'_>) -> Found {
  let prefix = site.prefix;
  let model = site.build.hooks();
  let mut items = Items::new();
  let mut suggest = |name: &str, kind, detail: &str, group| {
    if name.starts_with(prefix) {
      items
        .entry(name.to_owned())
        .or_insert_with(|| Item::new(name, kind).detail(detail).sorted(group, 0));
    }
  };
  if site.kind == ShellKind::Variable {
    let vars = model.variables(site.build.drv);
    for name in site.locals.keys() {
      suggest(name, Kind::Variable, "Phase variable", 0);
    }
    for name in vars.outputs {
      suggest(&name, Kind::Variable, "Derivation output", 1);
    }
    for name in vars.names {
      if name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
      {
        suggest(&name, Kind::Variable, "Build environment", 2);
      }
    }
  } else {
    for name in site.locals.keys() {
      suggest(name, Kind::Function, "Phase function", 0);
    }
    for f in model.functions().filter(|f| f.name.starts_with(prefix)) {
      suggest(
        &f.name,
        Kind::Function,
        &input.snapshot.display(f.file.path(input.db)),
        0,
      );
    }
    for name in BUILTINS.lines() {
      suggest(name, Kind::Function, "Bash builtin", 1);
    }
    for name in KEYWORDS.lines() {
      suggest(name, Kind::Keyword, "Bash keyword", 1);
    }
    if let Some(env) = &model.environment {
      for (name, paths) in env
        .tools
        .range(prefix.to_owned()..)
        .take_while(|(name, _)| name.starts_with(prefix))
        .take(200)
      {
        if let Some(path) = paths.first() {
          suggest(name, Kind::Function, &path.display().to_string(), 1);
        }
      }
    }
    if let Ok(index) = Set::new(PROGRAMS) {
      let root = nixpkgs(input.db, input.file);
      let standard = if model.common_path.is_empty() {
        STDENV.lines().collect::<Vec<_>>()
      } else {
        model.common_path.iter().map(String::as_str).collect()
      };
      for (package, group) in model
        .native_inputs
        .iter()
        .map(|s| (s.as_str(), 2))
        .chain(standard.into_iter().map(|s| (s, 3)))
      {
        let mut push = |command: &str| suggest(command, Kind::Function, package, group);
        if !programs(&index, package, prefix, &mut push)
          && let Some(root) = root.as_deref()
          && syntax::is_identifier(package)
        {
          if let Some(base) = packages::variant_of(input.db, root, package) {
            programs(&index, &base, prefix, &mut push);
          }
          if let Some(file) = packages::source(input.db, root, package)
            && let Some(name) = packages::main_program(input.db, file)
          {
            push(&name);
          }
        }
      }
      imports(input, site, prefix, &index, root.as_deref(), &mut items);
    }
  }
  let mut items = items.into_values().collect::<Vec<_>>();
  items.sort_by_key(|item| item.group);
  items.truncate(300);
  Found {
    range: site.range,
    items,
    incomplete: true,
  }
}

// Seek directly to the relevant package and prefix. A missing package
// warrants a metadata fallback, an unrelated command prefix does not.
fn programs(index: &Set<&[u8]>, package: &str, prefix: &str, mut push: impl FnMut(&str)) -> bool {
  let key = format!("p{package}\t");
  let search = format!("{key}{prefix}");
  let mut stream = index.range().ge(&search).into_stream();
  for _ in 0..200 {
    let Some(row) = stream
      .next()
      .and_then(|bytes| std::str::from_utf8(bytes).ok())
      .filter(|s| s.starts_with(&search))
    else {
      break;
    };
    push(&row[key.len()..]);
  }
  index
    .range()
    .ge(&key)
    .into_stream()
    .next()
    .is_some_and(|row| row.starts_with(key.as_bytes()))
}

fn imports(
  input: &Input<'_>,
  site: &Cursor<'_>,
  prefix: &str,
  index: &Set<&[u8]>,
  root: Option<&Path>,
  items: &mut Items,
) {
  // Two-letter commands like rg must match exactly. Keep broad prefixes
  // cheap and never insert an input into a nested derivation.
  if prefix.len() < 2
    || items.contains_key(prefix)
    || input
      .parsed
      .root()
      .child_nodes()
      .next()
      .and_then(|root| syntax::body_chain(root).last())
      != Some(site.build.drv.call.syntax())
  {
    return;
  }
  let mut key = format!("c{prefix}");
  if prefix.len() == 2 || !items.is_empty() {
    key.push('\t');
  }
  let mut stream = index.range().ge(&key).into_stream();
  let mut candidates = Vec::new();
  for _ in 0..48 {
    let Some(row) = stream
      .next()
      .and_then(|r| std::str::from_utf8(r).ok())
      .filter(|s| s.starts_with(&key))
    else {
      break;
    };
    let Some((command, package)) = row[1..].split_once('\t') else {
      continue;
    };
    candidates.push((command.to_owned(), package.to_owned()));
  }
  // Some main packages have only their variants in the release database.
  if let Some(root) = root
    && syntax::is_identifier(prefix)
    && !candidates
      .iter()
      .any(|(cmd, pkg)| cmd == prefix && pkg == prefix)
    && let Some(file) = packages::source(input.db, root, prefix)
    && packages::main_program(input.db, file).as_deref() == Some(prefix)
  {
    candidates.insert(0, (prefix.to_owned(), prefix.to_owned()));
  }
  let mut added = 0;
  for (command, package) in &candidates {
    if root.is_some_and(|root| packages::source(input.db, root, package).is_none()) {
      continue;
    }
    let Some((list, mut edits)) = add_native_input(input.parsed, input.map, site, package) else {
      continue;
    };
    edits.push(TextEdit::replace(site.range, command));
    if edit::checked(
      input.parsed.text(),
      &edits,
      input.db.settings().pipe_operators(input.db),
    )
    .is_none()
    {
      continue;
    }
    edits.pop();
    let mut item = Item::new(command, Kind::Function)
      .detail(format!("(add {package} to {list})"))
      .sorted(4, 0);
    item.additional = edits;
    items.insert(format!("{command}\t{package}"), item);
    added += 1;
    if added == 6 {
      break;
    }
  }
}
