use nib_analysis::scope::Resolution;

use super::prelude::*;

define_rule! {
  MANUAL_INHERIT {
    name: "manual-inherit",
    summary: "Use `inherit` for `a = a;`",
    category: Style,
    origin: "statix W03",
    check: ast(Binding => manual_inherit),
  }
}

define_rule! {
  MANUAL_INHERIT_FROM {
    name: "manual-inherit-from",
    summary: "Use `inherit (x)` for `a = x.a;`",
    category: Style,
    origin: "statix W04",
    check: ast(Binding => manual_inherit_from),
  }
}

// A quoted key like `"a"` binds the same name as `a`.
fn single_key<'a>(
  binding: Binding<'a, 'a>,
) -> Option<(std::borrow::Cow<'a, str>, AttributeComponent<'a, 'a>)> {
  single_name(binding.path()?)
    .filter(|(_, key)| !matches!(key, AttributeComponent::Interpolation(_)))
}

fn manual_inherit<'a>(context: &mut Context<'a>, binding: Binding<'a, 'a>) {
  let node = binding.syntax();
  let in_plain_set = node
    .parent()
    .and_then(AttributeSet::cast)
    .is_some_and(|set| !is_recursive_set(set));
  if !in_plain_set {
    return;
  }
  let Some((name, _)) = single_key(binding) else {
    return;
  };
  let Some(value) = binding.value().map(AstNode::syntax) else {
    return;
  };
  if identifier_reference(value).is_none_or(|variable| variable.text() != name) {
    return;
  }
  let resolved = context
    .scopes()
    .reference_by_element(value.id())
    .is_some_and(|reference| reference.resolution != Resolution::Unresolved);
  if !resolved {
    return;
  }
  let replacement = format!("inherit {name};");
  context
    .report(trimmed_range(node), format!("use `{replacement}`"))
    .fix(Fix::safe(format!("Replace with `{replacement}`"), vec![
      replace_node(node, replacement),
    ]));
}

fn manual_inherit_from<'a>(context: &mut Context<'a>, binding: Binding<'a, 'a>) {
  let node = binding.syntax();
  let in_set = node
    .parent()
    .is_some_and(|parent| AttributeSet::cast(parent).is_some() || LetIn::cast(parent).is_some());
  if !in_set {
    return;
  }
  let Some((name, key)) = single_key(binding) else {
    return;
  };
  // `or` is accepted as a key only for compatibility; leave it alone.
  if matches!(key, AttributeComponent::Identifier(token) if token.kind() == SyntaxKind::OrKeyword) {
    return;
  }
  let Some(Expression::Select(select)) = binding.value() else {
    return;
  };
  let Some(source) = inherit_source(select, &name) else {
    return;
  };
  let range = component_range(key);
  let key_text = &context.text()[range.start().as_usize()..range.end().as_usize()];
  let replacement = format!("inherit ({source}) {key_text};");
  let has_comment = node
    .descendants()
    .filter_map(Element::as_token)
    .filter(|token| trimmed_range(node).contains_range(token.range()))
    .any(|token| token.kind().is_trivia() && token.kind() != SyntaxKind::Whitespace);
  let fix = (!has_comment).then(|| {
    Fix::safe(format!("Replace with `{replacement}`"), vec![replace_node(
      node,
      replacement.clone(),
    )])
  });
  context
    .report(trimmed_range(node), format!("use `{replacement}`"))
    .maybe_fix(fix);
}

fn inherit_source(select: Select<'_, '_>, name: &str) -> Option<String> {
  if select.or_token().is_some() {
    return None;
  }
  let subject = identifier_reference(select.value()?.syntax())?;
  // `a = a.a;` is legal in both forms, but whether it reads the outer or the
  // set's own `a` is easy to misread, so it is left alone.
  if subject.text() == name {
    return None;
  }
  let components = select.path()?.components().collect::<Vec<_>>();
  let (last, chain) = components.split_last()?;
  if last.static_name().as_deref() != Some(name) {
    return None;
  }
  let mut source = subject.text().to_owned();
  for component in chain {
    // Quoted components would need their quoting preserved; plain names are
    // all that real code uses here.
    let AttributeComponent::Identifier(token) = component else {
      return None;
    };
    if token.kind() != SyntaxKind::Identifier {
      return None;
    }
    source.push('.');
    source.push_str(token.text());
  }
  Some(source)
}
