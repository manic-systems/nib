use std::collections::HashMap;

use nib_analysis::{
  Liveness,
  ScopeMap,
  nixon::Document,
  scope::{Definition, DefinitionKind, ScopeId, SiteKind},
};

use super::{
  prelude::*,
  support::{first_name, node},
};
use crate::edit::unwrap_let;

define_rule! {
  UNUSED_BINDING {
    name: "unused-binding",
    summary: "Unused `let` binding",
    category: DeadCode,
    origin: "deadnix",
    check: file(check),
  }
}

fn check(context: &mut Context<'_>) {
  let scopes = context.scopes();
  let liveness = context.liveness();
  let document = context.document();
  let source = context.text();
  let mut all_dead = HashMap::new();
  for definition in scopes.definitions() {
    if definition.kind != DefinitionKind::Let || liveness.is_live(definition.id) {
      continue;
    }
    let name = &definition.name;
    let message = if definition.is_inherited() {
      format!("unused inherited binding `{name}`")
    } else {
      format!("unused binding `{name}`")
    };
    let users = liveness
      .dead_users(definition.id)
      .iter()
      .map(|user| format!("`{}`", scopes.definition(*user).name))
      .collect::<Vec<_>>();
    let fix = removal(
      document,
      source,
      scopes,
      liveness,
      definition,
      &mut all_dead,
    );
    let diagnostic = context.report(definition.name_range(), message);
    diagnostic.tag(Tag::Unnecessary);
    match users.as_slice() {
      [] => {},
      [user] => {
        diagnostic.note(format!("used only by unused binding {user}"));
      },
      _ => {
        diagnostic.note(format!("used only by unused bindings {}", users.join(", ")));
      },
    }
    diagnostic.maybe_fix(fix);
  }
}

// Remove all sites together. If no bindings survive, unwrap the let.
fn removal(
  document: &Document<'_>,
  source: &str,
  scopes: &ScopeMap,
  liveness: &Liveness,
  definition: &Definition,
  all_dead: &mut HashMap<ScopeId, Option<TextEdit>>,
) -> Option<Fix> {
  let let_in = node(document, scopes.scope(definition.scope).node).and_then(LetIn::cast)?;
  // Cached per `let`, which may hold many dead bindings.
  let whole = all_dead.entry(definition.scope).or_insert_with(|| {
    let_in
      .entries()
      .all(|entry| entry_is_dead(entry, definition.scope, scopes, liveness))
      .then(|| unwrap_let(let_in))
      .flatten()
  });
  if let Some(edit) = whole.clone() {
    return Some(Fix::safe("Remove unused `let`", vec![edit]));
  }
  let mut edits = Vec::new();
  for site in &definition.sites {
    let element = match site.kind {
      SiteKind::Inherit { .. } => {
        let inherit = node(document, site.node).and_then(Inherit::cast)?;
        let whole = entry_is_dead(
          AttributeEntry::Inherit(inherit),
          definition.scope,
          scopes,
          liveness,
        );
        if whole {
          Element::Node(inherit.syntax())
        } else {
          inherit
            .attributes()
            .find(|component| component.static_name().as_deref() == Some(&*definition.name))
            .map(component_element)?
        }
      },
      SiteKind::Binding { .. } | SiteKind::Parameter | SiteKind::NamedParameter { .. } => {
        document.element(site.node)?
      },
    };
    let edit = remove_entry(source, element);
    if !edits.contains(&edit) {
      edits.push(edit);
    }
  }
  let overlapping = edits.iter().enumerate().any(|(index, edit)| {
    edits[index + 1..]
      .iter()
      .any(|other: &TextEdit| edit.overlaps(other))
  });
  let title = format!("Remove `{}`", definition.name);
  (!overlapping).then(|| Fix::safe(title, edits))
}

fn entry_is_dead(
  entry: AttributeEntry<'_, '_>,
  scope: ScopeId,
  scopes: &ScopeMap,
  liveness: &Liveness,
) -> bool {
  let dead = |name: &str| {
    scopes
      .scope(scope)
      .get(name)
      .is_some_and(|definition| liveness.is_dead(definition))
  };
  match entry {
    AttributeEntry::Binding(binding) => first_name(binding).is_some_and(|name| dead(&name)),
    AttributeEntry::Inherit(inherit) => {
      inherit
        .attributes()
        .all(|component| component.static_name().is_some_and(|name| dead(&name)))
    },
  }
}
