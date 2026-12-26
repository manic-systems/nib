pub(crate) mod call;
pub(crate) mod cross;
pub(crate) mod cursor;
pub(crate) mod describe;
pub(crate) mod evaluated;
pub(crate) mod fetcher;
pub(crate) mod paths;

use std::{fmt::Write as _, path::PathBuf};

use nib_analysis::{
  Database,
  ScopeMap,
  SourceFile,
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextRange,
    TokenNode,
    ast::{
      Apply,
      AstNode as _,
      AttributeComponent,
      AttributePath,
      Binding,
      HasAttribute,
      Inherit,
      Select,
      With,
    },
  },
  scope::WithId,
  syntax::trimmed_range,
  types::{Doc, Field, Function, Limits, Type, callee_type, parameter_of, show, type_of},
};
use nib_eval::{Builtin, Builtins};
use nib_lint::TextEdit;

#[must_use]
pub(crate) fn outermost_parentheses<'doc, 'src>(mut node: Node<'doc, 'src>) -> Node<'doc, 'src> {
  while let Some(parent) = node.parent()
    && parent.kind() == SyntaxKind::Parenthesized
  {
    node = parent;
  }
  node
}

pub(crate) struct PathAttribute<'doc> {
  /// The value a selection or `?` reads from, or the set a key is in.
  pub base:      Node<'doc, 'doc>,
  pub key:       bool,
  /// The type of the set holding the attribute.
  pub holder:    Type,
  pub name:      String,
  pub component: AttributeComponent<'doc, 'doc>,
}

impl PathAttribute<'_> {
  /// Returns the attribute's field, when the holder's type has it.
  #[must_use]
  pub(crate) fn field(&self) -> Option<&Field> {
    self.holder.field(&self.name)
  }
}

/// Returns the attribute the component of `path` covering `range` names,
/// when it and every component before it are static and `path` is a key
/// of a binding in a set literal or follows a selection or `?`.
#[must_use]
pub(crate) fn path_attribute<'doc>(
  db: &Database,
  file: SourceFile,
  path: AttributePath<'doc, 'doc>,
  range: TextRange,
) -> Option<PathAttribute<'doc>> {
  let holder = path.syntax().parent()?;
  let (base, key) = if holder.kind() == SyntaxKind::Binding {
    let set = holder.parent()?;
    (set.kind() == SyntaxKind::AttributeSet).then_some((set, true))?
  } else {
    let value = Select::cast(holder)
      .and_then(Select::value)
      .or_else(|| HasAttribute::cast(holder).and_then(HasAttribute::value))?;
    (value.syntax(), false)
  };
  let mut current = type_of(db, file, base.id());
  for component in path.components() {
    let name = component.static_name()?.into_owned();
    if component.range().contains_range(range) {
      return Some(PathAttribute {
        base,
        key,
        holder: current,
        name,
        component,
      });
    }
    current = current.attribute(db, &name);
  }
  None
}

/// Returns `text` for a label, or `…` when it is long or spans lines.
#[must_use]
pub(crate) fn short_text(text: &str) -> String {
  if text.len() > 40 || text.contains('\n') {
    "…".to_owned()
  } else {
    text.to_owned()
  }
}

/// Returns documentation as Markdown, or as plain text for clients
/// without Markdown.
#[must_use]
pub(crate) const fn documentation(value: String, markdown: bool) -> gen_lsp_types::Documentation {
  if markdown {
    gen_lsp_types::Documentation::MarkupContent(gen_lsp_types::MarkupContent {
      kind: gen_lsp_types::MarkupKind::Markdown,
      value,
    })
  } else {
    gen_lsp_types::Documentation::String(value)
  }
}

/// Returns `range` with the blanks before it, which removing a name from
/// an `inherit` that keeps other names removes too.
#[must_use]
pub(crate) fn with_blanks_before(text: &str, range: TextRange) -> TextRange {
  let kept = text[..range.start().as_usize()]
    .trim_end_matches([' ', '\t', '\n', '\r'])
    .len();
  TextRange::new(crate::convert::text_size(kept), range.end())
}

/// Replaces a name of `inherit` by `entry`, a binding or `inherit` with its
/// `;`: `entry` takes the place of an `inherit` naming nothing else;
/// otherwise `removed`, the name, goes and `entry` follows the `inherit`.
#[must_use]
pub(crate) fn split_inherit(
  inherit: Inherit<'_, '_>,
  removed: TextRange,
  entry: &str,
) -> Vec<TextEdit> {
  let whole = trimmed_range(inherit.syntax());
  if inherit.attributes().count() == 1 {
    vec![TextEdit::replace(whole, entry)]
  } else {
    vec![
      TextEdit::delete(removed),
      TextEdit::insert(whole.end(), format!(" {entry}")),
    ]
  }
}

#[must_use]
pub(crate) const fn is_keyword(kind: SyntaxKind) -> bool {
  matches!(
    kind,
    SyntaxKind::IfKeyword
      | SyntaxKind::ThenKeyword
      | SyntaxKind::ElseKeyword
      | SyntaxKind::AssertKeyword
      | SyntaxKind::WithKeyword
      | SyntaxKind::LetKeyword
      | SyntaxKind::InKeyword
      | SyntaxKind::RecKeyword
      | SyntaxKind::InheritKeyword
      | SyntaxKind::OrKeyword
  )
}

/// Returns the record of the builtin a global name stands for: `map` and
/// `__add` are `builtins.map` and `builtins.add`.
#[must_use]
pub(crate) fn builtin_of_global<'a>(builtins: &'a Builtins, name: &str) -> Option<&'a Builtin> {
  builtin(builtins, name).or_else(|| {
    name
      .strip_prefix("__")
      .and_then(|name| builtin(builtins, name))
  })
}

#[must_use]
pub(crate) fn builtin<'a>(builtins: &'a Builtins, name: &str) -> Option<&'a Builtin> {
  builtins
    .builtins
    .binary_search_by(|builtin| builtin.name.as_str().cmp(name))
    .ok()
    .map(|index| &builtins.builtins[index])
}

/// Returns a builtin's one-line summary for completion details, such as
/// `builtin, 2 arguments: f list`.
#[must_use]
pub(crate) fn builtin_detail(builtin: &Builtin) -> String {
  let mut detail = String::from("builtin");
  match (builtin.arity, builtin.constant) {
    (Some(arity), _) => {
      let _ = write!(
        detail,
        " function, {arity} argument{}",
        if arity == 1 { "" } else { "s" }
      );
      if !builtin.args.is_empty() {
        let _ = write!(detail, ": {}", builtin.args.join(" "));
      }
    },
    (None, Some(true)) => {
      detail.push_str(" constant");
      if let Some(value_type) = &builtin.value_type {
        let _ = write!(detail, " ({value_type})");
      }
    },
    (None, _) => {},
  }
  if let Some(feature) = &builtin.experimental_feature {
    let _ = write!(detail, "; needs experimental feature `{feature}`");
  }
  detail
}

/// Returns a builtin's signature as called through `name`, such as
/// `builtins.foldl' op nul list`.
#[must_use]
pub(crate) fn builtin_signature(name: &str, builtin: &Builtin) -> String {
  let mut signature = name.to_owned();
  if builtin.args.is_empty() {
    if let Some(arity) = builtin.arity {
      for index in 1..=arity {
        let _ = write!(signature, " arg{index}");
      }
    }
  } else {
    for argument in &builtin.args {
      let _ = write!(signature, " {argument}");
    }
  }
  signature
}

/// Returns the notes shown with a builtin's documentation: the gating
/// feature and impurity.
#[must_use]
pub(crate) fn builtin_notes(builtin: &Builtin) -> Vec<String> {
  let mut notes = Vec::new();
  if let Some(feature) = &builtin.experimental_feature {
    notes.push(format!("Requires `{feature}`."));
  }
  if builtin.impure_only {
    notes.push("Unavailable in pure evaluation.".to_owned());
  }
  notes
}

/// Returns a type as shown in hovers, or `None` when nothing is known.
#[must_use]
pub(crate) fn show_type(db: &Database, ty: &Type) -> Option<String> {
  (!ty.is_unknown()).then(|| show(db, ty, Limits::DEFAULT))
}

/// Returns a type as shown in completion details: one short line.
#[must_use]
pub(crate) fn short_type(db: &Database, ty: &Type) -> Option<String> {
  (!ty.is_unknown()).then(|| show(db, ty, Limits::SHORT))
}

/// Returns the name of the builtin an attribute is, if it is one.
#[must_use]
pub(crate) fn builtin_field(field: &Field) -> Option<&str> {
  match &field.doc {
    Some(Doc::Builtin(name)) => Some(name),
    _ => None,
  }
}

#[must_use]
pub(crate) fn with_namespace(
  db: &Database,
  file: SourceFile,
  map: &ScopeMap,
  with: WithId,
) -> Type {
  let parsed = nib_analysis::parse(db, file);
  parsed
    .document()
    .element(map.with_scope(with).node)
    .and_then(Element::as_node)
    .and_then(With::cast)
    .and_then(With::scope)
    .map_or(Type::Unknown, |scope| {
      type_of(db, file, scope.syntax().id())
    })
}

/// The set containing the key under the cursor, only at its first component.
#[must_use]
pub(crate) fn argument_set<'doc>(token: TokenNode<'doc, 'doc>) -> Option<Node<'doc, 'doc>> {
  let path = AttributePath::cast(token.parent())?;
  if path.components().next()?.range() != token.range() {
    return None;
  }
  let binding = path.syntax().parent()?;
  let set = binding.parent()?;
  Binding::cast(binding)?;
  (set.kind() == SyntaxKind::AttributeSet).then_some(set)
}

/// The parameter row shared by completion, signatures and navigation.
#[derive(Default)]
pub(crate) struct Arguments {
  pub parameter: Type,
  pub pending:   bool,
  pub builder:   Option<String>,
  pub excluded:  Vec<String>,
  pub package:   bool,
  pub contract:  nib_analysis::arguments::Contract,
}

/// Finds the call and its accepted keys together. A set inside a lambda or
/// let body belongs to the call only for builders using final attributes.
pub(crate) fn arguments<'a>(
  snapshot: &crate::Snapshot,
  file: SourceFile,
  set: Node<'a, 'a>,
) -> Option<(Apply<'a, 'a>, Arguments)> {
  use nib_analysis::{
    arguments::{PackageFunction, extension_parameter},
    callee::{self, Derivation},
    resolve::unparenthesise,
  };
  if set.kind() != SyntaxKind::AttributeSet {
    return None;
  }
  let call = set.ancestors().find_map(Apply::cast)?;
  let value = call.argument()?;
  if callee::arguments(value)?.syntax() != set {
    return None;
  }
  let direct = unparenthesise(value.syntax()) == set;
  let db = &snapshot.db;
  let parsed = nib_analysis::parse(db, file);
  let mut args = Arguments::default();
  if let Some(drv) = Derivation::resolve(db, file, call, &parsed) {
    args.builder = Some(drv.name.to_owned());
    if let Some(extension) = drv.extension {
      (args.parameter, args.excluded) = extension_parameter(file, extension)?;
      args.package = true;
      return Some((call, args));
    }
  }
  if let Some(function) = callee(db, file, call) {
    args.parameter = parameter_of(db, &function);
  } else if let Some(function) = PackageFunction::resolve(db, file, call) {
    use crate::evaluation::SessionState;
    let (fields, pending) = match &snapshot.signatures {
      SessionState::Ready(session) => session.parameters(&function),
      SessionState::Opening => (None, true),
      SessionState::Unavailable => (None, false),
    };
    if let Some(name) = fields.as_deref().and_then(|f| function.builder_name(f)) {
      args.builder = Some(name.to_owned());
    }
    args.pending = pending;
    args.package = true;
    args.contract = function.contract();
    if direct || args.builder.is_some() {
      args.parameter = function.parameter(db, fields.as_deref());
    }
  }
  (direct || args.builder.is_some() || args.pending).then_some((call, args))
}

/// A parameter's default, including values supplied by a wrapper.
pub(crate) fn parameter_default(db: &Database, field: &Field) -> Option<String> {
  let site = field.sites.first()?;
  let parsed = nib_analysis::parse(db, site.file);
  let node = parsed.document().element(site.node)?.as_node()?;
  if field.optional
    && let Some(binding) = Binding::cast(node)
  {
    return Some(binding.value()?.syntax().text().trim().to_owned());
  }
  describe::parameter_default(node)
}

/// Returns the function a call's argument is passed to, if known: for
/// `callPackage ./x.nix { }` the function of `x.nix`.
#[must_use]
pub(crate) fn callee(
  db: &Database,
  file: SourceFile,
  call: Apply<'_, '_>,
) -> Option<std::sync::Arc<Function>> {
  match callee_type(db, file, call.syntax().id()) {
    Type::Function(function) => Some(function),
    _ => None,
  }
}

/// Resolves a key in a literal argument set to its parameter. For example,
/// `name` in `callPackage ./x.nix { name = 1; }` refers to the parameter in
/// `x.nix`.
#[must_use]
pub(crate) fn parameter_for_key(
  snapshot: &crate::Snapshot,
  file: SourceFile,
  token: TokenNode<'_, '_>,
) -> Option<Field> {
  let (_, args) = arguments(snapshot, file, argument_set(token)?)?;
  args.parameter.field(token.text()).cloned()
}

pub(crate) struct FieldInfo {
  /// Empty if the field has no definition site.
  pub path:    PathBuf,
  /// The first defining binding, `inherit` or parameter, cut like a local
  /// excerpt.
  pub excerpt: Option<String>,
  pub ty:      Option<String>,
  /// The value's type on one line, when known.
  pub short:   Option<String>,
  pub doc:     Option<String>,
}

impl FieldInfo {
  #[must_use]
  pub(crate) fn of(db: &Database, field: &Field) -> Self {
    let mut info = Self {
      path:    PathBuf::new(),
      excerpt: None,
      ty:      None,
      short:   None,
      doc:     None,
    };
    if let Some(site) = field.sites.first() {
      info.path.clone_from(site.file.path(db));
      let parsed = nib_analysis::parse(db, site.file);
      if let Some(node) = parsed
        .document()
        .element(site.node)
        .and_then(Element::as_node)
      {
        info.excerpt = Some(describe::excerpt(node));
      }
    }
    let ty = field.ty(db);
    info.ty = show_type(db, &ty);
    info.short = short_type(db, &ty);
    info.doc = match field.doc(db) {
      Some(Doc::Text(text)) => Some(text.to_string()),
      Some(Doc::Builtin(_)) | None => None,
    };
    info
  }
}

/// Lower scores favour short names and compact, early matches.
pub(crate) fn fuzzy_score(name: &str, text: &str) -> Option<usize> {
  if text.is_empty() {
    return Some(name.len());
  }
  // The span the characters are found in, plus a penalty for starting
  // late: `nginx` finds `services.nginx.enable` before
  // `services.nginx-sso.enable`, which spans as much but is longer.
  // Case is ignored, Unicode's included.
  let mut chars = text.chars().flat_map(char::to_lowercase).peekable();
  let mut first = None;
  let mut last = 0;
  let lowered = name
    .char_indices()
    .flat_map(|(index, c)| c.to_lowercase().map(move |c| (index, c)));
  for (index, c) in lowered {
    if chars.peek() == Some(&c) {
      chars.next();
      first.get_or_insert(index);
      last = index;
    }
  }
  if chars.peek().is_some() {
    return None;
  }
  let first = first.unwrap_or_default();
  Some((last - first) * 4 + first + name.len())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn fuzzy_ranking() {
    let fuzzy = |name| fuzzy_score(name, "nginx");
    assert!(fuzzy("services.nginx.enable") < fuzzy("services.nginx-sso.enable"));
    assert!(fuzzy("services.nginx.enable") < fuzzy("services.n.g.i.n.x"));
    assert_eq!(fuzzy("services.apache"), None);
    assert!(fuzzy_score("grüße", "GRÜ").is_some());
  }
}
