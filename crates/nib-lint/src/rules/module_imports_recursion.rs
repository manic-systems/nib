use nib_analysis::{
  module::module_set,
  scope::{DefinitionKind, Resolution, ScopeId},
};

use super::{
  prelude::*,
  support::{first_name, function_name},
};

define_rule! {
  MODULE_IMPORTS_RECURSION {
    name: "module-imports-recursion",
    summary: "Recursive module imports",
    category: Correctness,
    check: ast(Lambda => check),
  }
}

// Resolving these arguments already depends on the imports.
const RECURSIVE: &[&str] = &["config", "options", "pkgs"];

fn check<'a>(context: &mut Context<'a>, lambda: Lambda<'a, 'a>) {
  let Some(scope) = context.scopes().scope_of_node(lambda.syntax().id()) else {
    return;
  };
  let Some(body) = lambda.body() else {
    return;
  };
  // A curried function's set is checked from its innermost lambda.
  let (Some(set), None) = module_set(body.syntax()) else {
    return;
  };
  for entry in set.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    if !is_imports(binding) {
      continue;
    }
    let Some(value) = binding.value() else {
      continue;
    };
    for found in uses(context, lambda, value.syntax(), scope) {
      context.report(
        found.range,
        format!("`{}` in `imports` causes infinite recursion", found.text),
      );
    }
  }
}

struct Use {
  range: TextRange,
  text:  String,
}

fn is_imports(binding: Binding<'_, '_>) -> bool {
  first_name(binding).is_some_and(|name| name == "imports")
}

fn uses<'a>(
  context: &Context<'a>,
  lambda: Lambda<'a, 'a>,
  value: Node<'a, 'a>,
  scope: ScopeId,
) -> Vec<Use> {
  let alias = lambda
    .alias()
    .or_else(|| lambda.simple_parameter())
    .map(|token| token.text().to_owned());
  let range = trimmed_range(value);
  let mut found = Vec::new();
  let names = RECURSIVE.iter().copied().chain(alias.as_deref());
  for name in names {
    for reference in context.scopes().references_named_in(name, range) {
      let Resolution::Definition(id) = reference.resolution else {
        continue;
      };
      let definition = context.scopes().definition(id);
      if definition.scope != scope {
        continue;
      }
      let node = match context.document().element(reference.element) {
        Some(Element::Node(node)) => node,
        Some(Element::Token(token)) => token.parent(),
        None => continue,
      };
      let use_ = match definition.kind {
        DefinitionKind::NamedParameter => {
          RECURSIVE
            .iter()
            .find(|candidate| **candidate == name)
            .map(|argument| {
              Use {
                range: reference.range,
                text:  (*argument).to_owned(),
              }
            })
        },
        DefinitionKind::LambdaAlias | DefinitionKind::LambdaParameter => {
          selected_argument(context, node)
        },
        _ => None,
      };
      if let Some(use_) = use_
        && is_forced(node, value)
      {
        found.push(use_);
      }
    }
  }
  found.sort_by_key(|use_| use_.range.start());
  found
}

fn selected_argument<'a>(context: &Context<'a>, node: Node<'a, 'a>) -> Option<Use> {
  let select = Select::cast(node.parent()?)?;
  (select.value()?.syntax() == node).then_some(())?;
  if select.or_token().is_some() {
    return None;
  }
  let first = select.path()?.components().next()?.static_name()?;
  RECURSIVE.iter().find(|candidate| **candidate == first)?;
  let range = trimmed_range(select.syntax());
  let text = &context.text()[range.start().as_usize()..range.end().as_usize()];
  Some(Use {
    range,
    text: text.to_owned(),
  })
}

// `lib.optional cond x` must evaluate `cond` to choose a list.
const STRICT_IN_CONDITION: &[&str] = &["optional", "optionals", "optionalString"];

// Follow demand back to `imports`. A module may leave other attributes
// lazy, and helpers like `mkIf` can defer their arguments. A function
// passed as an argument may never run.
fn is_forced(node: Node<'_, '_>, value: Node<'_, '_>) -> bool {
  let mut current = node;
  while current != value {
    let Some(parent) = current.parent() else {
      return false;
    };
    let demanded = match parent.kind() {
      SyntaxKind::IfThenElse
      | SyntaxKind::UnaryOperation
      | SyntaxKind::BinaryOperation
      | SyntaxKind::Select
      | SyntaxKind::HasAttribute
      | SyntaxKind::Parenthesized
      | SyntaxKind::Interpolation
      | SyntaxKind::String
      | SyntaxKind::List
      | SyntaxKind::AttributeSet
      | SyntaxKind::With => true,
      SyntaxKind::LetIn => {
        // The body is demanded; the bindings are thunks.
        LetIn::cast(parent)
          .and_then(LetIn::body)
          .is_some_and(|body| body.syntax() == current)
      },
      SyntaxKind::Apply => {
        Apply::cast(parent).is_some_and(|apply| {
          let is_function = apply.function().is_some_and(|f| f.syntax() == current);
          is_function || calls_strict_in_condition(apply)
        })
      },
      SyntaxKind::Binding => {
        // A module written as a plain set is evaluated for its `imports`.
        Binding::cast(parent).is_some_and(is_imports)
      },
      // A module function in the list: its `imports` are resolved with it.
      SyntaxKind::Lambda => is_list_element(parent),
      _ => false,
    };
    if !demanded {
      return false;
    }
    current = parent;
  }
  true
}

fn is_list_element(node: Node<'_, '_>) -> bool {
  let mut current = node;
  while let Some(parent) = current.parent() {
    match parent.kind() {
      SyntaxKind::Parenthesized => current = parent,
      SyntaxKind::List => return true,
      _ => return false,
    }
  }
  false
}

fn calls_strict_in_condition(apply: Apply<'_, '_>) -> bool {
  apply
    .function()
    .and_then(function_name)
    .is_some_and(|name| STRICT_IN_CONDITION.contains(&name.as_str()))
}
