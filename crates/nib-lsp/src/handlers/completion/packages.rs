//! Use checkout entries and cached evaluation results. Evaluating every
//! candidate would block completion while typing.
use std::{
  collections::{BTreeMap, BTreeSet, HashMap},
  fs,
  path::{Path, PathBuf},
  sync::{Arc, Mutex},
};

use gen_lsp_types::CompletionItemKind;
use nib_analysis::{
  Db as _,
  SourceFile,
  arguments::nixpkgs,
  callee,
  index,
  nixon::{
    Element,
    Node,
    ast::{Apply, AstNode as _, Binding, Expression, Lambda},
  },
  origin,
  packages,
  parse,
  resolve::{ImportKind, import_call, unparenthesise},
  scope::Resolution,
  syntax,
  type_of,
  types::{Root, eval},
  uses::{CallKind, call_sites},
};

use super::{Input, Item, MAX_MEMBERS, matches};
use crate::ide;

/// Shallow directory listings shared by all documents in a workspace.
#[derive(Default)]
pub(crate) struct ByName(Mutex<HashMap<PathBuf, Arc<[String]>>>);

impl ByName {
  fn names(&self, root: &Path) -> Arc<[String]> {
    let mut cache = self
      .0
      .lock()
      .unwrap_or_else(std::sync::PoisonError::into_inner);
    Arc::clone(cache.entry(root.to_owned()).or_insert_with(|| {
      let dirs = |dir: PathBuf| {
        fs::read_dir(dir)
          .into_iter()
          .flatten()
          .flatten()
          .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
      };
      dirs(root.join("pkgs/by-name"))
        .flat_map(|shard| dirs(shard.path()))
        .filter_map(|entry| {
          let name = entry.file_name().into_string().ok()?;
          (packages::by_name(root, &name).parent()? == entry.path() && syntax::is_identifier(&name))
            .then_some(name)
        })
        .collect()
    }))
  }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Scope {
  Explicit,
  Python,
  Top,
}

#[derive(Default)]
struct Candidates {
  top:      bool,
  python:   bool,
  explicit: BTreeSet<String>,
}

impl Candidates {
  fn call(&mut self, input: &Input<'_>, file: SourceFile, call: Apply<'_, '_>) -> Option<()> {
    let db = input.db;
    let inner = Apply::cast(unparenthesise(call.function()?.syntax()))?;
    let head = unparenthesise(inner.function()?.syntax());
    let mut add = |node: Node<'_, '_>| {
      let ty = type_of(db, file, node.id());
      self
        .explicit
        .extend(ty.fields().into_keys().map(str::to_owned));
    };
    if let Some(with) = Apply::cast(head) {
      let auto = with.argument()?.syntax();
      match origin::of(db, file, auto.id()).package() {
        Some([]) => self.top = true,
        Some([set]) if set == "python3Packages" => self.python = true,
        _ => add(auto),
      }
    } else {
      match origin::of(db, file, head.id()).package() {
        Some([_]) => self.top = true,
        Some([set, _]) if set == "python3Packages" => self.python = true,
        _ => {},
      }
    }
    add(call.argument()?.syntax());
    Some(())
  }

  fn discover(input: &Input<'_>, lambda: Lambda<'_, '_>, root: Option<&Path>) -> Self {
    let mut found = Self::default();
    let db = input.db;
    let node = ide::outermost_parentheses(lambda.syntax());
    if let Some(inner) = node.parent().and_then(Apply::cast)
      && inner.argument().is_some_and(|a| a.syntax() == node)
      && let Some(call) = ide::outermost_parentheses(inner.syntax())
        .parent()
        .and_then(Apply::cast)
      && let Some((ImportKind::CallPackage, _)) =
        import_call(input.map, input.parsed, call.syntax())
    {
      found.call(input, input.file, call);
      return found;
    }
    if input.parsed.root().child_nodes().next() != Some(node) {
      return found;
    }
    let path = input.file.path(db);
    if let Some(root) = root.filter(|r| path.starts_with(r.join("pkgs"))) {
      if path
        .parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .is_some_and(|name| packages::by_name(root, name) == *path)
      {
        found.top = true;
        return found;
      }
      for registration in &packages::identity(db, input.file).registrations {
        match registration.path.as_slice() {
          [_] => found.top = true,
          [set, _] if set == "python3Packages" => found.python = true,
          _ => {},
        }
      }
    }
    // Asking for reverse imports before the index is ready would force
    // the entire workspace onto the completion request.
    if input.snapshot.indexed {
      for site in call_sites(db, input.file)
        .into_iter()
        .filter(|s| s.kind == CallKind::CallPackage)
      {
        let parsed = parse(db, site.file);
        if let Some(call) = parsed
          .document()
          .element(site.import.node)
          .and_then(Element::as_node)
          .and_then(Apply::cast)
        {
          found.call(input, site.file, call);
        }
      }
    }
    found
  }
}

pub(super) fn complete(
  input: &Input<'_>,
  lambda: Lambda<'_, '_>,
  prefix: &str,
  given: &BTreeSet<String>,
) -> (Vec<Item>, bool) {
  let db = input.db;
  let root = nixpkgs(db, input.file);
  let scope = Candidates::discover(input, lambda, root.as_deref());
  let mut names = BTreeMap::new();
  let mut add = |name: &str, source| {
    if matches(prefix, name) && !given.contains(name) {
      names.entry(name.to_owned()).or_insert(source);
    }
  };
  for name in &scope.explicit {
    add(name, Scope::Explicit);
  }
  if scope.top || scope.python {
    let evaluated = eval::packages(db, input.file)
      .and_then(|packages| eval::names(db, Root::Packages(packages), Arc::default()));
    if let Some(root) = &root {
      let mut registry = |path: &str, source| {
        for symbol in &*index::file_symbols(db, db.load(&root.join(path))) {
          if symbol.kind != index::SymbolKind::Let {
            add(&symbol.name, source);
          }
        }
      };
      if scope.python {
        registry("pkgs/top-level/python-packages.nix", Scope::Python);
        registry(
          "pkgs/development/interpreters/python/hooks/default.nix",
          Scope::Python,
        );
        registry(
          "pkgs/development/interpreters/python/python-packages-base.nix",
          Scope::Python,
        );
      }
      if evaluated.is_none() {
        registry("pkgs/top-level/all-packages.nix", Scope::Top);
        registry("pkgs/top-level/splice.nix", Scope::Top);
        registry(
          "pkgs/build-support/trivial-builders/default.nix",
          Scope::Top,
        );
        // Bootstrap arguments provided by the Nixpkgs fixpoint itself.
        for name in [
          "lib",
          "pkgs",
          "stdenv",
          "stdenvNoCC",
          "buildPackages",
          "targetPackages",
        ] {
          add(name, Scope::Top);
        }
        for name in &*input.snapshot.by_name.names(root) {
          add(name, Scope::Top);
        }
      }
    }
    if let Some(names) = evaluated {
      for name in &*names {
        add(name, Scope::Top);
      }
    }
  }
  let unresolved = input
    .map
    .references_in(lambda.syntax().range())
    .filter(|r| r.resolution == Resolution::Unresolved)
    .map(|r| r.name.as_ref())
    .collect::<BTreeSet<_>>();
  let mut ranked = names
    .into_iter()
    .filter_map(|(name, scope)| {
      let group = if unresolved.contains(name.as_str()) {
        0
      } else {
        1 + scope as u8
      };
      Some((group, ide::fuzzy_score(&name, prefix)?, name, scope))
    })
    .collect::<Vec<_>>();
  let incomplete = ranked.len() > MAX_MEMBERS;
  if incomplete {
    ranked.select_nth_unstable(MAX_MEMBERS);
    ranked.truncate(MAX_MEMBERS);
  }
  ranked.sort_unstable();
  let items = ranked
    .into_iter()
    .filter(|(_, _, name, _)| syntax::is_identifier(name))
    .enumerate()
    .map(|(rank, (group, _, name, source))| {
      let detail = match source {
        Scope::Top => "pkgs",
        Scope::Python => "python3Packages",
        Scope::Explicit => "callPackage argument",
      };
      let mut item = Item::new(name, CompletionItemKind::Variable)
        .detail(detail)
        .sorted(group, rank);
      if rank < 6 && source != Scope::Explicit && (!prefix.is_empty() || group == 0) {
        describe(input, root.as_deref(), source, &mut item);
      }
      item
    })
    .collect();
  (items, incomplete)
}

fn describe(input: &Input<'_>, root: Option<&Path>, source: Scope, item: &mut Item) {
  let db = input.db;
  let name = &item.label;
  let python = source == Scope::Python;
  let path = if python {
    vec!["python3Packages".to_owned(), name.clone()]
  } else {
    vec![name.clone()]
  };
  if let Some(packages) =
    eval::packages(db, input.file).map(nib_analysis::types::ScopeRoot::Packages)
    && let Some(view) = input.snapshot.evaluated(packages)
    && let Some(answer) = view.lookup_package(packages, &path, false)
    && let Ok(info) = &answer.value.value
  {
    item.documentation.clone_from(&info.description);
    if let Some(version) = &info.version {
      item.detail = Some(version.clone());
    }
    return;
  }
  let Some(root) = root else { return };
  let file = if python {
    db.load(
      &root
        .join("pkgs/development/python-modules")
        .join(name)
        .join("default.nix"),
    )
  } else {
    let Some(file) = packages::source(db, root, name) else {
      return;
    };
    file
  };
  let parsed = parse(db, file);
  let Some(mut node) = parsed
    .root()
    .child_nodes()
    .next()
    .and_then(|n| syntax::body_chain(n).last())
  else {
    return;
  };
  while let Some(call) = Apply::cast(node) {
    if let Some(attrs) = call.argument().and_then(callee::arguments) {
      if let Some(version) = callee::sibling_string(attrs, "version") {
        item.detail = Some(version);
      }
      if let Some(Expression::AttributeSet(meta)) =
        callee::binding(attrs, "meta").and_then(Binding::value)
      {
        item.documentation = callee::binding(meta, "description")
          .and_then(Binding::value)
          .and_then(|expr| {
            let text = expr.syntax().text().trim();
            nib_analysis::string::unescape(text.strip_prefix('"')?.strip_suffix('"')?)
          });
      }
      break;
    }
    let Some(func) = call.function() else { break };
    node = func.syntax();
  }
}
