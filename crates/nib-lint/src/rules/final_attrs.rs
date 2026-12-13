use nib_analysis::{
  Parsed,
  ScopeMap,
  callee::{Derivation, has_entry},
  nixon::{
    SyntaxKind,
    TextRange,
    ast::{AstNode as _, AttributeComponent, Binding, Inherit},
  },
  scope::ReferenceKind,
  syntax::{attribute_text, element_trimmed_range, is_recursive_set, trimmed_range},
};

use crate::{Context, Fix, TextEdit, rules::support::comment_in};

define_rule! {
  PREFER_FINAL_ATTRS {
    name: "prefer-final-attrs",
    summary: "Use `finalAttrs` to respect overrides",
    category: Style,
    default: Off(Hint),
    check: derivation(check),
  }
}

fn check<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  let drv = build.drv;
  let Some((range, fix)) = final_attrs_fix(drv, context.scopes(), context.parsed()) else {
    return;
  };
  // Leave an entirely redundant rec to unused-rec.
  if context
    .scopes()
    .scope_of_node(drv.attrs.syntax().id())
    .is_some_and(|scope| !context.liveness().unnecessary_recs().contains(&scope))
  {
    context
      .report(range, "use `finalAttrs` to respect overrides")
      .fix(fix);
  }
}

const NAME: &str = "finalAttrs";

/// Returns the `rec` range and an unsafe fix that reads through `finalAttrs`.
///
/// Overriding `version` can now change a `src` that reads it. Requires a
/// direct recursive set without `__overrides` and a compatible builder.
/// Returns `None` for dynamic keys, name capture, unverified forwarding,
/// lost comments or conflicting edits.
#[must_use]
pub fn final_attrs_fix<'a>(
  builder: Derivation<'a>,
  map: &ScopeMap,
  parsed: &'a Parsed,
) -> Option<(TextRange, Fix)> {
  let set = builder.attrs;
  if !builder.accepts_final_attrs()
    || !is_recursive_set(set)
    || has_entry(set, "__overrides")
    || builder.call.argument()?.syntax() != set.syntax()
  {
    return None;
  }
  let text = parsed.text();
  let set_node = set.syntax();
  let set_range = trimmed_range(set_node);
  let scope = map.scope_of_node(set_node.id())?;
  let dynamic = set_node
    .child_nodes()
    .filter_map(Binding::cast)
    .any(|binding| {
      binding.path().is_some_and(|path| {
        path
          .components()
          .any(|component| matches!(component, AttributeComponent::Interpolation(_)))
      })
    });
  if dynamic
    || map.scope(scope).get(NAME).is_some()
    || map.references_named_in(NAME, set_range).next().is_some()
  {
    return None;
  }
  let mut edits = Vec::new();
  for definition in map.scope(scope).definitions() {
    let name = &map.definition(definition).name;
    let written = attribute_text(name);
    for reference in map.references_to(definition) {
      // Wrappers may consume or rewrite arguments. Only redirect reads of
      // attributes the package index confirms they pass through unchanged.
      if !builder.forwards(name) {
        return None;
      }
      let captured = map
        .ancestors(reference.scope)
        .take_while(|candidate| candidate.id != scope)
        .any(|candidate| candidate.get(NAME).is_some());
      if captured {
        return None;
      }
      match reference.kind {
        ReferenceKind::Identifier => {
          edits.push(TextEdit::replace(
            reference.range,
            format!("{NAME}.{written}"),
          ));
        },
        ReferenceKind::Inherit => {
          let element = parsed.document().element(reference.element)?;
          let inherit = Inherit::cast(element.parent()?)?;
          let range = element_trimmed_range(element);
          let component = text.get(range.start().as_usize()..range.end().as_usize())?;
          let replacement = format!("inherit ({NAME}) {component};");
          if inherit.attributes().count() == 1 {
            if comment_in(parsed, trimmed_range(inherit.syntax())) {
              return None;
            }
            edits.push(TextEdit::replace(
              trimmed_range(inherit.syntax()),
              replacement,
            ));
          } else {
            edits.push(TextEdit::delete(reference.range));
            edits.push(TextEdit::insert(
              trimmed_range(inherit.syntax()).end(),
              format!(" {replacement}"),
            ));
          }
        },
      }
    }
  }
  let rec = set_node.token(SyntaxKind::RecKeyword)?;
  let brace = set_node.token(SyntaxKind::LeftBrace)?;
  let header = TextRange::new(rec.range().start(), brace.range().start());
  if comment_in(parsed, header) {
    return None;
  }
  edits.push(TextEdit::replace(header, format!("({NAME}: ")));
  edits.push(TextEdit::insert(set_range.end(), ")"));
  // Multiple names of one inherit can request competing insertions.
  let fix = Fix::unsafe_(
    format!("Replace `rec` with `{NAME}` (changes overrides)"),
    edits,
  );
  crate::fix_is_well_formed(text, &fix).then_some((rec.range(), fix))
}
