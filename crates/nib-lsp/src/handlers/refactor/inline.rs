//! Inlining a lazy `let` is safe only if every free name still resolves
//! the same way at every use, including through `with`. Expand a nested
//! `inherit x;` to `x = value;` to preserve the key.

use nib_analysis::{
  nixon::{
    Element,
    ast::{AstNode as _, LetIn},
  },
  scope::{DefinitionKind, ReferenceKind},
  syntax::trimmed_range,
};
use nib_lint::{
  TextEdit,
  edit::{remove_entry, unwrap_let},
};

use super::{Refactoring, Request, for_slot, free_references, same_from};
use crate::{handlers::rename::inherit_reference, ide::cursor::target_at};

pub(super) fn offer(request: &Request<'_>) -> Option<Refactoring> {
  let analysis = request.analysis;
  let map = request.map();
  let target = target_at(analysis, request.range.start());
  if !target.range?.contains_range(request.range) {
    return None;
  }
  let definition = map.definition(target.definition_in(map)?);
  if definition.kind != DefinitionKind::Let {
    return None;
  }
  let value = analysis.node(definition.bound_value()?)?;
  let binding = analysis.node(definition.node())?;
  let value_range = trimmed_range(value);
  let uses = map.references_to(definition.id).collect::<Vec<_>>();
  if uses.is_empty()
    || uses
      .iter()
      .any(|reference| value_range.contains_range(reference.range))
  {
    return None;
  }
  let free = free_references(map, value_range).collect::<Vec<_>>();
  let keeps_meaning = uses
    .iter()
    .all(|reference| same_from(map, analysis.evaluated_in(reference), free.iter().copied()));
  if !keeps_meaning {
    return None;
  }
  let text = request.text();
  let value_text = analysis.slice(value_range);
  let mut edits = Vec::new();
  for reference in &uses {
    match reference.kind {
      ReferenceKind::Identifier => {
        let slot = analysis.node(reference.element)?;
        edits.push(TextEdit::replace(
          trimmed_range(slot),
          for_slot(value_text, value, slot),
        ));
      },
      ReferenceKind::Inherit => {
        edits.extend(inherit_reference(analysis, reference, value_text)?);
      },
    }
  }
  let let_in = binding.parent().and_then(LetIn::cast)?;
  if let_in.entries().count() == 1 {
    edits.push(unwrap_let(let_in)?);
  } else {
    edits.push(remove_entry(text, Element::Node(binding)));
  }
  Some(Refactoring::new(
    format!("Inline `{}`", definition.name),
    gen_lsp_types::CodeActionKind::RefactorInline,
    edits,
  ))
}
