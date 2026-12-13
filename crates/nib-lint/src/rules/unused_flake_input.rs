use nib_analysis::{
  ScopeMap,
  flake::{declarations, followed_inputs, is_flake, outputs_function},
  nixon::Document,
  scope::{DefinitionId, DefinitionKind, ReferenceKind},
};

use super::prelude::*;

define_rule! {
  UNUSED_FLAKE_INPUT {
    name: "unused-flake-input",
    summary: "Flake input unused by `outputs`",
    category: DeadCode,
    check: file(check),
  }
}

fn check(context: &mut Context<'_>) {
  if !is_flake(context.path()) {
    return;
  }
  let parsed = context.parsed();
  let declared = declarations(parsed);
  if declared.is_empty() {
    return;
  }
  let Some(lambda) = outputs_function(parsed) else {
    return;
  };
  let scopes = context.scopes();
  let Some(scope) = scopes.scope_of_node(lambda.syntax().id()) else {
    return;
  };
  let mut used = Vec::new();
  for id in scopes.scope(scope).definitions() {
    let definition = scopes.definition(id);
    let referenced = scopes.references_to(id).next().is_some();
    match definition.kind {
      DefinitionKind::LambdaParameter | DefinitionKind::LambdaAlias if referenced => {
        return;
      },
      DefinitionKind::NamedParameter if &*definition.name == "self" => {
        if self_escapes(scopes, context.document(), id) {
          return;
        }
      },
      DefinitionKind::NamedParameter if referenced => {
        used.push(definition.name.to_string());
      },
      _ => {},
    }
  }
  let followed = followed_inputs(parsed);
  for declaration in declared {
    let name = &declaration.name;
    if name == "self" || used.contains(name) || followed.contains(name) {
      continue;
    }
    context
      .report(
        declaration.name_range,
        format!("`outputs` ignores input `{name}`"),
      )
      .tag(Tag::Unnecessary)
      .note("remove the input and run `nix flake lock`");
  }
}

// Passing `self` whole or reading `self.inputs` can reach any input.
fn self_escapes(scopes: &ScopeMap, document: &Document<'_>, id: DefinitionId) -> bool {
  scopes.references_to(id).any(|reference| {
    if reference.kind != ReferenceKind::Identifier {
      return true;
    }
    let Some(node) = document
      .element(reference.element)
      .and_then(Element::as_node)
    else {
      return true;
    };
    let Some(select) = node.parent().and_then(Select::cast) else {
      return true;
    };
    if select.value().map(AstNode::syntax) != Some(node) {
      return true;
    }
    let first = select
      .path()
      .and_then(|path| path.components().next())
      .and_then(AttributeComponent::static_name);
    first.is_none_or(|name| name == "inputs")
  })
}
