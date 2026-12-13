use std::borrow::Cow;

use nib_analysis::{flake::is_flake, resolve::unparenthesise};

use super::{prelude::*, similar::edit_distance, support::function_name};

define_rule! {
  DEPRECATED_FLAKE_OUTPUT {
    name: "deprecated-flake-output",
    summary: "Renamed or misspelled flake output",
    category: Deprecated,
    check: nodes(Root => check),
  }
}

struct Renamed {
  old:      &'static str,
  new_root: &'static str,
  shown:    &'static str,
  // Keep the system component before appending `default`.
  system:   bool,
}

// Renames from `nix flake check` in src/nix/flake.cc.
const RENAMED: &[Renamed] = &[
  Renamed {
    old:      "defaultPackage",
    new_root: "packages",
    shown:    "packages.<system>.default",
    system:   true,
  },
  Renamed {
    old:      "defaultApp",
    new_root: "apps",
    shown:    "apps.<system>.default",
    system:   true,
  },
  Renamed {
    old:      "defaultTemplate",
    new_root: "templates",
    shown:    "templates.default",
    system:   false,
  },
  Renamed {
    old:      "defaultBundler",
    new_root: "bundlers",
    shown:    "bundlers.<system>.default",
    system:   true,
  },
  Renamed {
    old:      "overlay",
    new_root: "overlays",
    shown:    "overlays.default",
    system:   false,
  },
  Renamed {
    old:      "devShell",
    new_root: "devShells",
    shown:    "devShells.<system>.default",
    system:   true,
  },
  Renamed {
    old:      "nixosModule",
    new_root: "nixosModules",
    shown:    "nixosModules.default",
    system:   false,
  },
];

// Only outputs checked by Nix are spelling suggestions.
const STANDARD: &[&str] = &[
  "apps",
  "bundlers",
  "checks",
  "devShells",
  "formatter",
  "hydraJobs",
  "legacyPackages",
  "nixosConfigurations",
  "nixosModules",
  "overlays",
  "packages",
  "templates",
];

// Nix recognises these community outputs without checking them.
const COMMUNITY: &[&str] = &[
  "darwinConfigurations",
  "darwinModules",
  "flakeModule",
  "flakeModules",
  "herculesCI",
  "homeConfigurations",
  "homeModule",
  "homeModules",
  "lib",
  "nixopsConfigurations",
];

// The last argument builds the outputs for one system.
const PER_SYSTEM: &[&str] = &["eachDefaultSystem", "eachSystem"];

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  if !is_flake(context.path()) {
    return;
  }
  let Some(set) = node
    .child_nodes()
    .find_map(Expression::cast)
    .and_then(unwrap)
    .and_then(|expression| {
      match expression {
        Expression::AttributeSet(set) => Some(set),
        _ => None,
      }
    })
  else {
    return;
  };
  for entry in set.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    if binding
      .path()
      .and_then(single_name)
      .is_none_or(|(name, _)| name != "outputs")
    {
      continue;
    }
    let Some(value) = binding.value() else {
      continue;
    };
    if let Some(Expression::Lambda(lambda)) = Expression::cast(unparenthesise(value.syntax()))
      && let Some(body) = lambda.body()
    {
      outputs(context, body, false);
    }
  }
}

fn unwrap<'a>(mut expression: Expression<'a, 'a>) -> Option<Expression<'a, 'a>> {
  loop {
    expression = match expression {
      Expression::LetIn(let_in) => let_in.body()?,
      Expression::With(with) => with.body()?,
      Expression::Assert(assert) => assert.body()?,
      Expression::Parenthesized(inner) => inner.expression()?,
      other => return Some(other),
    };
  }
}

fn outputs<'a>(context: &mut Context<'a>, expression: Expression<'a, 'a>, per_system: bool) {
  let Some(expression) = unwrap(expression) else {
    return;
  };
  match expression {
    Expression::AttributeSet(set) => check_set(context, set, per_system),
    Expression::Binary(binary) if binary.operator() == Some(BinaryOperator::Update) => {
      for side in [binary.left(), binary.right()].into_iter().flatten() {
        outputs(context, side, per_system);
      }
    },
    Expression::Apply(apply) => {
      if let Some(body) = per_system_function(apply).and_then(Lambda::body) {
        outputs(context, body, true);
      }
    },
    _ => {},
  }
}

fn per_system_function<'a>(apply: Apply<'a, 'a>) -> Option<Lambda<'a, 'a>> {
  let mut head = apply.function()?;
  let argument = apply.argument()?;
  while let Expression::Apply(inner) = head {
    // `eachSystem systems (system: ...)`: the head is a partial call.
    head = inner.function()?;
  }
  let name = function_name(head)?;
  PER_SYSTEM.contains(&name.as_str()).then_some(())?;
  Lambda::cast(unparenthesise(argument.syntax()))
}

fn check_set<'a>(context: &mut Context<'a>, set: AttributeSet<'a, 'a>, per_system: bool) {
  for entry in set.entries() {
    match entry {
      AttributeEntry::Binding(binding) => {
        let Some(first) = binding.path().and_then(|path| path.components().next()) else {
          continue;
        };
        let Some(name) = first.static_name() else {
          continue;
        };
        check_name(
          context,
          set,
          Some(binding),
          component_range(first),
          &name,
          per_system,
        );
      },
      AttributeEntry::Inherit(inherit) => {
        for component in inherit.attributes() {
          let Some(name) = component.static_name() else {
            continue;
          };
          check_name(
            context,
            set,
            None,
            component_range(component),
            &name,
            per_system,
          );
        }
      },
    }
  }
}

fn check_name<'a>(
  context: &mut Context<'a>,
  set: AttributeSet<'a, 'a>,
  binding: Option<Binding<'a, 'a>>,
  range: TextRange,
  name: &str,
  per_system: bool,
) {
  if let Some(renamed) = RENAMED.iter().find(|renamed| renamed.old == name) {
    let fix = binding
      .and_then(|binding| rename_edits(set, binding, renamed, per_system))
      .map(|edits| Fix::unsafe_(format!("Rename to `{}`", renamed.shown), edits));
    context
      .report(
        range,
        format!("replace deprecated `{name}` with `{}`", renamed.shown),
      )
      .tag(Tag::Deprecated)
      .maybe_fix(fix);
    return;
  }
  if let Some(standard) = near_miss(name) {
    context.report(
      range,
      format!("unknown flake output `{name}`. Did you mean `{standard}`?"),
    );
  }
}

fn near_miss(name: &str) -> Option<&'static str> {
  let known = STANDARD.contains(&name)
    || COMMUNITY.contains(&name)
    || RENAMED.iter().any(|renamed| renamed.old == name);
  if known {
    return None;
  }
  let lower = name.to_ascii_lowercase();
  STANDARD.iter().copied().find(|standard| {
    let standard_lower = standard.to_ascii_lowercase();
    lower == standard_lower
      || format!("{lower}s") == standard_lower
      || format!("{standard_lower}s") == lower
      || (standard.len() >= 6 && edit_distance(&lower, &standard_lower) == 1)
  })
}

fn rename_edits<'a>(
  set: AttributeSet<'a, 'a>,
  binding: Binding<'a, 'a>,
  renamed: &Renamed,
  per_system: bool,
) -> Option<Vec<TextEdit>> {
  let components: Vec<_> = binding.path()?.components().collect();
  let first = *components.first()?;
  // Where the new attribute path ends, in terms of the old one.
  let (names, insert_after): (Vec<String>, Option<AttributeComponent<'_, '_>>) =
    match (renamed.system, per_system, components.len()) {
      // `devShell.<system> = d;`.
      (true, false, 2) => {
        (
          vec![
            renamed.new_root.to_owned(),
            components[1]
              .static_name()
              .map_or_else(|| "${...}".to_owned(), Cow::into_owned),
            "default".to_owned(),
          ],
          Some(components[1]),
        )
      },
      // `devShell = d;` inside a per-system function, and `overlay = o;`.
      (true, true, 1) | (false, false, 1) => {
        (
          vec![renamed.new_root.to_owned(), "default".to_owned()],
          None,
        )
      },
      _ => return None,
    };
  if conflicts(set, binding, &names, renamed.new_root) {
    return None;
  }
  let mut edits = Vec::new();
  let root = component_range(first);
  let replacement = if insert_after.is_none() {
    format!("{}.default", renamed.new_root)
  } else {
    renamed.new_root.to_owned()
  };
  edits.push(TextEdit::replace(root, replacement));
  if let Some(system) = insert_after {
    edits.push(TextEdit::insert(component_range(system).end(), ".default"));
  }
  Some(edits)
}

// A rename can collide at any depth. An inherited or opaque root
// also leaves no way to prove the new path is free.
fn conflicts<'a>(
  set: AttributeSet<'a, 'a>,
  this: Binding<'a, 'a>,
  new_path: &[String],
  new_root: &str,
) -> bool {
  set.entries().any(|entry| {
    match entry {
      AttributeEntry::Inherit(inherit) => {
        inherit
          .attributes()
          .any(|component| component.static_name().is_some_and(|name| name == new_root))
      },
      AttributeEntry::Binding(other) => {
        if other.syntax() == this.syntax() {
          return false;
        }
        let Some(path) = other.path() else {
          return false;
        };
        let names: Vec<_> = path
          .components()
          .map(|component| component.static_name().map(Cow::into_owned))
          .collect();
        if names.first().and_then(Option::as_deref) != Some(new_root) {
          // A dynamic first key may be anything.
          return names.first().is_some_and(Option::is_none);
        }
        let Some(names) = names.into_iter().collect::<Option<Vec<_>>>() else {
          return true;
        };
        if names.len() == 1 {
          return !matches!(other.value(), Some(Expression::AttributeSet(_)));
        }
        let shared = names.len().min(new_path.len());
        names[..shared] == new_path[..shared]
          && (names.len() <= new_path.len() || names[..new_path.len()] == *new_path)
      },
    }
  })
}
