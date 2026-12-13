use nib_analysis::{
  flake::{
    Declaration,
    declarations,
    input_bindings,
    is_flake,
    lock::{self, InputRef, LockFile},
    lock_file,
  },
  resolve::unparenthesise,
  syntax::attribute_text,
};

use super::prelude::*;
use crate::edit::{insert_after_entry, insert_entry};

define_rule! {
  DUPLICATE_FLAKE_INPUT {
    name: "duplicate-flake-input",
    summary: "Duplicate flake input",
    category: Correctness,
    check: file(check),
  }
}

// The root and one of its inputs lock the same source to distinct nodes.
struct Duplicate {
  input: String,
  // Name in the nested input set.
  their: String,
  // Name in the root input set.
  ours:  String,
  node:  String,
}

fn check(context: &mut Context<'_>) {
  if !is_flake(context.path()) {
    return;
  }
  let Some(lock) = lock_file(context.db(), context.file()) else {
    return;
  };
  let duplicates = duplicates(&lock);
  if duplicates.is_empty() {
    return;
  }
  let parsed = context.parsed();
  let declared = declarations(parsed);
  let overridden = input_bindings(parsed);
  for duplicate in duplicates {
    let Some(declaration) = declared
      .iter()
      .find(|declaration| declaration.name == duplicate.input)
    else {
      continue;
    };
    let set = overridden.iter().any(|binding| {
      binding.path.len() > 2
        && binding.path[0] == duplicate.input
        && binding.path[1] == "inputs"
        && binding.path[2] == duplicate.their
    });
    if set {
      continue;
    }
    let Duplicate {
      input,
      their,
      ours,
      node,
    } = &duplicate;
    let fix = follows_fix(context, declaration, their, ours);
    context
      .report(
        declaration.name_range,
        format!("`{input}.inputs.{their}` duplicates `{ours}` (lock node `{node}`)"),
      )
      .note(format!(
        "add `inputs.{input}.inputs.{their}.follows = \"{ours}\";` and run `nix flake lock`"
      ))
      .maybe_fix(fix);
  }
}

fn duplicates(lock: &LockFile) -> Vec<Duplicate> {
  let Some(root) = lock.root_node() else {
    return Vec::new();
  };
  let ours = root
    .inputs
    .iter()
    .filter_map(|(name, reference)| {
      let node = lock.target(reference)?;
      Some((name, node, lock.nodes.get(node)?.source()?))
    })
    .collect::<Vec<_>>();
  let mut found = Vec::new();
  for (input, reference) in &root.inputs {
    let Some(entry) = lock.target(reference).and_then(|n| lock.nodes.get(n)) else {
      continue;
    };
    for (their, reference) in &entry.inputs {
      // A `follows` already shares a node.
      let InputRef::Node(node) = reference else {
        continue;
      };
      let Some(source) = lock.nodes.get(node).and_then(lock::Node::source) else {
        continue;
      };
      let mut candidates = ours
        .iter()
        .filter(|(name, ours, same)| *name != input && *ours != node.as_str() && *same == source)
        .collect::<Vec<_>>();
      // Prefer the input of the same name: `nixpkgs` for their `nixpkgs`.
      candidates.sort_by_key(|(name, ..)| *name != their);
      if let Some((name, ..)) = candidates.first() {
        found.push(Duplicate {
          input: input.clone(),
          their: their.clone(),
          ours:  (*name).clone(),
          node:  node.clone(),
        });
      }
    }
  }
  found
}

// Match the last declaration, whether nested or dotted.
fn follows_fix(
  context: &Context<'_>,
  declaration: &Declaration,
  their: &str,
  ours: &str,
) -> Option<Fix> {
  if ours.contains(['"', '\\', '$']) {
    return None;
  }
  let site = declaration.sites.last()?;
  let binding = context
    .document()
    .element(site.binding)
    .and_then(Element::as_node)
    .and_then(Binding::cast)?;
  let components = binding.path()?.components().collect::<Vec<_>>();
  let tail = format!("inputs.{}.follows = \"{ours}\";", attribute_text(their));
  let source = context.text();
  let nested = (components.len() == site.name_index + 1)
    .then(|| binding.value())
    .flatten()
    .map(|value| unparenthesise(value.syntax()))
    .and_then(AttributeSet::cast);
  let edit: TextEdit = if let Some(set) = nested {
    insert_entry(source, set, &tail)?
  } else {
    let first = component_range(*components.first()?);
    let name = component_range(*components.get(site.name_index)?);
    let prefix = &source[first.start().as_usize()..name.end().as_usize()];
    insert_after_entry(source, binding.syntax(), &format!("{prefix}.{tail}"))
  };
  Some(Fix::unsafe_(
    format!("Make `{}` follow `{ours}`", declaration.name),
    vec![edit],
  ))
}
