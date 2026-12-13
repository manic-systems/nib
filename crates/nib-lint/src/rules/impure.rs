use std::collections::HashSet;

use nib_analysis::{
  Db,
  Parsed,
  ScopeMap,
  SourceFile,
  callee::global_name,
  flake::flake_of,
  nixon::ElementId,
  parse,
  resolve::{ImportKind, Paths, import_call, resolve_import, unparenthesise},
  scope::DefinitionKind,
  scopes,
};

use super::{prelude::*, support::entry_names};
use crate::edit::insert_entry;

define_rule! {
  IMPURE_IN_FLAKE {
    name: "impure-in-flake",
    summary: "Impure expression in a flake",
    category: Correctness,
    check: nodes(Literal, Select => impure_in_flake),
  }
}

define_rule! {
  IMPURE_DEFAULT_ARGUMENT {
    name: "impure-default-argument",
    summary: "Implicit use of an impure default",
    category: Correctness,
    check: ast(Apply => impure_default_argument),
  }
}

const IMPURE: &[&str] = &["currentSystem", "currentTime", "getEnv"];

// Bound the search through chains of let-bound callees.
const MAX_HOPS: u32 = 8;

fn impure_in_flake<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(name) = impure_name(context.scopes(), node) else {
    return;
  };
  if in_parameter_default(node) || flake_of(context.db(), context.file()).is_none() {
    return;
  }
  // `builtins.getEnv "HOME"` is reported as the call.
  let reported = node
    .parent()
    .and_then(Apply::cast)
    .filter(|apply| apply.function().map(AstNode::syntax) == Some(node))
    .map_or(node, AstNode::syntax);
  context.report(trimmed_range(reported), describe(&name));
}

fn describe(name: &str) -> String {
  if name.starts_with('<') {
    return format!("`{name}` is unavailable in pure evaluation");
  }
  let shown = if name.starts_with("__") {
    name.to_owned()
  } else {
    format!("builtins.{name}")
  };
  if name.ends_with("getEnv") {
    format!("`{shown}` returns an empty string in pure evaluation")
  } else {
    format!("`{shown}` fails in pure evaluation")
  }
}

fn impure_name<'a>(scopes: &ScopeMap, node: Node<'a, 'a>) -> Option<String> {
  if let Some(literal) = Literal::cast(node) {
    if literal.kind() == Some(SyntaxKind::SearchPath) {
      // Nix serves this one from its built-in files, without `NIX_PATH`.
      return literal
        .token()
        .map(|token| token.text().to_owned())
        .filter(|name| name != "<nix/fetchurl.nix>");
    }
    let name = global_name(scopes, node)?;
    return IMPURE
      .contains(&name.strip_prefix("__")?)
      .then(|| name.to_owned());
  }
  let select = Select::cast(node)?;
  if global_name(scopes, select.value()?.syntax())? != "builtins" {
    return None;
  }
  let name = select.path()?.components().next()?.static_name()?;
  // Pure mode removes these two attributes, so `or` supplies the value
  // there instead of failing. `getEnv` stays and returns an empty string.
  if select.or_token().is_some() && name != "getEnv" {
    return None;
  }
  IMPURE.contains(&&*name).then(|| name.into_owned())
}

// A default like `system ? builtins.currentSystem` supports impure callers.
// Only a flake call that omits the argument needs a diagnostic.
fn in_parameter_default(node: Node<'_, '_>) -> bool {
  node
    .ancestors()
    .any(|ancestor| ancestor.kind() == SyntaxKind::Parameter)
}

fn impure_default_argument<'a>(context: &mut Context<'a>, apply: Apply<'a, 'a>) {
  let Some(set) = apply
    .argument()
    .map(|argument| unparenthesise(argument.syntax()))
    .and_then(AttributeSet::cast)
  else {
    return;
  };
  let Some(callee) = apply.function().map(|f| unparenthesise(f.syntax())) else {
    return;
  };
  let Some(passed) = passed_names(set) else {
    return;
  };
  let db = context.db();
  let Some((file, lambda)) = function_of(
    db,
    context.file(),
    context.parsed(),
    context.scopes(),
    callee,
    MAX_HOPS,
  ) else {
    return;
  };
  let omitted = impure_defaults(db, file, lambda)
    .into_iter()
    .filter(|(name, _)| !passed.contains(name))
    .collect::<Vec<_>>();
  if omitted.is_empty() || flake_of(db, context.file()).is_none() {
    return;
  }
  let scopes = context.scopes();
  let scope = scopes.scope_at(trimmed_range(set.syntax()).start());
  let source = context.text();
  for (name, impure) in omitted {
    let fix = scopes
      .lookup(scope, &name)
      .and_then(|_| insert_entry(source, set, &format!("inherit {name};")))
      .map(|edit| Fix::unsafe_(format!("Inherit `{name}`"), vec![edit]));
    context
      .report(
        trimmed_range(callee),
        format!("default for `{name}`: {}", describe(&impure)),
      )
      .maybe_fix(fix);
  }
}

fn passed_names(set: AttributeSet<'_, '_>) -> Option<HashSet<String>> {
  if is_recursive_set(set) {
    return None;
  }
  Some(entry_names(set.entries())?.into_iter().collect())
}

// Follow direct lambdas, local aliases and imports with known targets.
fn function_of(
  db: &dyn Db,
  file: SourceFile,
  parsed: &Parsed,
  scopes: &ScopeMap,
  node: Node<'_, '_>,
  hops: u32,
) -> Option<(SourceFile, ElementId)> {
  let node = unparenthesise(node);
  if Lambda::cast(node).is_some() {
    return Some((file, node.id()));
  }
  if let Some((ImportKind::Import, argument)) = import_call(scopes, parsed, node) {
    let path = Paths::new(db, file, parsed, scopes).of(argument)?;
    let target = resolve_import(db, &path)?;
    let parsed = parse(db, target);
    let root = unparenthesise(parsed.root().child_nodes().next()?);
    return Lambda::cast(root).map(|_| (target, root.id()));
  }
  identifier_reference(node)?;
  let hops = hops.checked_sub(1)?;
  let reference = scopes.reference_by_element(node.id())?;
  let definition = scopes.definition(reference.definition()?);
  if !matches!(definition.kind, DefinitionKind::Let | DefinitionKind::Rec) {
    return None;
  }
  let value = parsed
    .document()
    .element(definition.bound_value()?)?
    .as_node()?;
  function_of(db, file, parsed, scopes, value, hops)
}

fn impure_defaults(db: &dyn Db, file: SourceFile, lambda: ElementId) -> Vec<(String, String)> {
  let parsed = parse(db, file);
  let map = scopes(db, file);
  let Some(lambda) = parsed
    .document()
    .element(lambda)
    .and_then(Element::as_node)
    .and_then(Lambda::cast)
  else {
    return Vec::new();
  };
  let Some(pattern) = lambda.parameter_pattern() else {
    return Vec::new();
  };
  pattern
    .parameters()
    .filter_map(|parameter| {
      let name = parameter.name()?.text().to_owned();
      let default = parameter.default()?.syntax();
      let nodes = std::iter::once(default)
        .chain(default.descendants().filter_map(Element::as_node))
        .collect::<Vec<_>>();
      // `builtins ? currentSystem` guards the impure part.
      if nodes
        .iter()
        .any(|node| node.kind() == SyntaxKind::HasAttribute)
      {
        return None;
      }
      let impure = nodes.iter().find_map(|node| impure_name(&map, *node))?;
      Some((name, impure))
    })
    .collect()
}
