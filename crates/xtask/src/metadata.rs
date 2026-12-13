//! Refresh the offline library and builder indexes.

use std::{
  collections::{BTreeMap, BTreeSet},
  fs,
  path::Path,
};

use nib_analysis::{
  Parsed,
  library::Library,
  nixon::{
    Element,
    ast::{AstNode as _, HasAttribute, Lambda, Select},
  },
  syntax::{identifier_reference, is_identifier},
};
use nib_lint::bash::{self, Command};

type Names = BTreeSet<String>;

fn derivation(parsed: &Parsed) -> Names {
  // The public parameter pattern is the large aliased pattern on the
  // derivation implementation. Read its alias rather than assuming "attrs".
  let nodes = || parsed.root().descendants().filter_map(Element::as_node);
  let mut names = Names::new();

  for lambda in nodes().filter_map(Lambda::cast) {
    let (Some(set), Some(alias), Some(body)) = (
      lambda.parameter_pattern(),
      lambda.parameter(),
      lambda.body(),
    ) else {
      continue;
    };
    if !set
      .parameters()
      .any(|f| f.name().is_some_and(|t| t.text() == "buildInputs"))
    {
      continue;
    }

    names.extend(
      set
        .parameters()
        .filter_map(|f| Some(f.name()?.text().to_owned())),
    );

    for node in body.syntax().descendants().filter_map(Element::as_node) {
      let (subject, path) = if let Some(s) = Select::cast(node) {
        (s.value(), s.path())
      } else if let Some(s) = HasAttribute::cast(node) {
        (s.value(), s.path())
      } else {
        continue;
      };

      if subject
        .and_then(|s| identifier_reference(s.syntax()))
        .is_some_and(|t| t.text() == alias.text())
        && let Some(key) = path
          .and_then(|p| p.components().next())
          .and_then(nib_analysis::nixon::ast::AttributeComponent::static_name)
      {
        names.insert(key.into_owned());
      }
    }
  }

  names
}

// Read parameter expansions from shell words, ignoring comments and
// single-quoted tokens. Hook-specific names only suppress typo diagnostics.
fn shell(text: &str, setup: bool, generic: bool, core: &mut Names, extra: &mut Names) {
  let Some(tree) = bash::parse_hook(text) else {
    return;
  };

  let nodes = || bash::nodes(tree.root_node(), |_| true);
  let mut locals = Names::new();
  for decl in nodes().filter(|n| {
    n.kind() == "declaration_command" && n.child(0).is_some_and(|c| c.kind() == "local")
  }) {
    for arg in decl.named_children(&mut decl.walk()) {
      let name = arg.child_by_field_name("name").unwrap_or(arg);
      if name.kind() == "variable_name" {
        locals.insert(text[name.byte_range()].to_owned());
      }
    }
  }

  for node in nodes() {
    let word = &text[node.byte_range()];
    if setup && node.kind() == "variable_assignment" && word.starts_with("phases=") {
      for phase in word.split(|c: char| !c.is_ascii_alphanumeric()) {
        if phase.ends_with("Phase") && phase.starts_with(|c: char| c.is_ascii_lowercase()) {
          core.insert(phase.to_owned());
        }
      }
    }

    // stdenv evaluates quoted hook array entries later. Parse their contents
    // once, without treating ordinary single-quoted words as shell code.
    if generic
      && let Some((list, array)) = bash::appended_array(text, node)
      && list.ends_with("Hooks")
    {
      for item in array.named_children(&mut array.walk()) {
        if item.kind() == "raw_string"
          && let Some(body) = bash::literal(text, item)
        {
          shell(body, false, false, core, extra);
        }
      }
    }

    // Some hooks supply switches through arrays or a deferred runHook.
    if generic
      && matches!(
        node.kind(),
        "word" | "raw_string" | "string_content" | "variable_name"
      )
    {
      for name in word.split(|c: char| !c.is_ascii_alphanumeric()) {
        if name
          .strip_prefix("dont")
          .is_some_and(|suffix| suffix.starts_with(|c: char| c.is_ascii_uppercase()))
        {
          core.insert(name.to_owned());
        }
      }
    }

    if node.kind() == "expansion"
      && let Some(key) = bash::parameter(text, node)
      && key.starts_with(|c: char| c.is_ascii_lowercase())
      && !locals.contains(key)
    {
      let mixed = key.bytes().any(|c| c.is_ascii_uppercase());
      let fallback = node
        .child_by_field_name("operator")
        .is_some_and(|op| matches!(op.kind(), "-" | ":-" | "?" | ":?"));

      if setup
        && (key.starts_with("dont") && mixed
          || key.ends_with("Phases")
          || (fallback && !key.contains('_') && !matches!(key, "foundMakefile" | "shell")))
      {
        core.insert(key.to_owned());
      } else if !setup && mixed {
        extra.insert(key.to_owned());
      }
    }

    let Some(cmd) = Command::read(text, node) else {
      continue;
    };
    let Some(name) = cmd.name.literal else {
      continue;
    };

    let (skip, count) = match name {
      "runHook" if setup => (0, 1),
      "concatTo" => (1, usize::MAX),
      "appendToVar" | "prependToVar" => (0, 1),
      _ => continue,
    };

    for arg in cmd.args.iter().skip(skip).take(count) {
      if let Some(raw) = arg.literal {
        let key = raw.split('=').next().unwrap_or_default();
        if is_identifier(key)
          && !locals.contains(key)
          && (name != "runHook" || key.starts_with("pre") || key.starts_with("post"))
        {
          if setup {
            core.insert(key.into());
          } else {
            extra.insert(key.into());
          }
        }
      }
    }
  }
}

pub(super) fn run(root: &Path, data: &Path) -> super::Result {
  let root = root.canonicalize()?;
  let parse = |path: &str| fs::read_to_string(root.join(path)).map(|s| Parsed::new(s.into(), true));

  let lib = Library::read(&parse("lib/default.nix")?, &parse("lib/modules.nix")?);
  let mut core = derivation(&parse("pkgs/stdenv/generic/make-derivation.nix")?);
  let mut extra = Names::new();

  shell(
    &fs::read_to_string(root.join("pkgs/stdenv/generic/setup.sh"))?,
    true,
    true,
    &mut core,
    &mut extra,
  );

  for entry in walkdir::WalkDir::new(root.join("pkgs")) {
    let entry = entry?;
    let path = entry.path();
    if !entry.file_type().is_file()
      || path.extension().is_none_or(|e| e != "sh")
      || !(entry.file_name().to_string_lossy().contains("hook")
        || path
          .parent()
          .is_some_and(|p| p.ends_with("hooks") || p.ends_with("build-support/setup-hooks")))
    {
      continue;
    }

    let text = fs::read_to_string(path)?;
    shell(
      &text,
      false,
      path.starts_with(root.join("pkgs/build-support/setup-hooks")),
      &mut core,
      &mut extra,
    );
  }

  if !core.contains("buildInputs")
    || !core.contains("buildPhase")
    || lib.exports.is_empty()
    || lib.wrappers.is_empty()
  {
    return Err("missing Nixpkgs definitions, refusing to replace indexes".into());
  }

  // Primitive attributes and conventional package fields invisible in the
  // pattern.
  core.extend(
    include_str!("derivation-fields.txt")
      .split_whitespace()
      .map(str::to_owned),
  );

  let mut table = String::from("# Generated by cargo xtask generate --only metadata.\n");
  for name in core.union(&extra) {
    use std::fmt::Write as _;
    let kind = if core.contains(name) { "core" } else { "hook" };
    writeln!(table, "{name} {kind}")?;
  }

  let mut groups = BTreeMap::<_, Vec<_>>::new();
  for (name, module) in lib.exports {
    groups.entry(module).or_default().push(name);
  }

  let mut aliases = String::new();
  for (module, names) in groups {
    aliases.push_str(&module);
    aliases.push('\t');
    aliases.push_str(&names.join(" "));
    aliases.push('\n');
  }

  fs::write(data.join("library.tsv"), aliases)?;
  fs::write(
    data.join("wrappers.txt"),
    lib.wrappers.into_iter().collect::<Vec<_>>().join("\n") + "\n",
  )?;
  fs::write(data.join("derivation_arguments.txt"), table)?;
  Ok(())
}
