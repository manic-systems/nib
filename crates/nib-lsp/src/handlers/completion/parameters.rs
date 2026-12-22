//! Infer missing parameters from call sites, package scopes and module
//! arguments. Keep `perSystem` arguments local to that module, including
//! its own `_module.args`. Without evaluation, offer `pkgs` and `modulesPath`
//! for configuration modules.

use std::collections::BTreeSet;

use gen_lsp_types as lsp;
use nib_analysis::{
  module::{ARGUMENTS, default_arguments, first_name, is_module, module_set, scopes_of},
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextRange,
    ast::{Apply, AstNode as _, AttributeEntry, AttributeSet, Binding, Lambda},
  },
  parse,
  resolve::unparenthesise,
  types::{Expr, Type, eval, parameter_of, type_of, value_of_argument},
};

use super::{Input, Item, MAX_MEMBERS, given_names, matches, parameter_item};
use crate::ide;

enum Module<'a> {
  File,
  /// A flake-parts module and its enclosing `mkFlake` call, if any.
  Flake {
    call: Option<Apply<'a, 'a>>,
  },
  PerSystem,
}

pub(super) fn complete(
  input: &Input<'_>,
  lambda: Lambda<'_, '_>,
  word: TextRange,
  prefix: &str,
) -> (Vec<Item>, bool) {
  let mut given = lambda
    .parameter_pattern()
    .into_iter()
    .flat_map(nib_analysis::nixon::ast::ParameterPattern::parameters)
    .filter_map(nib_analysis::nixon::ast::Parameter::name)
    .filter(|name| !name.range().contains_range(word))
    .map(|name| name.text().to_owned())
    .collect::<BTreeSet<_>>();
  let mut items = Vec::new();
  let mut push = |item: Item| {
    if given.insert(item.label.clone()) {
      items.push(item);
    }
  };
  let (argument, mut incomplete) =
    given_argument(input, lambda).unwrap_or_else(|| (argument_type(input, lambda), false));
  let mut fields = argument.fields().into_iter().collect::<Vec<_>>();
  if fields.len() > MAX_MEMBERS {
    // Such as all packages.
    fields.retain(|(name, _)| matches(prefix, name));
    fields.sort_by_key(|(name, _)| ide::fuzzy_score(name, prefix).unwrap_or(usize::MAX));
    fields.truncate(MAX_MEMBERS);
    incomplete = true;
  }
  for (name, field) in fields {
    push(parameter_item(input, name, field));
  }
  let module = module(input, lambda);
  let package = module.is_none() && argument.is_unknown();
  if let Some(module) = module {
    module_arguments(input, lambda, &module, push);
  } else if package {
    let (found, cut) = super::packages::complete(input, lambda, prefix, &given);
    items = found;
    incomplete |= cut;
  }
  let (lead, trail) = separators(input, word, package && !items.is_empty());
  for item in &mut items {
    item.insert = format!("{lead}{}{trail}", item.label);
  }
  (items, incomplete)
}

fn module_arguments(
  input: &Input<'_>,
  lambda: Lambda<'_, '_>,
  module: &Module<'_>,
  mut push: impl FnMut(Item),
) {
  let argument =
    |name: &str, detail: &str| Item::new(name, lsp::CompletionItemKind::Variable).detail(detail);
  for name in ARGUMENTS {
    push(argument(name, "module argument"));
  }
  match &module {
    Module::File => {
      let places = scopes_of(input.db, input.file, lambda.syntax().id());
      let evaluated = places
        .first()
        .and_then(|place| eval::scope(input.db, place.scope)?.arguments);
      if let Some(evaluated) = evaluated {
        for name in evaluated.args.iter() {
          push(argument(name, "module argument, `_module.args`"));
        }
        for name in evaluated.special.iter() {
          push(argument(name, "module argument, `specialArgs`"));
        }
      } else {
        for name in ["extendModules", "moduleType", "pkgs", "modulesPath"] {
          push(argument(name, "module argument"));
        }
      }
    },
    Module::Flake { call } => {
      for name in ["extendModules", "moduleType"] {
        push(argument(name, "module argument"));
      }
      for name in default_arguments("flake") {
        push(argument(name, "flake-parts argument"));
      }
      for name in call.and_then(mk_flake_special_args).into_iter().flatten() {
        push(argument(&name, "flake-parts argument, `specialArgs`"));
      }
    },
    Module::PerSystem => {
      for name in ["extendModules", "moduleType"] {
        push(argument(name, "module argument"));
      }
      for name in default_arguments("system") {
        push(argument(name, "flake-parts per-system argument"));
      }
    },
  }
  let own = lambda
    .body()
    .map_or_default(|body| own_arguments(body.syntax(), !matches!(module, Module::PerSystem)));
  for name in own {
    push(argument(&name, "module argument, `_module.args`"));
  }
}

/// What an item inserted over `word` needs before and after it to keep the
/// parameters apart.
fn separators(input: &Input<'_>, word: TextRange, package: bool) -> (&'static str, &'static str) {
  let text = input.parsed.text();
  let lead = if text[..word.start().as_usize()].ends_with(',') {
    " "
  } else {
    ""
  };
  let after = &text[word.end().as_usize()..];
  let next = after.trim_start();
  let trail =
    if package && next.starts_with('}') && after[..after.len() - next.len()].contains('\n') {
      ","
    } else if next.starts_with([',', '}', '@', '?']) || next.is_empty() {
      ""
    } else if after.starts_with(char::is_whitespace) {
      ","
    } else {
      ", "
    };
  (lead, trail)
}

/// Returns the type of the argument `context.nix` passes to the file's
/// function, plus whether probing is still pending.
fn given_argument(input: &Input<'_>, lambda: Lambda<'_, '_>) -> Option<(Type, bool)> {
  let (root, path) = value_of_argument(input.db, Expr {
    file: input.file,
    node: lambda.syntax().id(),
  })?;
  let pending = input.snapshot.value(root, &path).is_none();
  Some((eval::type_at(input.db, root, path), pending))
}

/// The type of the argument `lambda` is applied to, or that the function
/// it is passed to gives its own argument.
fn argument_type(input: &Input<'_>, lambda: Lambda<'_, '_>) -> Type {
  let node = ide::outermost_parentheses(lambda.syntax());
  let Some(apply) = node.parent().and_then(Apply::cast) else {
    return Type::Unknown;
  };
  if apply
    .function()
    .is_some_and(|function| function.syntax() == node)
  {
    return apply.argument().map_or(Type::Unknown, |argument| {
      type_of(input.db, input.file, argument.syntax().id())
    });
  }
  let Some(function) = ide::callee(input.db, input.file, apply) else {
    return Type::Unknown;
  };
  match parameter_of(input.db, &function) {
    Type::Function(passed) => parameter_of(input.db, &passed),
    _ => Type::Unknown,
  }
}

fn module<'a>(input: &Input<'_>, lambda: Lambda<'a, 'a>) -> Option<Module<'a>> {
  let node = ide::outermost_parentheses(lambda.syntax());
  let parent = node.parent()?;
  if let Some(binding) = Binding::cast(parent)
    && binding.value().is_some_and(|value| value.syntax() == node)
  {
    return if is_per_system(binding) && !has_arguments(input, lambda) {
      Some(Module::PerSystem)
    } else {
      inline_module(input, lambda)
    };
  }
  if let Some(apply) = Apply::cast(parent)
    && apply
      .argument()
      .is_some_and(|argument| argument.syntax() == node)
    && let Some(call) = apply
      .function()
      .and_then(|function| Apply::cast(unparenthesise(function.syntax())))
    && call.function().is_some_and(|function| {
      nib_analysis::syntax::last_name(function.syntax()).as_deref() == Some("mkFlake")
    })
  {
    return Some(if has_arguments(input, lambda) {
      Module::File
    } else {
      Module::Flake { call: Some(call) }
    });
  }
  let parsed = parse(input.db, input.file);
  let root = parsed.root().child_nodes().next()?;
  let (set, root_lambda) = module_set(root);
  if root_lambda.is_none_or(|root_lambda| root_lambda.syntax() != lambda.syntax()) {
    return inline_module(input, lambda);
  }
  let flake_module = set.is_some_and(|set| {
    set.entries().any(|entry| {
      first_name(entry)
        .is_some_and(|name| matches!(name.as_ref(), "perSystem" | "flake" | "systems"))
    })
  });
  let is_imported = !eval::file_scopes(input.db, input.file).modules.is_empty();
  if flake_module && !(is_imported && has_arguments(input, lambda)) {
    Some(Module::Flake { call: None })
  } else {
    is_module(input.db, input.file).then_some(Module::File)
  }
}

// Whether evaluation knows what a scope passes the module `lambda`.
fn has_arguments(input: &Input<'_>, lambda: Lambda<'_, '_>) -> bool {
  scopes_of(input.db, input.file, lambda.syntax().id())
    .first()
    .filter(|place| place.path.is_empty())
    .and_then(|place| eval::scope(input.db, place.scope))
    .is_some_and(|scope| scope.arguments.is_some())
}

// A module of another module system.
fn inline_module<'a>(input: &Input<'_>, lambda: Lambda<'_, '_>) -> Option<Module<'a>> {
  scopes_of(input.db, input.file, lambda.syntax().id())
    .iter()
    .any(|place| place.path.is_empty())
    .then_some(Module::File)
}

fn is_per_system(binding: Binding<'_, '_>) -> bool {
  binding
    .path()
    .and_then(|path| path.components().last())
    .and_then(nib_analysis::nixon::ast::AttributeComponent::static_name)
    .is_some_and(|name| name == "perSystem")
}

/// The names of the `specialArgs` set given to the `mkFlake` call `call`.
fn mk_flake_special_args(call: Apply<'_, '_>) -> Option<BTreeSet<String>> {
  let arguments = AttributeSet::cast(unparenthesise(call.argument()?.syntax()))?;
  let special = arguments.entries().find_map(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return None;
    };
    (first_name(entry).as_deref() == Some("specialArgs")).then(|| binding.value())?
  })?;
  let set = unparenthesise(special.syntax());
  // No entry holds the set's end, so every name counts.
  let end = TextRange::new(set.range().end(), set.range().end());
  (set.kind() == SyntaxKind::AttributeSet).then(|| given_names(set, end).into_iter().collect())
}

/// The names of the `_module.args` a module sets below `body`, also as
/// `config._module.args`; those inside a `perSystem` only when not
/// `skip_per_system`.
fn own_arguments(body: Node<'_, '_>, skip_per_system: bool) -> BTreeSet<String> {
  let mut names = BTreeSet::new();
  for node in body.descendants().filter_map(Element::as_node) {
    let Some(binding) = Binding::cast(node) else {
      continue;
    };
    if skip_per_system
      && node
        .ancestors()
        .take_while(|ancestor| *ancestor != body)
        .filter_map(Binding::cast)
        .any(is_per_system)
    {
      continue;
    }
    let Some(path) = full_path(binding) else {
      continue;
    };
    let path = path
      .strip_prefix(&["config".to_owned()][..])
      .unwrap_or(&path);
    if let [module, args, name, ..] = path
      && module == "_module"
      && args == "args"
    {
      names.insert(name.clone());
    }
  }
  names
}

/// The path a binding defines: its own, below those of the bindings whose
/// set values hold it.
fn full_path(binding: Binding<'_, '_>) -> Option<Vec<String>> {
  let mut path = Vec::new();
  let mut current = binding;
  loop {
    let own = current
      .path()?
      .components()
      .map(|component| component.static_name().map(std::borrow::Cow::into_owned))
      .collect::<Option<Vec<_>>>()?;
    path.splice(0..0, own);
    let set = current.syntax().parent()?;
    let Some(outer) = set
      .parent()
      .filter(|_| set.kind() == SyntaxKind::AttributeSet)
      .and_then(Binding::cast)
    else {
      return Some(path);
    };
    current = outer;
  }
}
