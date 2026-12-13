use std::collections::BTreeMap;

use nib_analysis::{
  Type,
  arguments::{Contract, PackageFunction, revision_value},
  nixon::{
    Node,
    TextRange,
    ast::{Apply, AstNode as _, AttributeEntry, AttributeSet, Lambda},
  },
  parse,
  resolve::unparenthesise,
  syntax::{component_range, trimmed_range},
  types::parameter_type,
};

use crate::{
  Context,
  rules::{edit_distance, has_syntax_errors},
};

define_rule! {
  CALL_ARGUMENTS {
    name: "call-arguments",
    summary: "Missing or invalid arguments",
    category: Correctness,
    default: Off(Warning),
    check: nodes(Apply => check),
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(call) = Apply::cast(node) else {
    return;
  };
  let Some(set) = call
    .argument()
    .and_then(|arg| AttributeSet::cast(unparenthesise(arg.syntax())))
  else {
    return;
  };
  let Some(head) = call.function().map(|f| unparenthesise(f.syntax())) else {
    return;
  };
  // A curried call may be callPackage's override set, with every
  // required parameter already supplied by autoArgs.
  if has_syntax_errors(context.parsed()) {
    return;
  }
  let Some((row, package)) = parameter(context, call) else {
    return;
  };
  let Some(keys) = supplied(set) else {
    return;
  };
  let range = trimmed_range(head);
  check_keys(context, &row, &keys, range);
  if let Some(package) = package
    && package.contract().revision_choice()
    && row.field("rev").is_some()
    && row.field("tag").is_some()
  {
    let value = |name: &str| revision_value(context.scopes(), set, name);
    match (value("tag"), value("rev")) {
      (Some(true), Some(true)) => {
        context.report(range, "`rev` and `tag` are mutually exclusive");
      },
      (Some(false), Some(false)) if package.contract() == Contract::ExactlyOneRevision => {
        context.report(range, "missing `rev` or `tag`");
      },
      _ => {},
    }
  }
}

fn parameter(
  context: &Context<'_>,
  call: Apply<'_, '_>,
) -> Option<(Type, Option<PackageFunction>)> {
  let db = context.db();
  let file = context.file();
  if let Some(package) = PackageFunction::resolve(db, file, call) {
    // Only special cases with source-backed requirements. A reflected
    // __functionArgs alone proves neither closedness nor requiredness.
    if package.contract() == Contract::Open {
      return None;
    }
    return Some((package.parameter(db, None), Some(package)));
  }
  let lambda = nib_analysis::origin::lambda(db, file, call)?;
  let parsed = parse(db, lambda.file);
  Lambda::cast(parsed.document().element(lambda.node)?.as_node()?)?.parameter_pattern()?;
  Some((parameter_type(db, lambda), None))
}

fn supplied(set: AttributeSet<'_, '_>) -> Option<BTreeMap<String, TextRange>> {
  let mut keys = BTreeMap::new();
  for entry in set.entries() {
    match entry {
      AttributeEntry::Binding(binding) => {
        let key = binding.path()?.components().next()?;
        keys.insert(key.static_name()?.into_owned(), component_range(key));
      },
      AttributeEntry::Inherit(inherit) => {
        for key in inherit.attributes() {
          keys.insert(key.static_name()?.into_owned(), component_range(key));
        }
      },
    }
  }
  Some(keys)
}

fn check_keys(
  context: &mut Context<'_>,
  row: &Type,
  keys: &BTreeMap<String, TextRange>,
  range: TextRange,
) {
  let fields = row.fields();
  let mut missing = fields
    .iter()
    .filter(|(name, field)| !field.optional && !keys.contains_key(**name))
    .map(|(&name, _)| name)
    .collect::<Vec<_>>();
  for (key, &at) in keys {
    if fields.contains_key(key.as_str()) || (!row.is_closed() && missing.is_empty()) {
      continue;
    }
    let mut candidates = fields.keys().copied().filter(|name| {
      !keys.contains_key(*name)
        && (row.is_closed() || missing.contains(name))
        && key.len() <= 100
        && name.len().abs_diff(key.len()) <= 1
        && edit_distance(name, key) == 1
    });
    if let Some(name) = candidates.next()
      && candidates.next().is_none()
    {
      missing.retain(|other| *other != name);
      context.report(
        at,
        format!("unknown argument `{key}`. Did you mean `{name}`?"),
      );
    } else if row.is_closed() {
      context.report(at, format!("unexpected argument `{key}`"));
    }
  }
  for name in missing {
    context.report(range, format!("missing required argument `{name}`"));
  }
}
