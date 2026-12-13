use std::collections::{HashMap, HashSet};

use nib_analysis::{
  LineIndex,
  PositionEncoding,
  SourceFile,
  importers,
  nixon::{
    Node,
    SyntaxKind,
    TextRange,
    TextSize,
    TokenNode,
    ast::{AstNode as _, AttributePath, Inherit},
  },
  scope::SiteKind,
  scopes,
  syntax::{component_range, inherit_source},
  types::{Site, Type, file_type, parameter_of, type_of},
  uses::{CallKind, Passed, UseKind, attribute_uses, call_sites, is_exported, passed},
};
use nib_lint::TextEdit;

use crate::{
  Snapshot,
  handlers::rename::{self, NewName},
  ide::{
    cursor::{Analysis, best_token, target_at},
    parameter_for_key,
    path_attribute,
    split_inherit,
    with_blanks_before,
  },
};

#[derive(Clone, Debug)]
pub(crate) enum Subject {
  /// A key of a set, read with `.`, `?`, `inherit (e)` or `with`.
  Attribute {
    name:   String,
    sites:  Vec<Site>,
    holder: Type,
  },
  /// A parameter of the function a file evaluates to, passed by the argument
  /// sets of its call sites.
  Parameter {
    name: String,
    /// The parameter: its `Parameter` node and name in the function's file.
    site: Site,
  },
}

impl Subject {
  #[must_use]
  pub(crate) fn name(&self) -> &str {
    match self {
      Self::Attribute { name, .. } | Self::Parameter { name, .. } => name,
    }
  }
}

/// Rejects exported keys without a static importer. External readers such
/// as `nix build -A` are invisible even during prepare-rename.
pub(crate) fn check_visible(snapshot: &Snapshot, subject: &Subject) -> Result<(), String> {
  match subject {
    Subject::Attribute { name, sites, .. } => visible(snapshot, name, sites),
    Subject::Parameter { .. } => Ok(()),
  }
}

fn visible(snapshot: &Snapshot, name: &str, sites: &[Site]) -> Result<(), String> {
  let db = &snapshot.db;
  let Some(home) = sites.first().map(|site| site.file) else {
    return Ok(());
  };
  // A key of a `rec` set is a variable, renamed as one, as nil does.
  if sites
    .iter()
    .any(|site| !lexical(snapshot, *site, true).is_empty())
  {
    return Ok(());
  }
  if snapshot.indexed && is_exported(db, sites) && importers(db, home).is_empty() {
    return Err(format!(
      "cannot track uses of `{name}`. No static imports of {}",
      snapshot.display(home.path(db))
    ));
  }
  Ok(())
}

pub(crate) type Edits = HashMap<SourceFile, Vec<TextEdit>>;

/// Returns what the name at `offset` of `file` stands for across files,
/// with the range of the name there.
#[must_use]
pub(crate) fn subject_at(
  snapshot: &Snapshot,
  analysis: &Analysis,
  file: SourceFile,
  offset: TextSize,
) -> Option<(Subject, TextRange)> {
  let token = best_token(&analysis.parsed, offset)?;
  if !matches!(
    token.kind(),
    SyntaxKind::Identifier | SyntaxKind::OrKeyword | SyntaxKind::StringFragment | SyntaxKind::Quote
  ) {
    return None;
  }
  // A parameter, or a use of one, of the function the file is.
  let target = target_at(analysis, offset);
  if let Some(definition) = target.definition_in(&analysis.map) {
    let definition = analysis.map.definition(definition);
    if let [site] = definition.sites.as_slice()
      && matches!(site.kind, SiteKind::NamedParameter { .. })
      && root_parameter(snapshot, file, site.node)
    {
      let subject = Subject::Parameter {
        name: definition.name.to_string(),
        site: Site {
          file,
          node: site.node,
          name_range: site.name_range,
        },
      };
      return Some((subject, target.range.unwrap_or_else(|| token.range())));
    }
  }
  // A key of an argument set, passed to a parameter of another file's
  // function.
  if let Some(field) = parameter_for_key(snapshot, file, token)
    && let Some(site) = field.sites.first().copied()
    && root_parameter(snapshot, site.file, site.node)
  {
    let subject = Subject::Parameter {
      name: token.text().to_owned(),
      site,
    };
    return Some((subject, token.range()));
  }
  attribute_at(snapshot, file, token)
}

/// Returns whether `parameter` (a `Parameter` node of `file`) belongs to the
/// function `file` evaluates to.
fn root_parameter(
  snapshot: &Snapshot,
  file: SourceFile,
  parameter: nib_analysis::nixon::ElementId,
) -> bool {
  let db = &snapshot.db;
  file_type(db, file).as_function().is_some_and(|function| {
    parameter_of(db, function)
      .fields()
      .values()
      .any(|field| field.sites.iter().any(|site| site.node == parameter))
  })
}

/// Returns the attribute `token` names: a key of a set literal, or a name
/// read from a set by `.`, `?` or `inherit (e)`.
fn attribute_at(
  snapshot: &Snapshot,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<(Subject, TextRange)> {
  let db = &snapshot.db;
  for node in token.ancestors().take(4) {
    if let Some(path) = AttributePath::cast(node) {
      let found = path_attribute(db, file, path, token.range())?;
      let range = component_range(found.component);
      return field(found.holder, found.name).map(|subject| (subject, range));
    }
    if let Some(inherit) = Inherit::cast(node) {
      let component = inherit
        .attributes()
        .find(|component| component.range().contains_range(token.range()))?;
      let name = component.static_name()?.into_owned();
      let range = component_range(component);
      // The name is a key of the set it is in, as rename treats the name an
      // `inherit` binds; in a `let` it is a variable, which rename and
      // references follow lexically.
      let parent = inherit.syntax().parent()?;
      if parent.kind() != SyntaxKind::AttributeSet {
        return None;
      }
      let holder = type_of(db, file, parent.id());
      return field(holder, name).map(|subject| (subject, range));
    }
  }
  None
}

/// Returns the subject for the field `name` of `holder`, when it has one
/// with sites.
fn field(holder: Type, name: String) -> Option<Subject> {
  let sites = holder.field(&name)?.sites.clone();
  (!sites.is_empty()).then_some(Subject::Attribute {
    name,
    sites,
    holder,
  })
}

/// Returns every place that names `subject`: its sites when
/// `declarations` is set, and its uses, sorted by file and position.
#[must_use]
pub(crate) fn occurrences(
  snapshot: &Snapshot,
  subject: &Subject,
  declarations: bool,
) -> Vec<(SourceFile, TextRange)> {
  let db = &snapshot.db;
  let mut found = Vec::new();
  match subject {
    Subject::Attribute { name, sites, .. } => {
      if declarations {
        found.extend(sites.iter().map(|site| (site.file, site.name_range)));
      }
      found.extend(
        attribute_uses(db, sites, name)
          .uses
          .into_iter()
          .map(|found| (found.file, found.range)),
      );
      // A key of a `rec` set is a variable too.
      for site in sites {
        found.extend(lexical(snapshot, *site, false));
      }
    },
    Subject::Parameter { name, site } => {
      found.extend(lexical(snapshot, *site, declarations));
      for call in call_sites(db, site.file) {
        let Some(arguments) = call.arguments else {
          continue;
        };
        if let Passed::Keys(keys) = passed(db, call.file, arguments, name) {
          found.extend(keys.into_iter().map(|key| (call.file, key.range)));
        }
      }
    },
  }
  found.sort_by(|left, right| {
    (left.0.path(db), left.1.start()).cmp(&(right.0.path(db), right.1.start()))
  });
  found.dedup();
  found
}

/// Returns the lexical references of the variable `site` defines, if it
/// defines one, with its sites when `declarations` is set.
fn lexical(snapshot: &Snapshot, site: Site, declarations: bool) -> Vec<(SourceFile, TextRange)> {
  let map = scopes(&snapshot.db, site.file);
  let Some(definition) = map
    .definition_at(site.name_range.start())
    .filter(|definition| {
      definition
        .sites
        .iter()
        .any(|candidate| candidate.name_range == site.name_range)
    })
  else {
    return Vec::new();
  };
  let mut found = Vec::new();
  if declarations {
    found.extend(
      definition
        .sites
        .iter()
        .map(|candidate| (site.file, candidate.name_range)),
    );
  }
  found.extend(
    map
      .references_to(definition.id)
      .map(|reference| (site.file, reference.range)),
  );
  found
}

fn place(snapshot: &Snapshot, file: SourceFile, offset: TextSize) -> String {
  let text = file.text(&snapshot.db);
  let line = LineIndex::new(&text)
    .position(&text, offset, PositionEncoding::Utf8)
    .line
    + 1;
  format!("{}:{line}", snapshot.display(file.path(&snapshot.db)))
}

/// Require a complete index before editing across files. Multiple paths
/// can lead to the same use, so deduplicate before checking for overlap.
pub(crate) fn rename(
  snapshot: &Snapshot,
  subject: &Subject,
  new: &NewName,
) -> Result<Edits, String> {
  if !snapshot.indexed {
    return Err("retry rename after workspace indexing finishes".to_owned());
  }
  let mut edits = Edits::new();
  match subject {
    Subject::Attribute {
      name,
      sites,
      holder,
    } => rename_attribute(snapshot, name, sites, holder, new, &mut edits)?,
    Subject::Parameter { name, site } => {
      rename_parameter(snapshot, name, *site, new, &mut edits)?;
    },
  }
  for list in edits.values_mut() {
    list.sort_by_key(|edit| (edit.range.start(), edit.range.end()));
    list.dedup();
    rename::sort_disjoint(list)?;
  }
  Ok(edits)
}

/// Update every defining site and static read (`e.a`, `e.a or d`, `e ? a`).
/// Refuse collisions and ambiguous reads through unknown sets, dynamic
/// keys or `with`. A recursive key also binds a lexical variable.
fn rename_attribute(
  snapshot: &Snapshot,
  name: &str,
  sites: &[Site],
  holder: &Type,
  new: &NewName,
  edits: &mut Edits,
) -> Result<(), String> {
  let db = &snapshot.db;
  if new.value == name {
    return Ok(());
  }
  if let Some(existing) = holder.field(&new.value) {
    let at = existing.sites.first().map_or_else(String::new, |site| {
      format!(
        " at {}",
        place(snapshot, site.file, site.name_range.start())
      )
    });
    return Err(format!("attribute `{}` already exists{at}", new.value));
  }
  visible(snapshot, name, sites)?;
  let search = attribute_uses(db, sites, name);
  if let Some(unknown) = search.unknown.first() {
    return Err(format!(
      "cannot resolve a possible reference to `{name}` at {}",
      place(snapshot, unknown.file, unknown.range.start())
    ));
  }
  if let Some(with) = search.uses.iter().find(|found| found.kind == UseKind::With) {
    return Err(format!(
      "cannot rename `{name}` through `with` at {}",
      place(snapshot, with.file, with.range.start())
    ));
  }
  // The sites: keys are renamed in place, `inherit`s rewritten; a key of a
  // `rec` set renames its variable too.
  let mut renamed_lexically = HashSet::new();
  for site in sites {
    let analysis = Analysis::of_file(snapshot, site.file);
    let lexical = lexical(snapshot, *site, true);
    if !lexical.is_empty() {
      if renamed_lexically.insert(site.file) {
        let local = rename::edits(&analysis, site.name_range.start(), new)?;
        edits.entry(site.file).or_default().extend(local);
      }
      continue;
    }
    let node = analysis.node(site.node).ok_or("a site vanished")?;
    if let Some(inherit) = Inherit::cast(node) {
      let source = inherit_source(inherit).map(Node::id);
      let mut local = Vec::new();
      rename::inherit_site(
        &analysis,
        name,
        None,
        site.node,
        site.name_range,
        source,
        new,
        &mut local,
      )?;
      edits.entry(site.file).or_default().extend(local);
    } else {
      edits
        .entry(site.file)
        .or_default()
        .push(TextEdit::replace(site.name_range, &new.text));
    }
  }
  for found in &search.uses {
    match found.kind {
      UseKind::Select | UseKind::Test => {
        edits
          .entry(found.file)
          .or_default()
          .push(TextEdit::replace(found.range, &new.text));
      },
      UseKind::InheritFrom => {
        let analysis = Analysis::of_file(snapshot, found.file);
        let edit = inherit_from_use(&analysis, found, new).ok_or_else(|| {
          format!(
            "cannot rewrite the `inherit` at {}",
            place(snapshot, found.file, found.range.start())
          )
        })?;
        edits.entry(found.file).or_default().extend(edit);
      },
      UseKind::With => {},
    }
  }
  Ok(())
}

/// Rewrites `inherit (e) a;`, whose name `found` reads the renamed
/// attribute, into `a = (e).new;`, so the name it binds stays.
fn inherit_from_use(
  analysis: &Analysis,
  found: &nib_analysis::uses::Use,
  new: &NewName,
) -> Option<Vec<TextEdit>> {
  let inherit = Inherit::cast(analysis.element(found.element)?.parent()?)?;
  let key = analysis.slice(found.range);
  let open = inherit.syntax().token(SyntaxKind::LeftParen)?;
  let close = inherit.syntax().token(SyntaxKind::RightParen)?;
  let source = analysis.slice(TextRange::new(open.range().start(), close.range().end()));
  let binding = format!("{key} = {source}.{};", new.text);
  let removed = with_blanks_before(analysis.text(), found.range);
  Some(split_inherit(inherit, removed, &binding))
}

/// Follows explicit argument sets at `import ./f.nix { a = 1; }` and
/// `callPackage ./f.nix { a = 1; }`. Rewrite `inherit a;` as `new = a;`.
/// Rejects module arguments, indirect calls, nonliteral sets, implicit
/// package arguments and duplicate keys.
fn rename_parameter(
  snapshot: &Snapshot,
  name: &str,
  site: Site,
  new: &NewName,
  edits: &mut Edits,
) -> Result<(), String> {
  let db = &snapshot.db;
  let callee = Analysis::of_file(snapshot, site.file);
  edits
    .entry(site.file)
    .or_default()
    .extend(rename::edits(&callee, site.name_range.start(), new)?);
  for call in call_sites(db, site.file) {
    let at = place(snapshot, call.file, call.import.range.start());
    let arguments = match call.kind {
      CallKind::Module => {
        return Err(format!(
          "{} receives `{name}` as a module argument at {at}",
          snapshot.display(site.file.path(db))
        ));
      },
      CallKind::NotCalled => {
        return Err(format!(
          "cannot determine callers of {} imported at {at}",
          snapshot.display(site.file.path(db))
        ));
      },
      CallKind::CallPackage | CallKind::Import => {
        call
          .arguments
          .ok_or_else(|| format!("the call at {at} has no arguments"))?
      },
    };
    let keys = match passed(db, call.file, arguments, name) {
      Passed::Keys(keys) => keys,
      Passed::Unknown => {
        return Err(format!("expected a literal argument set at {at}"));
      },
    };
    if let Passed::Keys(existing) = passed(db, call.file, arguments, &new.value)
      && !existing.is_empty()
    {
      return Err(format!("call at {at} already passes `{}`", new.value));
    }
    if keys.is_empty() && call.kind == CallKind::CallPackage {
      return Err(format!(
        "`callPackage` supplies `{name}` automatically at {at}"
      ));
    }
    let analysis = Analysis::of_file(snapshot, call.file);
    for key in keys {
      let node = analysis.node(key.node).ok_or("a key vanished")?;
      if let Some(inherit) = Inherit::cast(node) {
        let mut local = Vec::new();
        rename::inherit_site(
          &analysis,
          name,
          None,
          key.node,
          key.range,
          inherit_source(inherit).map(Node::id),
          new,
          &mut local,
        )?;
        edits.entry(call.file).or_default().extend(local);
      } else {
        edits
          .entry(call.file)
          .or_default()
          .push(TextEdit::replace(key.range, &new.text));
      }
    }
  }
  Ok(())
}
