use nib_analysis::scope::Resolution;

use super::prelude::*;

define_rule! {
  SELF_REFERENCE {
    name: "self-reference",
    summary: "Self-referential binding",
    category: Correctness,
    check: ast(Binding => check),
  }
}

fn check<'a>(context: &mut Context<'a>, binding: Binding<'a, 'a>) {
  let node = binding.syntax();
  let recursive = node.parent().is_some_and(|parent| {
    matches!(parent.kind(), SyntaxKind::LetIn | SyntaxKind::LegacyLet)
      || AttributeSet::cast(parent).is_some_and(is_recursive_set)
  });
  if !recursive {
    return;
  }
  // `a.b = a;` only defines part of `a`, so `a` is a lazy set, not a loop.
  let Some((name, AttributeComponent::Identifier(_))) = binding.path().and_then(single_name) else {
    return;
  };
  let Some(value) = binding.value().map(AstNode::syntax) else {
    return;
  };
  let Some((variable, selected)) = target(value) else {
    return;
  };
  if variable.text() != name {
    return;
  }
  let scopes = context.scopes();
  let Some(Resolution::Definition(definition)) = scopes
    .reference_at(variable.range().start())
    .map(|reference| &reference.resolution)
  else {
    return;
  };
  let defined_here = scopes
    .definition(*definition)
    .sites
    .iter()
    .any(|site| site.node == node.id());
  if !defined_here {
    return;
  }
  let diagnostic = context.report(
    trimmed_range(node),
    format!("infinite recursion in `{name}`"),
  );
  if selected {
    diagnostic.note(format!("alias the outer `{name}` before selecting from it"));
  } else {
    diagnostic.note(format!("use `inherit {name};` for the outer binding"));
  }
}

fn target<'doc, 'src>(value: Node<'doc, 'src>) -> Option<(TokenNode<'doc, 'src>, bool)> {
  let mut node = value;
  let mut selected = false;
  loop {
    match node.kind() {
      SyntaxKind::Parenthesized => node = node.child_nodes().next()?,
      SyntaxKind::Select => {
        selected = true;
        node = node.child_nodes().next()?;
      },
      _ => return identifier_reference(node).map(|token| (token, selected)),
    }
  }
}
