use nib_analysis::{
  callee::{binding, has_entry, sibling_string, single_name},
  nixon::ast::{
    AstNode as _,
    AttributeEntry,
    AttributeSet,
    Binding,
    Expression,
    Lambda,
    StringPart,
  },
};

use crate::{Context, Fix, TextEdit, edit::trimmed_range};

define_rule! {
  FETCHER_TAG {
    name: "fetcher-tag",
    summary: "Possible release tag in `rev`",
    category: Style,
    default: Off(Hint),
    check: derivation(check),
  }
}

fn check<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  let drv = build.drv;
  let Some(rev) = release_revision(context, drv.attrs) else {
    return;
  };
  let Some(path) = rev.path() else { return };
  let range = trimmed_range(path.syntax());
  context
    .report(range, "use `tag` if this revision is a release tag")
    .note("verify the tag and source hash")
    .fix(Fix::unsafe_("Fetch by tag", vec![TextEdit::replace(
      range, "tag",
    )]));
}

fn release_revision<'a>(
  context: &Context<'a>,
  attrs: AttributeSet<'a, 'a>,
) -> Option<Binding<'a, 'a>> {
  let version = sibling_string(attrs, "version")?;
  if !version.contains('.')
    || !version
      .split('.')
      .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
  {
    return None;
  }
  let Expression::Apply(fetch) = binding(attrs, "src")?.value()? else {
    return None;
  };
  let origin = nib_analysis::origin::of(
    context.db(),
    context.file(),
    fetch.function()?.syntax().id(),
  );
  let contract = origin.fetcher()?;
  let Expression::AttributeSet(args) = fetch.argument()? else {
    return None;
  };
  if !contract.revision_choice()
    || args.is_recursive()
    || has_entry(args, "tag")
    || !["owner", "repo"].iter().all(|key| has_entry(args, key))
    || !args.entries().all(|entry| {
      match entry {
        AttributeEntry::Binding(binding) => single_name(binding).is_some(),
        AttributeEntry::Inherit(inherit) => {
          inherit
            .attributes()
            .all(|name| name.static_name().is_some())
        },
      }
    })
  {
    return None;
  }
  let rev = binding(args, "rev")?;
  let value = match rev.value()? {
    Expression::String(s) => {
      let mut parts = s.parts();
      let mut first = parts.next()?;
      if matches!(first, StringPart::Fragment(t) if t.text()=="v") {
        first = parts.next()?;
      }
      let StringPart::Interpolation(i) = first else {
        return None;
      };
      if parts.next().is_some() {
        return None;
      }
      i.expression()?.syntax()
    },
    expr => expr.syntax(),
  };
  let map = context.scopes();
  let (subject, scope) = if attrs.is_recursive() {
    (value, attrs.syntax())
  } else {
    let lambda = Lambda::cast(attrs.syntax().parent()?)?;
    let Expression::Select(select) = Expression::cast(value)? else {
      return None;
    };
    let mut names = select.path()?.components();
    if names.next()?.static_name()? != "version"
      || names.next().is_some()
      || select.or_token().is_some()
    {
      return None;
    }
    (select.value()?.syntax(), lambda.syntax())
  };
  let definition = map.definition(map.reference_by_element(subject.id())?.definition()?);
  let expected = if attrs.is_recursive() {
    "version"
  } else {
    Lambda::cast(scope)?.parameter()?.text()
  };
  (definition.name.as_ref() == expected && map.scope(definition.scope).node == scope.id())
    .then_some(rev)
}
