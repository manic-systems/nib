use nib_analysis::{
  nixon::{
    Node,
    TextRange,
    ast::{AstNode as _, Select},
  },
  syntax::{component_range, identifier_reference},
};

use crate::{Context, Fix, TextEdit, edit::trimmed_range};

define_rule! {
  UNQUALIFIED_LIB_FUNCTION {
    name: "unqualified-lib-function",
    summary: "Unqualified `lib` alias",
    category: Style,
    default: Off(Warning),
    check: nodes(Select => check),
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(select) = Select::cast(node) else {
    return;
  };
  let Some(value) = select
    .value()
    .map(nib_analysis::nixon::ast::AstNode::syntax)
  else {
    return;
  };
  let Some(variable) = identifier_reference(value) else {
    return;
  };
  if !matches!(nib_analysis::origin::of(context.db(),context.file(),value.id()).package(),Some([key]) if key=="lib")
  {
    return;
  }
  let Some(first) = select.path().and_then(|path| path.components().next()) else {
    return;
  };
  let Some(name) = first.static_name() else {
    return;
  };
  let library = nib_analysis::library::for_file(context.db(), context.file());
  let Some(sub) = library.exports.get(name.as_ref()) else {
    return;
  };
  let root = variable.text();
  let component = component_range(first);
  let range = TextRange::new(trimmed_range(value).start(), component.end());
  context
    .report(range, format!("use `{root}.{sub}.{name}`"))
    .fix(Fix::unsafe_(format!("Use `{root}.{sub}.{name}`"), vec![
      TextEdit::insert(component.start(), format!("{sub}.")),
    ]));
}
