use super::prelude::*;

define_rule! {
  MERGE_REC_ATTRSET {
    name: "merge-rec-attrset",
    summary: "Merged recursive attribute set",
    category: Correctness,
    origin: "nil",
    check: nodes(AttributeSet, LetIn, LegacyLet => check),
  }
}

// Depth counts path components already merged into the enclosing set.
#[derive(Clone, Copy)]
struct Definition<'a> {
  binding: Binding<'a, 'a>,
  depth:   usize,
}

impl<'a> Definition<'a> {
  fn top_level(
    entries: impl Iterator<Item = AttributeEntry<'a, 'a>>,
  ) -> impl Iterator<Item = Self> {
    entries.filter_map(|entry| {
      match entry {
        AttributeEntry::Binding(binding) => Some(Self { binding, depth: 0 }),
        AttributeEntry::Inherit(_) => None,
      }
    })
  }

  fn component(self) -> Option<AttributeComponent<'a, 'a>> {
    self.binding.path()?.components().nth(self.depth)
  }

  fn is_dotted(self) -> bool {
    self
      .binding
      .path()
      .is_some_and(|path| path.components().nth(self.depth + 1).is_some())
  }

  // Only sets merge. Distinguish plain sets from non-set values.
  fn set_kind(self) -> Option<bool> {
    if self.is_dotted() {
      return Some(false);
    }
    match self.binding.value()? {
      Expression::AttributeSet(set) => Some(is_recursive_set(set)),
      _ => None,
    }
  }

  fn range(self) -> Option<TextRange> {
    self.component().map(component_range)
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let entries: Vec<AttributeEntry<'a, 'a>> = if let Some(set) = AttributeSet::cast(node) {
    set.entries().collect()
  } else if let Some(let_in) = LetIn::cast(node) {
    let_in.entries().collect()
  } else if let Some(legacy) = LegacyLet::cast(node) {
    legacy.entries().collect()
  } else {
    return;
  };
  let pool = Definition::top_level(entries.into_iter()).collect();
  check_pool(context, pool);
}

fn check_pool<'a>(context: &mut Context<'a>, pool: Vec<Definition<'a>>) {
  let mut groups: Vec<(String, Vec<Definition<'a>>)> = Vec::new();
  for definition in pool {
    let Some(name) = definition
      .component()
      .and_then(AttributeComponent::static_name)
    else {
      continue;
    };
    match groups.iter_mut().find(|(known, _)| **known == *name) {
      Some((_, members)) => members.push(definition),
      None => groups.push((name.into_owned(), vec![definition])),
    }
  }
  for (name, members) in groups {
    if members.len() < 2 {
      continue;
    }
    let kinds: Option<Vec<bool>> = members.iter().map(|member| member.set_kind()).collect();
    // A definition that is not a set makes Nix reject the attribute (or
    // the duplicate rules report it) instead of merging.
    let Some(kinds) = kinds else {
      continue;
    };
    if kinds.contains(&true)
      && let Some(first) = members[0].range()
    {
      let diagnostic = context.report(
        first,
        format!("`{name}` merges a `rec` set with other definitions"),
      );
      for member in &members[1..] {
        if let Some(range) = member.range() {
          diagnostic.note_at(range, format!("other definition of `{name}`"));
        }
      }
    }
    // Merging goes on below: dotted paths continue, sets contribute their
    // own bindings.
    let mut next = Vec::new();
    for member in members {
      if member.is_dotted() {
        next.push(Definition {
          depth: member.depth + 1,
          ..member
        });
      } else if let Some(Expression::AttributeSet(set)) = member.binding.value() {
        next.extend(Definition::top_level(set.entries()));
      }
    }
    check_pool(context, next);
  }
}
