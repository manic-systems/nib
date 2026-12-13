use std::collections::BTreeMap;

use nib_analysis::{library, origin, syntax::inherit_source};

use super::prelude::*;
use crate::edit::insert_after_entry;

define_rule! {
  UNQUALIFIED_LIB_FUNCTION {
    name: "unqualified-lib-function",
    summary: "Unqualified `lib` alias",
    category: Style,
    default: Off(Warning),
    check: nodes(Select, Inherit => check),
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  if let Some(inherit) = Inherit::cast(node) {
    check_inherit(context, inherit);
    return;
  }
  let Some(select) = Select::cast(node) else {
    return;
  };
  let Some(root) = select
    .value()
    .and_then(|v| library_root(context, v.syntax()))
  else {
    return;
  };
  let Some(first) = select.path().and_then(|path| path.components().next()) else {
    return;
  };
  let Some(name) = first.static_name() else {
    return;
  };
  let library = library::for_file(context.db(), context.file());
  let Some(sub) = library.exports.get(name.as_ref()) else {
    return;
  };
  let component = component_range(first);
  let range = TextRange::new(root.range().start(), component.end());
  let root = root.text();
  context
    .report(range, format!("use `{root}.{sub}.{name}`"))
    .fix(Fix::unsafe_(format!("Use `{root}.{sub}.{name}`"), vec![
      TextEdit::insert(component.start(), format!("{sub}.")),
    ]));
}

fn library_root<'a>(context: &Context<'_>, value: Node<'a, 'a>) -> Option<TokenNode<'a, 'a>> {
  let root = identifier_reference(value)?;
  let origin = origin::of(context.db(), context.file(), value.id());
  matches!(origin.package(), Some([key]) if key == "lib").then_some(root)
}

fn check_inherit<'a>(context: &mut Context<'a>, inherit: Inherit<'a, 'a>) {
  let Some(root) = inherit_source(inherit).and_then(|v| library_root(context, v)) else {
    return;
  };
  let node = inherit.syntax();
  let library = library::for_file(context.db(), context.file());
  let mut groups = BTreeMap::new();
  for key in inherit.attributes() {
    if let Some(name) = key.static_name()
      && let Some(module) = library.exports.get(name.as_ref())
    {
      groups.entry(module).or_insert_with(Vec::new).push(key);
    }
  }
  let count = inherit.attributes().count();
  for (module, keys) in groups {
    let source = format!("{}.{module}", root.text());
    let title = format!("Inherit from `{source}`");
    let fix = if keys.len() == count {
      Some(Fix::unsafe_(title, vec![TextEdit::insert(
        root.range().end(),
        format!(".{module}"),
      )]))
    } else if inherit.semicolon_token().is_some() && !has_comment(node) {
      let text = context.text();
      let mut entry = format!("inherit ({source})");
      let mut edits = Vec::new();
      for &key in &keys {
        let element = component_element(key);
        entry.push(' ');
        entry.push_str(element.text().trim());
        edits.push(remove_entry(text, element));
      }
      entry.push(';');
      edits.push(insert_after_entry(text, node, &entry));
      Some(Fix::unsafe_(title, edits))
    } else {
      None
    };
    context
      .report(component_range(keys[0]), format!("inherit from `{source}`"))
      .maybe_fix(fix);
  }
}
