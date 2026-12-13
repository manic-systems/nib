//! Nix merges `a.b = 1; a.c = 2;` into `a = { b = 1; c = 2; };`.
//! Move one level at a time. Recursive sets introduce a scope and dynamic
//! components can change where names resolve. Restrict the rewrite to
//! static paths and nonrecursive inner sets.

use nib_analysis::{
  Parsed,
  nixon::{
    Node,
    SyntaxKind,
    TextRange,
    ast::{AstNode as _, AttributeComponent, AttributeEntry, Binding, Expression, Inherit},
  },
  syntax::{
    component_range,
    has_comment,
    inherit_source,
    is_identifier,
    is_recursive_set,
    trimmed_range,
  },
};
use nib_lint::{TextEdit, edit::entry_node};

use super::{Refactoring, Request, has_comment_in, line_indent, starts_line};
use crate::ide::cursor::{best_token, slice};

pub(super) fn offer(request: &Request<'_>) -> Vec<Refactoring> {
  let Some(binding) = binding_at(request) else {
    return Vec::new();
  };
  let mut found = Vec::new();
  found.extend(flatten(request, binding));
  found.extend(nest(request, binding));
  found
}

fn binding_at<'a>(request: &Request<'a>) -> Option<Binding<'a, 'a>> {
  let token = best_token(&request.analysis.parsed, request.range.start())?;
  let path = token
    .ancestors()
    .find(|node| node.kind() == SyntaxKind::AttributePath)?;
  if !trimmed_range(path).contains_range(request.range) {
    return None;
  }
  let binding = Binding::cast(path.parent()?)?;
  matches!(
    binding.syntax().parent()?.kind(),
    SyntaxKind::AttributeSet | SyntaxKind::LetIn | SyntaxKind::LegacyLet
  )
  .then_some(binding)
}

fn static_path(binding: Binding<'_, '_>) -> Option<Vec<String>> {
  binding
    .path()?
    .components()
    .map(|component| {
      match component {
        AttributeComponent::Interpolation(_) => None,
        other => other.static_name().map(std::borrow::Cow::into_owned),
      }
    })
    .collect()
}

/// Returns whether another entry of `container` than `except` binds
/// `name` as a whole: `name = ...;` or `inherit name;`.
fn bound_whole(container: Node<'_, '_>, except: &[Node<'_, '_>], name: &str) -> bool {
  container.child_nodes().any(|entry| {
    if except.contains(&entry) {
      return false;
    }
    if let Some(binding) = Binding::cast(entry) {
      return static_path(binding).is_some_and(|path| path.len() == 1 && path[0] == name);
    }
    Inherit::cast(entry).is_some_and(|inherit| {
      inherit
        .attributes()
        .any(|component| component.static_name().as_deref() == Some(name))
    })
  })
}

fn flatten(request: &Request<'_>, binding: Binding<'_, '_>) -> Option<Refactoring> {
  let text = request.text();
  let container = binding.syntax().parent()?;
  let path = static_path(binding)?;
  let first = path.first()?;
  if bound_whole(container, &[binding.syntax()], first) && path.len() == 1 {
    return None;
  }
  let Some(Expression::AttributeSet(set)) = binding.value() else {
    return None;
  };
  if is_recursive_set(set) {
    return None;
  }
  let entries = set.entries().collect::<Vec<_>>();
  let (Some(first_entry), Some(last_entry)) = (entries.first(), entries.last()) else {
    return None;
  };
  let whole = trimmed_range(binding.syntax());
  let kept = TextRange::new(
    trimmed_range(entry_node(*first_entry)).start(),
    trimmed_range(entry_node(*last_entry)).end(),
  );
  if has_comment_in(
    binding.syntax(),
    TextRange::new(whole.start(), kept.start()),
  ) || has_comment_in(binding.syntax(), TextRange::new(kept.end(), whole.end()))
  {
    return None;
  }
  let prefix = slice(text, trimmed_range(binding.path()?.syntax()));
  let mut edits = vec![
    TextEdit::delete(TextRange::new(whole.start(), kept.start())),
    TextEdit::delete(TextRange::new(kept.end(), whole.end())),
  ];
  for entry in &entries {
    match entry {
      AttributeEntry::Binding(inner) => {
        static_path(*inner)?;
        edits.push(TextEdit::insert(
          trimmed_range(inner.syntax()).start(),
          format!("{prefix}."),
        ));
      },
      AttributeEntry::Inherit(inherit) => {
        edits.push(TextEdit::replace(
          trimmed_range(inherit.syntax()),
          flatten_inherit(text, *inherit, prefix)?,
        ));
      },
    }
  }
  let outer = starts_line(text, whole.start()).then(|| line_indent(text, whole.start()));
  let inner = starts_line(text, kept.start()).then(|| line_indent(text, kept.start()));
  if let (Some(outer), Some(inner)) = (outer, inner)
    && let Some(extra) = inner.strip_prefix(outer)
  {
    reindent(&request.analysis.parsed, kept, &mut edits, |indent| {
      indent.strip_prefix(extra).unwrap_or(indent).to_owned()
    });
  }
  Some(Refactoring::new(
    format!("Flatten into `{prefix}.…` bindings"),
    gen_lsp_types::CodeActionKind::RefactorRewrite,
    edits,
  ))
}

/// Expand `inherit x;` to `a.x = x;` and `inherit (s) x;` to `a.x = s.x;`.
/// A shared source may be evaluated once per name after expansion.
fn flatten_inherit(text: &str, inherit: Inherit<'_, '_>, prefix: &str) -> Option<String> {
  let source = match inherit_source(inherit) {
    Some(source) if is_simple_source(source) => Some(slice(text, trimmed_range(source))),
    Some(_) => return None,
    None => None,
  };
  let mut bindings = Vec::new();
  for component in inherit.attributes() {
    let name = match component {
      AttributeComponent::Interpolation(_) => return None,
      other => other.static_name()?.into_owned(),
    };
    let key = slice(text, component_range(component));
    let value = match source {
      Some(source) => format!("{source}.{key}"),
      None if is_identifier(&name) => name,
      None => return None,
    };
    bindings.push(format!("{prefix}.{key} = {value};"));
  }
  (!bindings.is_empty()).then(|| bindings.join(" "))
}

/// Returns whether an `inherit` source can be repeated once per name: a
/// name, or a `.` selection of names without `or`, and no comments.
fn is_simple_source(source: Node<'_, '_>) -> bool {
  !has_comment(source)
    && match source.kind() {
      SyntaxKind::Literal => source.token(SyntaxKind::Identifier).is_some(),
      SyntaxKind::Select => {
        source.token(SyntaxKind::OrKeyword).is_none()
          && source.child_nodes().all(|child| {
            match child.kind() {
              SyntaxKind::AttributePath => child.child_nodes().next().is_none(),
              _ => is_simple_source(child),
            }
          })
      },
      _ => false,
    }
}

fn nest(request: &Request<'_>, binding: Binding<'_, '_>) -> Option<Refactoring> {
  let text = request.text();
  let container = binding.syntax().parent()?;
  let path = static_path(binding)?;
  if path.len() < 2 {
    return None;
  }
  let name = &path[0];
  let entries = container
    .child_nodes()
    .filter(|node| Binding::cast(*node).is_some() || Inherit::cast(*node).is_some())
    .collect::<Vec<_>>();
  let in_group = |node: Node<'_, '_>| {
    Binding::cast(node)
      .and_then(Binding::path)
      .and_then(|path| path.components().next())
      .and_then(AttributeComponent::static_name)
      .is_some_and(|first| *first == **name)
  };
  let group = entries
    .iter()
    .copied()
    .filter(|node| in_group(*node))
    .collect::<Vec<_>>();
  if bound_whole(container, &[], name) {
    return None;
  }
  let first_index = entries.iter().position(|node| in_group(*node))?;
  let contiguous = entries[first_index..first_index + group.len()]
    .iter()
    .all(|node| in_group(*node));
  if !contiguous {
    return None;
  }
  let mut edits = Vec::new();
  for node in &group {
    let member = Binding::cast(*node)?;
    let member_path = static_path(member)?;
    if member_path.len() < 2 {
      return None;
    }
    let mut components = member.path()?.components();
    let head = components.next()?;
    let next = components.next()?;
    let removed = TextRange::new(component_range(head).start(), component_range(next).start());
    if has_comment_in(*node, removed) {
      return None;
    }
    edits.push(TextEdit::delete(removed));
  }
  let span = TextRange::new(
    trimmed_range(*group.first()?).start(),
    trimmed_range(*group.last()?).end(),
  );
  let key = slice(text, component_range(binding.path()?.components().next()?));
  let (open, close) = if slice(text, span).contains('\n') {
    let indent = line_indent(text, span.start());
    reindent(&request.analysis.parsed, span, &mut edits, |indent| {
      format!("{indent}  ")
    });
    (format!("{key} = {{\n{indent}  "), format!("\n{indent}}};"))
  } else {
    (format!("{key} = {{ "), " };".to_owned())
  };
  // The first member's removed head starts where the opening goes: one
  // replacement, since clients order an insertion and a deletion at one
  // offset differently.
  match edits
    .iter_mut()
    .find(|edit| edit.range.start() == span.start())
  {
    Some(first) => first.replacement.insert_str(0, &open),
    None => edits.push(TextEdit::insert(span.start(), open)),
  }
  edits.push(TextEdit::insert(span.end(), close));
  Some(Refactoring::new(
    format!("Nest into `{key} = {{ … }}`"),
    gen_lsp_types::CodeActionKind::RefactorRewrite,
    edits,
  ))
}

/// Adds edits changing the indentation after every line break in the
/// whitespace between tokens of `range` with `change`.
fn reindent(
  parsed: &Parsed,
  range: TextRange,
  edits: &mut Vec<TextEdit>,
  change: impl Fn(&str) -> String,
) {
  let mut token = parsed.token_at_offset(range.start()).right_biased();
  while let Some(current) = token {
    if current.range().start() >= range.end() {
      break;
    }
    if current.kind() == SyntaxKind::Whitespace
      && range.contains_range(current.range())
      && current.text().contains('\n')
    {
      let reindented = current
        .text()
        .split('\n')
        .enumerate()
        .map(|(index, line)| {
          if index == 0 || line.contains(['\r']) {
            line.to_owned()
          } else {
            change(line)
          }
        })
        .collect::<Vec<_>>()
        .join("\n");
      if reindented != current.text() {
        edits.push(TextEdit::replace(current.range(), reindented));
      }
    }
    token = current.next_token();
  }
}
