//! Possible calls and variable reads in stdenv and setup hooks.
//! Analysis never executes shell code.

mod cursor;
mod discovery;
pub(crate) use cursor::phase_binding;
pub use cursor::{Cursor, Kind, cursor_at};
mod variables;
use std::{
  collections::{BTreeSet, HashSet},
  path::Path,
  sync::Arc,
};

use nib_analysis::{
  Db,
  SourceFile,
  arguments::nixpkgs,
  callee,
  nixon::{
    Element,
    SyntaxKind,
    TextRange,
    ast::{Apply, AstNode as _, Binding, Expression},
  },
  origin,
  packages,
  parse,
  phase::{self, Phase},
  resolve::resolve_literal,
  syntax,
};
use tree_sitter::Node;
pub use variables::Variables;

use crate::{
  bash::{self, Command},
  build::Build,
};

type Names = BTreeSet<String>;

/// Shell function defined in `setup.sh` or a setup hook.
#[derive(Debug, Eq, PartialEq)]
pub struct Function {
  /// Name in command position.
  pub name:                 String,
  /// Shell source.
  pub file:                 SourceFile,
  /// Byte range of the name in the function header.
  pub range:                TextRange,
  /// Calls, hook invocations and variable reads.
  pub usage:                bash::Usage,
  pub(crate) registrations: Vec<Registration>,
}

impl Function {
  /// Hook arrays, phase lists and default phases using this function.
  pub fn registrations(&self) -> impl Iterator<Item = &str> {
    self.registrations.iter().map(|r| r.list.as_str())
  }

  pub(crate) fn default_phase(&self) -> Option<Phase> {
    let [r] = self.registrations.as_slice() else {
      return None;
    };
    let phase = Phase::of_script(&r.list)?;
    (phase.name() == r.list && !r.guards.partial).then_some(phase)
  }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Registration {
  pub list:   String,
  pub guards: Guards,
}

impl Registration {
  pub(crate) fn hook(&self) -> &str {
    self.list.strip_suffix("Hooks").unwrap_or(&self.list)
  }
}

// Each registration has its own conditions. An opaque conjunct can prevent
// registration but cannot make a required emptiness test optional.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Guards {
  pub empty:   Names,
  pub partial: bool,
}

// Keep declarations for omitted inputs, but only selected scripts can
// contribute symbols and registrations.
pub(crate) struct HookInput {
  pub name:       String,
  pub range:      TextRange,
  pub list:       &'static str,
  pub gate:       Option<Phase>,
  pub propagated: Names,
  script:         Arc<ScriptFacts>,
}

impl HookInput {
  pub(crate) fn functions(&self) -> &[Function] {
    &self.script.functions
  }
}

/// Shell definitions and inputs visible to a derivation.
#[derive(Default)]
pub struct Model {
  /// Build environment, available only after inspecting the derivation.
  pub environment:         Option<Arc<packages::Environment>>,
  /// Packages on the generic stdenv `PATH` in this checkout.
  pub common_path:         Vec<String>,
  /// Resolved package paths in native input lists.
  pub native_inputs:       BTreeSet<String>,
  pub(crate) declarations: Vec<HookInput>,
  scripts:                 Vec<Arc<ScriptFacts>>,
}

/// Packages on the generic stdenv PATH, shared with the offline index.
#[must_use]
pub fn common_path(parsed: &nib_analysis::Parsed) -> Vec<String> {
  let mut names = Vec::new();
  if let Some(body) = parsed
    .root()
    .child_nodes()
    .next()
    .and_then(|n| syntax::body_chain(n).last())
    && let Some(Expression::List(list)) = Expression::cast(body)
  {
    for item in list.items() {
      if let Expression::Select(select) = item
        && let Some(path) = callee::dotted(select)
        && let [pkgs, name, ..] = path.as_slice()
        && pkgs == "pkgs"
      {
        names.push(name.clone());
      }
    }
  }

  names
}

impl Model {
  #[must_use]
  pub(crate) fn load(db: &dyn Db, file: SourceFile, build: &Build<'_>) -> Self {
    let drv = build.drv;
    let mut model = Self::default();
    let root = nixpkgs(db, file);
    if let Some(root) = &root {
      model.add(db, &root.join("pkgs/stdenv/generic/setup.sh"));
      let source = db.load(&root.join("pkgs/stdenv/generic/common-path.nix"));
      let parsed = parse(db, source);
      model.common_path = common_path(&parsed);
    }
    for input in phase::inputs().map(|i| i.native) {
      let Some(value) = callee::binding(drv.attrs, input).and_then(Binding::value) else {
        continue;
      };
      let gate = build.input_phase(input);
      let omitted = gate.is_some_and(|p| {
        matches!(
          build.stage(p).evaluated,
          crate::build::Flag::Explicit(false) | crate::build::Flag::Default(false)
        )
      });
      // When the whole list is omitted, even the true branch of
      // lib.optionals cannot supply a hook. Never treat it as installed.
      let value = if omitted
        && let Expression::Apply(call) = value
        && let Some(Expression::Apply(inner)) = call.function()
        && let Some(head) = inner.function()
        && origin::of(db, file, head.syntax().id()).library("lists", "optionals")
        && let Some(list) = call.argument()
      {
        list
      } else {
        value
      };
      for item in nib_analysis::phase::items(value) {
        let target = origin::of(db, file, item.syntax().id());
        let Some(path) = target.package().filter(|p| !p.is_empty()) else {
          continue;
        };
        if !omitted {
          model.native_inputs.insert(path.join("."));
        }
        let Some(root) = &root else { continue };
        let Some(name) = path.last().filter(|s| syntax::is_identifier(s)) else {
          continue;
        };
        if !name
          .trim_end_matches(|c: char| c.is_ascii_digit())
          .ends_with("Hook")
        {
          if input == phase::BUILD.native && path.len() == 1 {
            model.package_hook(db, root, name);
          }
          continue;
        }
        let (source, member) = packages::source(db, root, name).map_or_else(
          || {
            let registry = root.join("pkgs/development/interpreters/python/hooks/default.nix");
            (db.load(&registry), Some(name.as_str()))
          },
          |source| (source, None),
        );
        if let Some((script, propagated)) = hook_source(db, source, member) {
          if !omitted {
            model.add(db, &script);
          }
          if path.len() == 1
            || (member.is_some() && nib_analysis::arguments::python_scope(&path[..path.len() - 1]))
          {
            model.declarations.push(HookInput {
              name: name.clone(),
              range: syntax::trimmed_range(item.syntax()),
              list: input,
              gate,
              propagated,
              script: script_facts(db, db.load(&script)),
            });
          }
        }
      }
    }
    if let Some(function) = build.function() {
      for path in function.sources() {
        model.builder_hooks(db, build, &path);
      }
    }
    if let Some(env) = file.environment(db)
      && let Some(package) = packages::returned(db, file, build.parsed)
      && package.call.syntax().id() == drv.call.syntax().id()
      && packages::fingerprint(&file.text(db), drv) == env.fingerprint
    {
      for path in &env.hooks {
        model.add(db, path);
      }
      model.environment = Some(env);
    }
    model
  }

  fn add(&mut self, db: &dyn Db, path: &Path) {
    let file = db.load(path);
    if !file.text(db).is_empty() && !self.scripts.iter().any(|s| s.file == file) {
      self.scripts.push(script_facts(db, file));
    }
  }

  pub(crate) fn unique_input(&self, file: SourceFile) -> bool {
    self
      .declarations
      .iter()
      .filter(|i| i.script.file == file)
      .count()
      == 1
  }

  /// All visible definitions, including shadowed names.
  pub fn functions(&self) -> impl Iterator<Item = &Function> {
    self.scripts.iter().flat_map(|s| &s.functions)
  }

  pub(crate) fn options(&self) -> impl Iterator<Item = &str> {
    self
      .scripts
      .iter()
      .flat_map(|s| s.options.iter().map(String::as_str))
  }

  // stdenv's _callImplicitHook tries a function of the same name first.
  pub(crate) fn reachable(&self, script: &crate::shell::Facts) -> Vec<&Function> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut pending: Vec<_> = script.usage.targets().collect();
    while let Some(name) = pending.pop() {
      if seen.insert(name) {
        for f in self.functions().filter(|f| &f.name == name) {
          pending.extend(f.usage.targets());
          result.push(f);
        }
      }
    }
    result
  }
}

// Accept only a single literal make*Hook { ... } ./file.sh, including
// wrappers such as callPackage (args: makePythonHook ...) {}.
fn hook_source(
  db: &dyn Db,
  file: SourceFile,
  member: Option<&str>,
) -> Option<(std::path::PathBuf, Names)> {
  let parsed = parse(db, file);
  let root = parsed.root().child_nodes().next()?;
  let node = if let Some(key) = member {
    callee::binding(callee::arguments(Expression::cast(root)?)?, key)?
      .value()?
      .syntax()
  } else {
    root
  };
  let mut paths = std::iter::once(node)
    .chain(node.descendants().filter_map(Element::as_node))
    .filter_map(Apply::cast)
    .filter_map(|call| {
      let Expression::Apply(inner) = call.function()? else {
        return None;
      };
      let name = syntax::last_name(inner.function()?.syntax())?;
      if !name.starts_with("make") || !name.ends_with("Hook") {
        return None;
      }
      let token = syntax::first_significant_token(call.argument()?.syntax())?;
      (token.kind() == SyntaxKind::Path
        && Path::new(token.text())
          .extension()
          .is_some_and(|ext| ext == "sh"))
      .then_some((token.text(), inner.argument()?))
    });
  let (path, args) = paths.next()?;
  if paths.next().is_some() {
    return None;
  }
  let propagated = [phase::PROPAGATED.host, phase::PROPAGATED.native]
    .into_iter()
    .filter_map(|key| callee::binding(callee::arguments(args)?, key)?.value())
    .flat_map(nib_analysis::phase::items)
    .filter_map(|item| syntax::last_name(item.syntax()))
    .collect();
  Some((resolve_literal(path, file.path(db).parent()?)?, propagated))
}

#[derive(Debug, Eq, PartialEq)]
struct ScriptFacts {
  file:      SourceFile,
  functions: Vec<Function>,
  variables: Names,
  options:   Vec<String>,
}

impl ScriptFacts {
  // Only take direct, unconditional declarations. A variable read inside
  // a function says nothing about whether the build defines it.
  fn statement(&mut self, text: &str, node: Node<'_>) {
    match node.kind() {
      "variable_assignment" => {
        if let Some(name) = node.child_by_field_name("name") {
          self.variables.insert(text[name.byte_range()].to_owned());
        }
      },
      "declaration_command" => {
        for child in node.named_children(&mut node.walk()) {
          match child.kind() {
            "variable_name" => {
              self.variables.insert(text[child.byte_range()].to_owned());
            },
            "variable_assignment" => self.statement(text, child),
            _ => {},
          }
        }
      },
      "command" => {
        if let Some(cmd) = Command::read(text, node)
          && cmd.name.literal == Some("set")
        {
          let flags = cmd.args.iter().map(|arg| arg.literal).collect::<Vec<_>>();
          match flags.as_slice() {
            [Some(flag)]
              if flag.starts_with(['-', '+'])
                && flag[1..].chars().all(|c| matches!(c, 'e' | 'u'))
                && flag.len() > 1 =>
            {
              self.options.push(format!("set {flag}\n"));
            },
            [
              Some(flag @ ("-o" | "+o")),
              Some(option @ ("errexit" | "nounset" | "pipefail")),
            ] => self.options.push(format!("set {flag} {option}\n")),
            _ => {},
          }
        }
      },
      _ => {},
    }
  }
}

#[salsa::tracked(returns(clone))]
fn script_facts(db: &dyn Db, file: SourceFile) -> Arc<ScriptFacts> {
  let mut facts = ScriptFacts {
    file,
    functions: Vec::new(),
    variables: Names::new(),
    options: Vec::new(),
  };
  let text = file.text(db);
  if text.len() > 512 * 1024 {
    return Arc::new(facts);
  }
  let Some(tree) = bash::parse_hook(&text) else {
    return Arc::new(facts);
  };
  let root = tree.root_node();
  for def in root.named_children(&mut root.walk()) {
    if def.has_error() {
      continue;
    }
    if def.kind() != "function_definition" {
      facts.statement(&text, def);
      continue;
    }
    let (Some(name), Some(body)) = (
      def.child_by_field_name("name"),
      def.child_by_field_name("body"),
    ) else {
      continue;
    };
    let mut f = Function {
      name: text[name.byte_range()].to_owned(),
      file,
      range: TextRange::new(
        crate::edit::size(name.start_byte()),
        crate::edit::size(name.end_byte()),
      ),
      usage: bash::Usage::default(),
      registrations: Vec::new(),
    };
    for node in bash::nodes(body, |n| n.kind() != "function_definition") {
      if let Some(key) = bash::parameter(&text, node) {
        f.usage.reads.insert(key.to_owned());
      }
      f.usage.uncertain |= node.kind() == "expansion" && text[node.byte_range()].starts_with("${!");
      if let Some(cmd) = Command::read(&text, node) {
        f.usage.record(&cmd, |word| word.literal);
      }
    }
    facts.functions.push(f);
  }
  if !root.has_error() {
    registrations(&text, root, &mut facts.functions);
  }
  Arc::new(facts)
}

fn registrations(text: &str, root: Node<'_>, functions: &mut [Function]) {
  let mut pending = vec![(root, Guards::default())];
  while let Some((block, condition)) = pending.pop() {
    let mut cursor = block.walk();
    let mut statements = block.children(&mut cursor);
    if block.kind() == "if_statement" {
      statements.find(|n| n.kind() == "then");
    }
    for stmt in statements.filter(Node::is_named) {
      match stmt.kind() {
        "if_statement" => {
          let mut branch = guards(text, stmt);
          branch.empty.extend(condition.empty.iter().cloned());
          branch.partial |= condition.partial;
          pending.push((stmt, branch));
        },
        // An alternative cannot inherit the tests of the then branch.
        "elif_clause" | "else_clause" | "list" => {
          pending.push((stmt, Guards {
            partial: true,
            ..Guards::default()
          }));
        },
        _ => registration(text, stmt, functions, &condition),
      }
    }
  }
}

fn registration(text: &str, node: Node<'_>, functions: &mut [Function], guards: &Guards) {
  let mut register = |list: &str, name: &str| {
    if let Some(f) = functions.iter_mut().find(|f| f.name == name) {
      f.registrations.push(Registration {
        list:   list.to_owned(),
        guards: guards.clone(),
      });
    }
  };
  // A guarded default phase assignment such as checkPhase=cargoCheckHook.
  if node.kind() == "variable_assignment"
    && let Some(key) = node.child_by_field_name("name")
    && let Some(value) = node.child_by_field_name("value")
    && &text[key.end_byte()..value.start_byte()] == "="
    && let Some(name) = bash::literal(text, value)
    && let Some(phase) = Phase::of_script(&text[key.byte_range()])
    && phase.name() == &text[key.byte_range()]
    && guards.empty.contains(phase.name())
  {
    register(phase.name(), name);
  }
  if let Some(cmd) = Command::read(text, node)
    && let [list, name] = cmd.args.as_slice()
    && let Some(name) = name.literal
  {
    match cmd.name.literal {
      Some("addEnvHooks") => register("envHooks", name),
      Some("appendToVar" | "prependToVar") => {
        if let Some(list) = list.literal {
          register(list, name);
        }
      },
      _ => {},
    }
  }
  if let Some((list, array)) = bash::appended_array(text, node) {
    for item in array.named_children(&mut array.walk()) {
      if let Some(name) = bash::literal(text, item) {
        register(list, name);
      }
    }
  }
}

// Descend through conjunctions only. A disjunction may succeed without
// either individual test being true.
fn guards(text: &str, stmt: Node<'_>) -> Guards {
  let mut guards = Guards::default();
  let mut pending = stmt
    .children_by_field_name("condition", &mut stmt.walk())
    .filter(Node::is_named)
    .collect::<Vec<_>>();
  if pending.len() != 1 {
    guards.partial = true;
    return guards;
  }
  while let Some(node) = pending.pop() {
    match node.kind() {
      "test_command" if text[node.byte_range()].starts_with("[ ") => {
        // In single brackets Bash parses -a by argument count. Accept
        // only the unambiguous sequence of simple tests used by stdenv.
        let words = text[node.byte_range()]
          .split_whitespace()
          .collect::<Vec<_>>();
        let ["[", args @ .., "]"] = words.as_slice() else {
          guards.partial = true;
          continue;
        };
        let keys = args
          .split(|word| *word == "-a")
          .map(|test| {
            let ["-z", var] = test else { return None };
            variable(var)
          })
          .collect::<Option<Vec<_>>>();
        if let Some(keys) = keys {
          guards.empty.extend(keys);
        } else {
          guards.partial = true;
        }
      },
      "test_command" => pending.extend(node.named_children(&mut node.walk())),
      "list" | "binary_expression" if node.child(1).is_some_and(|op| op.kind() == "&&") => {
        pending.extend(node.child(0));
        pending.extend(node.child(2));
      },
      "unary_expression"
        if node
          .child(0)
          .is_some_and(|op| &text[op.byte_range()] == "-z") =>
      {
        if let Some(key) = node.child(1).and_then(|v| variable(&text[v.byte_range()])) {
          guards.empty.insert(key);
        } else {
          guards.partial = true;
        }
      },
      _ => guards.partial = true,
    }
  }
  guards
}

fn variable(word: &str) -> Option<String> {
  let var = word.trim_matches('"');
  let key = if let Some(v) = var.strip_prefix("${").and_then(|v| v.strip_suffix('}')) {
    v.strip_suffix(":-")
      .or_else(|| v.strip_suffix('-'))
      .unwrap_or(v)
  } else {
    var.strip_prefix('$')?
  };
  syntax::is_identifier(key).then(|| key.to_owned())
}
