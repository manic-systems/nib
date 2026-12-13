use super::prelude::*;

define_rule! {
  REPEATED_KEYS {
    name: "repeated-keys",
    summary: "Bindings with a common prefix",
    category: Style,
    default: Off(Warning),
    origin: "statix W20",
    check: nodes(AttributeSet, LetIn => check),
  }
}

const THRESHOLD: usize = 3;

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let entries: Vec<_> = if let Some(set) = AttributeSet::cast(node) {
    if is_recursive_set(set) {
      return;
    }
    set.entries().collect()
  } else if let Some(let_in) = LetIn::cast(node) {
    let_in.entries().collect()
  } else {
    return;
  };
  // Groups in order of first appearance, so reports come out in source
  // order.
  let mut groups: Vec<(String, Vec<TextRange>)> = Vec::new();
  for entry in entries {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    let Some((name, range)) = head(binding) else {
      continue;
    };
    match groups.iter_mut().find(|(known, _)| *known == name) {
      Some((_, ranges)) => ranges.push(range),
      None => groups.push((name, vec![range])),
    }
  }
  for (name, ranges) in groups {
    if ranges.len() < THRESHOLD {
      continue;
    }
    let diagnostic = context.report(
      ranges[0],
      format!("group these {} bindings under `{name}`", ranges.len()),
    );
    for range in &ranges[1..] {
      diagnostic.note_at(*range, format!("another `{name}` binding"));
    }
  }
}

fn head(binding: Binding<'_, '_>) -> Option<(String, TextRange)> {
  let mut components = binding.path()?.components();
  let first = components.next()?;
  components.next()?;
  if matches!(first, AttributeComponent::Interpolation(_)) {
    return None;
  }
  Some((first.static_name()?.into_owned(), component_range(first)))
}
