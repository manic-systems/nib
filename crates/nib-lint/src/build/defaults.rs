//! Boolean defaults come from the selected builder's unique parameter pattern.
use nib_analysis::{
  Db,
  SourceFile,
  callee::{self, global_name},
  nixon::{
    Element,
    ast::{
      AstNode as _,
      AttributeComponent,
      AttributeEntry,
      Binding,
      Expression,
      Parameter,
      Select,
    },
  },
  parse,
  phase::{Phase, test_inputs},
  resolve::unparenthesise,
  scopes,
  syntax::{self, identifier_reference},
  types::Site,
};

use super::Build;

/// A boolean setting and the evidence for it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Flag {
  /// Literal in the caller's argument set.
  Explicit(bool),
  /// Value supplied by stdenv or the selected builder.
  Default(bool),
  /// Dynamic key, inherited setting or unavailable default.
  Unknown,
}

impl Build<'_> {
  pub(crate) fn default(&self, name: &str) -> Option<(Site, bool)> {
    let parameters = self.parameters.get_or_init(|| {
      self.function().map_or(nib_analysis::Type::Unknown, |f| {
        f.builder_parameters(self.db)
      })
    });
    let inherited;
    let field = if self
      .extension()
      .is_some_and(|e| e.inherited.contains(&name))
    {
      inherited = self.function()?.stdenv_switches(self.db);
      inherited.field(name)?
    } else {
      parameters.field(name)?
    };
    let [site] = field.sites.as_slice() else {
      return None;
    };
    let parsed = parse(self.db, site.file);
    let map = scopes(self.db, site.file);
    let parameter = Parameter::cast(parsed.document().element(site.node)?.as_node()?)?;
    let mut node = unparenthesise(parameter.default()?.syntax());
    // Follow lexical aliases with a bound for recursive let expressions.
    for _ in 0..24 {
      match global_name(&map, node) {
        Some("true") => return Some((*site, true)),
        Some("false") => return Some((*site, false)),
        _ => {},
      }
      if let Some(select) = Select::cast(node) {
        // Only the unconfigured stdenv fallback is evidence of a default.
        if identifier_reference(select.value()?.syntax())?.text() != "config" {
          return None;
        }
        node = unparenthesise(select.default()?.syntax());
      } else {
        let id = map.reference_by_element(node.id())?.definition()?;
        node = unparenthesise(
          parsed
            .document()
            .element(map.definition(id).bound_value()?)?
            .as_node()?,
        );
      }
    }
    None
  }

  pub(super) fn dynamic_keys(&self) -> bool {
    self.drv.attrs.entries().any(|e| {
      match e {
        AttributeEntry::Binding(b) => {
          b.path()
            .and_then(|p| p.components().next()?.static_name())
            .is_none()
        },
        AttributeEntry::Inherit(_) => false,
      }
    })
  }

  // Even an unknown caller value overrides the default.
  #[must_use]
  pub(crate) fn flag(&self, name: &str) -> Flag {
    let set = self.drv.attrs;
    if callee::has_entry(set, name) {
      let literal = callee::binding(set, name)
        .and_then(Binding::value)
        .and_then(|v| global_name(self.scopes, unparenthesise(v.syntax())));
      return match literal {
        Some("true") => Flag::Explicit(true),
        Some("false") => Flag::Explicit(false),
        _ => Flag::Unknown,
      };
    }
    if self.dynamic_keys() {
      return Flag::Unknown;
    }
    self
      .default(name)
      .map_or(Flag::Unknown, |(_, v)| Flag::Default(v))
  }

  pub(crate) fn forwards_to(&self, from: &str, to: &str) -> bool {
    from == to
      || self.function().is_some_and(|f| {
        f.sources().any(|path| {
          forwarding(self.db, self.db.load(&path))
            .iter()
            .any(|(a, b)| a == from && b == to)
        })
      })
  }
}

// Recognise ${if args ? x then "y" else null} = args.x; in the actual
// builder. Do not assume a particular wrapper renames checkPhase.
#[salsa::tracked(returns(ref))]
fn forwarding(db: &dyn Db, file: SourceFile) -> Vec<(String, String)> {
  let parsed = parse(db, file);
  parsed
    .root()
    .descendants()
    .filter_map(Element::as_node)
    .filter_map(Binding::cast)
    .filter_map(|b| {
      let AttributeComponent::Interpolation(expr) = b.path()?.components().next()? else {
        return None;
      };
      let Expression::IfThenElse(branch) = expr.expression()? else {
        return None;
      };
      let Expression::HasAttribute(test) = branch.condition()? else {
        return None;
      };
      let Expression::Select(read) = b.value()? else {
        return None;
      };
      let path = callee::dotted(read)?;
      let [base, from] = path.as_slice() else {
        return None;
      };
      if identifier_reference(test.value()?.syntax())?.text() != base
        || test.path()?.components().next()?.static_name()? != from.as_str()
        || identifier_reference(branch.else_branch()?.syntax())?.text() != "null"
      {
        return None;
      }
      Some((
        from.clone(),
        syntax::literal_string(branch.then_branch()?.syntax())?,
      ))
    })
    .collect()
}

// Resolve a switch rewritten by extendMkDerivation. An excluded argument
// alone is insufficient evidence, since the extension can still consume it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Rewrite {
  pub target:   String,
  pub from:     Option<String>,
  pub fallback: bool,
  pub unused:   bool,
}

impl Build<'_> {
  pub(crate) fn rewrite(&self, key: &str) -> Option<Rewrite> {
    self
      .extension()?
      .rewrites
      .iter()
      .find(|r| r.target == key)
      .cloned()
  }

  /// Returns the unique phase that selects the test input list named by `key`.
  #[must_use]
  pub fn input_phase(&self, key: &str) -> Option<Phase> {
    if self.drv.name == "mkDerivation" {
      return test_inputs().find_map(|(name, phase)| (name == key).then_some(phase));
    }
    let mut matches = self
      .extension()?
      .inputs
      .iter()
      .filter_map(|&(name, phase)| (key == name).then_some(phase));
    let phase = matches.next()?;
    matches.next().is_none().then_some(phase)
  }

  fn extension(&self) -> Option<&Extension> {
    let mut paths = self.function()?.sources();
    let source = paths.next()?;
    if paths.next().is_some() {
      return None;
    }
    Some(extension_facts(self.db, self.db.load(&source)))
  }
}

#[derive(Default, Debug, Eq, PartialEq)]
struct Extension {
  inherited: Vec<&'static str>,
  inputs:    Vec<(&'static str, Phase)>,
  rewrites:  Vec<Rewrite>,
}

#[salsa::tracked(returns(ref))]
fn extension_facts(db: &dyn Db, file: SourceFile) -> Extension {
  extension(db, file).unwrap_or_default()
}

fn extension(db: &dyn Db, file: SourceFile) -> Option<Extension> {
  use nib_analysis::nixon::ast::Lambda;
  let parsed = parse(db, file);
  let call = callee::returned_call(&parsed)?;
  let args = callee::arguments(call.argument()?)?;
  let get = |key| callee::binding(args, key)?.value();
  if call
    .function()
    .and_then(|v| syntax::last_name(v.syntax()))
    .as_deref()
    != Some("extendMkDerivation")
    || get("constructDrv")
      .and_then(|v| syntax::last_name(v.syntax()))
      .as_deref()
      != Some("mkDerivation")
  {
    return None;
  }
  let excluded = nib_analysis::arguments::exclusions(args, "excludeDrvArgNames")?;
  let extension = get("extendDrvArgs")?;
  let lambda = syntax::body_chain(extension.syntax())
    .filter_map(Lambda::cast)
    .last()?;
  let out = callee::arguments(extension)?;
  let map = scopes(db, file);
  let boolean = |v: Expression<'_, '_>| {
    match global_name(&map, unparenthesise(v.syntax()))? {
      "true" => Some(true),
      "false" => Some(false),
      _ => None,
    }
  };
  // extendMkDerivation merges removeAttrs previous excludeDrvArgNames
  // with the extension's result. Require proof that a key survives both.
  let passthrough = |key: &str| !excluded.iter().any(|k| k == key) && !callee::has_entry(out, key);
  let mut facts = Extension::default();
  if !callee::has_entry(args, "transformDrv")
    && !["phases", "builder", "buildCommand", "buildCommandPath"]
      .iter()
      .any(|key| callee::has_entry(out, key))
    && out.entries().all(|e| callee::binds(e, |_| true))
  {
    for phase in Phase::ALL.iter().filter(|p| p.test_inputs().is_some()) {
      let key = phase.gate().0;
      if passthrough(key) {
        facts.inherited.push(key);
      }
    }
  }
  for (key, phase) in test_inputs() {
    if passthrough(key) {
      facts.inputs.push((key, phase));
    } else if let Some(value) = callee::binding(out, key).and_then(Binding::value) {
      record_inputs(&mut facts.inputs, phase, value, &map, lambda.syntax().id());
    }
  }
  facts.rewrites = Phase::ALL
    .iter()
    .filter_map(|phase| {
      let target = phase.gate().0.to_owned();
      let value = callee::binding(out, &target)?.value()?;
      let (from, fallback) = if let Expression::Select(read) = value {
        let id = map
          .reference_by_element(read.value()?.syntax().id())?
          .definition()?;
        if map.definition(id).first_site().node != lambda.syntax().id() {
          return None;
        }
        (
          Some(syntax::single_name(read.path()?)?.0.into_owned()),
          boolean(read.default()?)?,
        )
      } else {
        (None, boolean(value)?)
      };
      if !excluded.contains(&target) && from.as_ref() != Some(&target) {
        return None;
      }
      let unused = excluded.contains(&target)
        && !extension
          .syntax()
          .descendants()
          .filter_map(Element::as_node)
          .any(|n| {
            syntax::identifier_reference(n).is_some_and(|id| id.text() == target)
              || Select::cast(n).and_then(Select::path).is_some_and(|p| {
                p.components()
                  .any(|c| c.static_name().as_deref() == Some(&target))
              })
              || Parameter::cast(n)
                .and_then(Parameter::name)
                .is_some_and(|t| t.text() == target)
          });
      Some(Rewrite {
        target,
        from,
        fallback,
        unused,
      })
    })
    .collect();
  Some(facts)
}

fn record_inputs(
  inputs: &mut Vec<(&'static str, Phase)>,
  phase: Phase,
  value: Expression<'_, '_>,
  map: &nib_analysis::ScopeMap,
  lambda: nib_analysis::nixon::ElementId,
) {
  // Some extensions concatenate the caller's check inputs into a
  // different phase's list. Only follow references to this lambda.
  let mut terms = vec![value];
  while let Some(term) = terms.pop() {
    let source = match term {
      Expression::Binary(op)
        if op.operator() == Some(nib_analysis::nixon::ast::BinaryOperator::Concatenate) =>
      {
        terms.extend(op.left());
        terms.extend(op.right());
        continue;
      },
      Expression::Select(s)
        if s
          .value()
          .and_then(|v| map.reference_by_element(v.syntax().id()))
          .and_then(nib_analysis::scope::Reference::definition)
          .is_some_and(|id| map.definition(id).node() == lambda) =>
      {
        let Some((key, _)) = s.path().and_then(syntax::single_name) else {
          continue;
        };
        key.into_owned()
      },
      Expression::Literal(l) => {
        let Some(id) = map
          .reference_by_element(l.syntax().id())
          .and_then(nib_analysis::scope::Reference::definition)
        else {
          continue;
        };
        let def = map.definition(id);
        if map.scope(def.scope).node != lambda {
          continue;
        }
        def.name.to_string()
      },
      _ => continue,
    };
    if let Some((input, _)) = test_inputs().find(|(k, _)| *k == source) {
      inputs.push((input, phase));
    }
  }
}
