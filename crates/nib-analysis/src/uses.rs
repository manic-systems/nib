//! Cross-file uses of attributes and function parameters.
//!
//! A field's definition sites identify it across imports. Reads from
//! values with uncertain origins go in [`Search::unknown`] so a rename
//! can account for possible uses.

use std::collections::HashSet;

use nixon::{
  Element,
  ElementId,
  Node,
  TextRange,
  ast::{
    Apply,
    AstNode as _,
    AttributeEntry,
    AttributePath,
    AttributeSet,
    HasAttribute,
    Inherit,
    Select,
  },
};

use crate::{
  Db,
  SourceFile,
  importers,
  parse,
  resolve::{Import, ImportKind, unparenthesise},
  scope::Resolution,
  scopes,
  syntax::{component_element, element_trimmed_range, inherit_source},
  types::{Rest, Site, Type, file_type, infer::with_namespace, result_of, type_of},
};

/// How a use reads the attribute.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum UseKind {
  /// A component of `e.a.b` or `e.a or d`.
  Select,
  /// A component of `e ? a.b`.
  Test,
  /// A name of `inherit (e) a;`.
  InheritFrom,
  /// An identifier, or a plain `inherit a;`, that a `with e;` provides.
  With,
}

/// One place reading the attribute.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Use {
  pub file:    SourceFile,
  /// The range of the name (trimmed for quoted names).
  pub range:   TextRange,
  /// The component, `inherit` name or identifier `Literal` reading it.
  pub element: ElementId,
  pub kind:    UseKind,
}

/// What a search for an attribute found.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Search {
  /// The uses, sorted by file and position.
  pub uses:    Vec<Use>,
  /// Possible uses with unresolved origins, sorted by file and position.
  pub unknown: Vec<Use>,
  /// The files searched: the defining ones and their importers.
  pub files:   Vec<SourceFile>,
}

enum Verdict {
  Ours,
  Other,
  Unknown,
}

fn verdict(ty: &Type, name: &str, sites: &HashSet<Site>) -> Verdict {
  match ty {
    Type::Attrs(attrs) => {
      match attrs.fields.get(name) {
        Some(field) if field.sites.iter().any(|site| sites.contains(site)) => Verdict::Ours,
        // A field without sites is known from how a parameter is used or
        // from a signature, not from a definition: it may be any set's.
        Some(field) if field.sites.is_empty() => Verdict::Unknown,
        // Keys beyond the known fields are unknown, or computed and so
        // never one of the attribute's static sites.
        None if matches!(attrs.rest, Rest::Open) => Verdict::Unknown,
        Some(_) | None => Verdict::Other,
      }
    },
    Type::Union(members) => {
      let verdicts = members
        .iter()
        .map(|member| verdict(member, name, sites))
        .collect::<Vec<_>>();
      if verdicts.iter().any(|v| matches!(v, Verdict::Ours)) {
        Verdict::Ours
      } else if verdicts.iter().any(|v| matches!(v, Verdict::Unknown)) {
        Verdict::Unknown
      } else {
        Verdict::Other
      }
    },
    Type::Unknown | Type::Var(_) => Verdict::Unknown,
    Type::Never
    | Type::Bool
    | Type::Int
    | Type::Float
    | Type::String
    | Type::Path
    | Type::Null
    | Type::List(_)
    | Type::Function(_) => Verdict::Other,
  }
}

/// Returns `homes` and their transitive workspace importers in path order.
#[must_use]
pub fn reaching_files(db: &dyn Db, homes: &[SourceFile]) -> Vec<SourceFile> {
  let mut seen = homes.iter().copied().collect::<HashSet<_>>();
  let mut order = homes.to_vec();
  let mut next = 0;
  while let Some(file) = order.get(next).copied() {
    next += 1;
    for importer in importers(db, file) {
      if seen.insert(importer.file) {
        order.push(importer.file);
      }
    }
  }
  order.sort_by(|left, right| left.path(db).cmp(right.path(db)));
  order
}

/// Finds reads of `name` matching `sites` in defining files and their
/// transitive importers. Skips files whose text lacks `name`.
#[must_use]
pub fn attribute_uses(db: &dyn Db, sites: &[Site], name: &str) -> Search {
  let mut homes = sites.iter().map(|site| site.file).collect::<Vec<_>>();
  homes.dedup();
  let sites = sites.iter().copied().collect::<HashSet<_>>();
  let mut search = Search {
    files: reaching_files(db, &homes),
    ..Search::default()
  };
  for file in search.files.clone() {
    if file.text(db).contains(name) {
      scan(db, file, name, &sites, &mut search);
    }
  }
  search
}

fn scan(db: &dyn Db, file: SourceFile, name: &str, sites: &HashSet<Site>, search: &mut Search) {
  let parsed = parse(db, file);
  let mut record = |kind: UseKind, element: Element<'_, '_>, verdict| {
    let found = Use {
      file,
      range: element_trimmed_range(element),
      element: element.id(),
      kind,
    };
    match verdict {
      Verdict::Ours => search.uses.push(found),
      Verdict::Unknown => search.unknown.push(found),
      Verdict::Other => {},
    }
  };
  for node in parsed.root().descendants().filter_map(Element::as_node) {
    if let Some(select) = Select::cast(node) {
      if let (Some(value), Some(path)) = (select.value(), select.path()) {
        path_uses(db, file, value.syntax(), path, name, sites, |element, v| {
          record(UseKind::Select, element, v);
        });
      }
    } else if let Some(test) = HasAttribute::cast(node) {
      if let (Some(value), Some(path)) = (test.value(), test.path()) {
        path_uses(db, file, value.syntax(), path, name, sites, |element, v| {
          record(UseKind::Test, element, v);
        });
      }
    } else if let Some(inherit) = Inherit::cast(node)
      && let Some(source) = inherit_source(inherit)
    {
      let named = inherit
        .attributes()
        .filter(|component| component.static_name().as_deref() == Some(name))
        .collect::<Vec<_>>();
      if !named.is_empty() {
        let ty = type_of(db, file, source.id());
        for component in named {
          let verdict = verdict(&ty, name, sites);
          record(UseKind::InheritFrom, component_element(component), verdict);
        }
      }
    }
  }
  let map = scopes(db, file);
  let whole = TextRange::new(
    nixon::TextSize::new(0),
    nixon::TextSize::new(u32::try_from(parsed.text().len()).unwrap_or(u32::MAX)),
  );
  for reference in map.references_named_in(name, whole) {
    let Resolution::With(withs) = &reference.resolution else {
      continue;
    };
    let Some(element) = parsed.document().element(reference.element) else {
      continue;
    };
    // The innermost `with` that may have the name provides it.
    let verdict = with_namespace(&parsed, &map, withs, name, |scope| {
      type_of(db, file, scope.id())
    })
    .map_or(Verdict::Other, |namespace| verdict(&namespace, name, sites));
    record(UseKind::With, element, verdict);
  }
  search.uses.sort_by_key(|found| found.range.start());
  search.unknown.sort_by_key(|found| found.range.start());
}

// An interpolated component can read the target under a computed name.
fn path_uses(
  db: &dyn Db,
  file: SourceFile,
  value: Node<'_, '_>,
  path: AttributePath<'_, '_>,
  name: &str,
  sites: &HashSet<Site>,
  mut report: impl FnMut(Element<'_, '_>, Verdict),
) {
  let components = path.components().collect::<Vec<_>>();
  let named = |component: &nixon::ast::AttributeComponent<'_, '_>| {
    component.static_name().as_deref() == Some(name)
  };
  let dynamic = components
    .iter()
    .any(|component| component.static_name().is_none());
  if !components.iter().any(named) && !dynamic {
    return;
  }
  let mut current = type_of(db, file, value.id());
  for component in &components {
    let Some(component_name) = component.static_name() else {
      // `e.${x}` may read the attribute when `e` is the set holding it.
      if matches!(verdict(&current, name, sites), Verdict::Ours) {
        report(component_element(*component), Verdict::Unknown);
      }
      return;
    };
    if component_name == name {
      report(
        component_element(*component),
        verdict(&current, name, sites),
      );
    }
    current = current.attribute(db, &component_name);
  }
}

/// How a file's function is called at one import.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CallKind {
  /// `callPackage ./f.nix args`, which also passes every parameter its
  /// package set has.
  CallPackage,
  /// `import ./f.nix args`.
  Import,
  /// The module system supplies arguments by name to entries in `imports`.
  Module,
  /// The file is imported but not called at the import, such as `f =
  /// import ./f.nix;`; its callers are elsewhere.
  NotCalled,
}

/// One import of a file whose root is a function.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CallSite {
  /// The importing file.
  pub file:      SourceFile,
  pub import:    Import,
  pub kind:      CallKind,
  /// The argument expression, for calls.
  pub arguments: Option<ElementId>,
}

/// Classifies each workspace import of `file`, including imports
/// where the function is passed on without being called.
#[must_use]
pub fn call_sites(db: &dyn Db, file: SourceFile) -> Vec<CallSite> {
  importers(db, file)
    .into_iter()
    .map(|importer| {
      let parsed = parse(db, importer.file);
      let node = parsed
        .document()
        .element(importer.import.node)
        .and_then(Element::as_node);
      let (kind, arguments) = match (importer.import.kind, node) {
        (ImportKind::CallPackage, Some(node)) => {
          (
            CallKind::CallPackage,
            Apply::cast(node)
              .and_then(Apply::argument)
              .map(|argument| argument.syntax().id()),
          )
        },
        (ImportKind::Import | ImportKind::ScopedImport, Some(node)) => {
          applied_to(node).map_or((CallKind::NotCalled, None), |argument| {
            (CallKind::Import, Some(argument))
          })
        },
        (ImportKind::Module, _) => (CallKind::Module, None),
        (_, None) => (CallKind::NotCalled, None),
      };
      CallSite {
        file: importer.file,
        import: importer.import,
        kind,
        arguments,
      }
    })
    .collect()
}

fn applied_to(node: Node<'_, '_>) -> Option<ElementId> {
  let mut current = node;
  loop {
    let parent = current.parent()?;
    if let Some(apply) = Apply::cast(parent) {
      let function = apply.function()?.syntax();
      return (function == current)
        .then(|| apply.argument().map(|argument| argument.syntax().id()))
        .flatten();
    }
    if parent.kind() != nixon::SyntaxKind::Parenthesized {
      return None;
    }
    current = parent;
  }
}

/// The key of an argument set passing a parameter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ArgumentKey {
  /// The trimmed range of the key's name.
  pub range:   TextRange,
  /// The `Binding` or `Inherit` node defining it.
  pub node:    ElementId,
  /// The name's element.
  pub element: ElementId,
}

/// What the arguments of a call pass for one name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Passed {
  /// A set literal, with the keys defining the name (empty when it does
  /// not pass it).
  Keys(Vec<ArgumentKey>),
  /// Something else, whose keys nib cannot rewrite.
  Unknown,
}

/// Returns what the argument expression `arguments` of `file` passes for
/// `name`.
#[must_use]
pub fn passed(db: &dyn Db, file: SourceFile, arguments: ElementId, name: &str) -> Passed {
  let parsed = parse(db, file);
  let Some(set) = parsed
    .document()
    .element(arguments)
    .and_then(Element::as_node)
    .map(unparenthesise)
    .and_then(AttributeSet::cast)
  else {
    return Passed::Unknown;
  };
  let mut keys = Vec::new();
  for entry in set.entries() {
    let components = match entry {
      AttributeEntry::Binding(binding) => {
        binding
          .path()
          .and_then(|path| path.components().next())
          .into_iter()
          .collect::<Vec<_>>()
      },
      AttributeEntry::Inherit(inherit) => inherit.attributes().collect(),
    };
    let node = match entry {
      AttributeEntry::Binding(binding) => binding.syntax().id(),
      AttributeEntry::Inherit(inherit) => inherit.syntax().id(),
    };
    for component in components {
      if component.static_name().is_none() {
        return Passed::Unknown;
      }
      if component.static_name().as_deref() == Some(name) {
        let element = component_element(component);
        keys.push(ArgumentKey {
          range: element_trimmed_range(element),
          node,
          element: element.id(),
        });
      }
    }
  }
  Passed::Keys(keys)
}

const EXPORT_DEPTH: usize = 6;

/// Checks whether the first site's file exposes any of `sites`.
/// Searches up to six levels through local fields, function results and
/// unions. A deeper export can go undetected.
#[must_use]
pub fn is_exported(db: &dyn Db, sites: &[Site]) -> bool {
  let Some(home) = sites.first().map(|site| site.file) else {
    return false;
  };
  let wanted = sites.iter().copied().collect::<HashSet<_>>();
  let mut stack = vec![(file_type(db, home), 0)];
  while let Some((ty, depth)) = stack.pop() {
    if depth > EXPORT_DEPTH {
      continue;
    }
    match ty {
      Type::Attrs(attrs) => {
        for field in attrs.fields.values() {
          if field.sites.iter().any(|site| wanted.contains(site)) {
            return true;
          }
          // Only sets defined in the file itself can hold its sites.
          if field.sites.iter().any(|site| site.file == home) {
            stack.push((field.ty(db), depth + 1));
          }
        }
      },
      Type::Function(function) => {
        stack.push((result_of(db, &function), depth + 1));
      },
      Type::Union(members) => {
        stack.extend(members.iter().map(|member| (member.clone(), depth + 1)));
      },
      Type::Unknown
      | Type::Never
      | Type::Bool
      | Type::Int
      | Type::Float
      | Type::String
      | Type::Path
      | Type::Null
      | Type::List(_)
      | Type::Var(_) => {},
    }
  }
  false
}
