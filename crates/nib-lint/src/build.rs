//! Lazy analysis of a single derivation.
mod defaults;
mod plan;
use std::cell::OnceCell;

pub use defaults::Flag;
use nib_analysis::{
  Db,
  Parsed,
  ScopeMap,
  SourceFile,
  Type,
  arguments::PackageFunction,
  callee::{self, Derivation},
  nixon::{
    Element,
    ast::{
      Apply,
      AstNode as _,
      AttributeComponent,
      Binding,
      Expression,
      StringExpression,
      StringPart,
    },
  },
  phase::{self, Phase, PhaseBinding},
  resolve::unparenthesise,
};
pub use plan::Stage;
pub(crate) use plan::{Blocked, Placement};

use crate::{
  hooks::{self, Model},
  shell::{Facts, Script},
};

/// Cached facts about one builder call.
pub struct Build<'a> {
  /// Resolved builder and its argument set.
  pub drv:           Derivation<'a>,
  pub(crate) db:     &'a dyn Db,
  pub(crate) file:   SourceFile,
  pub(crate) parsed: &'a Parsed,
  pub(crate) scopes: &'a ScopeMap,
  stages:            [OnceCell<Stage>; Phase::ALL.len()],
  hooks:             OnceCell<Model>,
  bodies:            OnceCell<Vec<Body<'a>>>,
  function:          OnceCell<Option<PackageFunction>>,
  parameters:        OnceCell<Type>,
}

impl<'a> Build<'a> {
  /// Initialises analysis without evaluating Nix or traversing the filesystem.
  #[must_use]
  pub fn new(
    db: &'a dyn Db,
    file: SourceFile,
    parsed: &'a Parsed,
    scopes: &'a ScopeMap,
    drv: Derivation<'a>,
  ) -> Self {
    Self {
      drv,
      db,
      file,
      parsed,
      scopes,
      stages: std::array::from_fn(|_| OnceCell::new()),
      hooks: OnceCell::new(),
      bodies: OnceCell::new(),
      function: OnceCell::new(),
      parameters: OnceCell::new(),
    }
  }

  /// Resolves and caches visible setup hooks and the build environment.
  #[must_use]
  pub fn hooks(&self) -> &Model {
    self
      .hooks
      .get_or_init(|| Model::load(self.db, self.file, self))
  }

  pub(crate) fn function(&self) -> Option<&PackageFunction> {
    if self.drv.customised {
      return None;
    }
    self
      .function
      .get_or_init(|| PackageFunction::resolve(self.db, self.file, self.drv.call))
      .as_ref()
  }

  pub(crate) fn bodies(&self) -> &[Body<'a>] {
    self.bodies.get_or_init(|| {
      phase::scripts(self.drv)
        .map(|site| {
          Body {
            site,
            script: OnceCell::new(),
            fragments: OnceCell::new(),
          }
        })
        .collect()
    })
  }

  pub(crate) fn body(&self, key: &str) -> Option<&Body<'a>> {
    self.bodies().iter().find(|b| b.site.name == key)
  }

  pub(crate) fn into_bodies(self) -> Vec<Body<'a>> {
    self.bodies.into_inner().unwrap_or_default()
  }

  /// Whether the call leaves the standard stdenv phase schedule intact.
  #[must_use]
  pub fn standard_dispatch(&self) -> bool {
    !self.drv.customised
      && self.drv.extension.is_none()
      && !self.dynamic_keys()
      && ![
        "phases",
        "buildCommand",
        "buildCommandPath",
        "builder",
        "prePhases",
      ]
      .iter()
      .any(|k| callee::has_entry(self.drv.attrs, k))
  }

  /// Returns the runtime phase setting and its origin.
  #[must_use]
  pub fn enabled(&self, phase: Phase) -> Flag {
    self.stage(phase).enabled()
  }

  pub(crate) fn uses(&self, key: &str) -> bool {
    self.bodies().iter().any(|b| {
      (b.site.phase.is_none() && b.site.name == key) || b.facts(self).usage.reads.contains(key)
    })
  }

  // A custom variable may also be consumed through finalAttrs or a
  // recursive reference, including inside a Nix interpolation.
  pub(crate) fn argument_used(&self, key: &str) -> bool {
    self.uses(key)
      || self
        .hooks()
        .functions()
        .any(|f| f.usage.reads.contains(key))
      || self.used_in_nix(key)
  }

  fn used_in_nix(&self, key: &str) -> bool {
    self
      .drv
      .attrs
      .syntax()
      .descendants()
      .filter_map(Element::as_node)
      .any(|node| {
        match Expression::cast(node) {
          Some(Expression::Select(select)) => {
            select.path().is_some_and(|p| {
              p.components()
                .any(|c| c.static_name().as_deref() == Some(key))
            })
          },
          Some(Expression::Literal(lit)) => lit.identifier().is_some_and(|id| id.text() == key),
          _ => false,
        }
      })
  }

  // Link e.g. toolCheckFlags to toolCheckHook, or toolFlags to
  // toolConfigurePhase. A spelling alone is never evidence of a hook.
  pub(crate) fn flag_hook(&self, key: &str) -> Option<(&hooks::Function, &str)> {
    let stem = key.strip_suffix("Flags").filter(|s| !s.is_empty())?;
    let model = self.hooks();
    let mut matches = model.functions().filter_map(|f| {
      let phase = f.default_phase()?;
      let name = f
        .name
        .strip_suffix("Hook")
        .or_else(|| f.name.strip_suffix("Phase"))?;
      let tool = name.strip_suffix(phase.stem()).filter(|s| !s.is_empty())?;
      (name == stem || (phase == Phase::Configure && tool == stem)).then_some((f, tool))
    });
    let (f, tool) = matches.next()?;
    let phase = f.default_phase()?;
    if matches.next().is_some()
      || f.usage.uncertain
      || self
        .bodies()
        .iter()
        .any(|b| b.site.phase == Some(phase) && b.facts(self).usage.uncertain)
      || !self.guards_allow(&f.registrations[0])
      || model
        .functions()
        .any(|other| other != f && other.default_phase() == Some(phase))
    {
      return None;
    }
    let (switch, enabled) = phase.gate();
    if callee::has_entry(self.drv.attrs, switch) {
      if self.flag(switch) != Flag::Explicit(enabled) {
        return None;
      }
    } else if self.drv.name == "mkDerivation"
      && enabled
      && self.enabled(phase) != Flag::Default(true)
    {
      return None;
    }
    Some((f, tool))
  }

  pub(crate) fn inputs(
    &self,
    phase: Phase,
  ) -> impl Iterator<Item = (&'static str, Binding<'a, 'a>)> + '_ {
    phase
      .test_inputs()
      .into_iter()
      .flat_map(|i| [i.host, i.native])
      .filter_map(|name| {
        let binding = callee::binding(self.drv.attrs, name)?;
        (!phase::items(binding.value()?).is_empty()).then_some((name, binding))
      })
  }

  pub(crate) fn invoked_elsewhere(&self, body: &Body<'_>, switch: &str) -> bool {
    let key = body.site.name.as_ref();
    self.bodies().iter().any(|other| {
      if other.site.name == key {
        return false;
      }
      let facts = other.facts(self);
      facts.usage.uncertain
        || facts.usage.calls.contains(key)
        || facts.usage.hooks.contains(key)
        || facts.usage.reads.contains(key)
        || facts.writes.contains(switch)
        || self
          .hooks()
          .reachable(facts)
          .iter()
          .any(|f| f.usage.hooks.contains(key))
    }) || self
      .hooks()
      .functions()
      .any(|f| !f.registrations.is_empty() && f.usage.hooks.contains(key))
  }

  // A by-name package can reach itself through its own callPackage argument,
  // e.g. `passthru.tests.x = gzip.overrideAttrs { doCheck = true; }`.
  fn names_package(&self, base: nib_analysis::nixon::Node<'_, '_>) -> bool {
    let Some(name) = nib_analysis::syntax::identifier_reference(base) else {
      return false;
    };
    let Some(lambda) = self.parsed.root().child_nodes().next().map(unparenthesise) else {
      return false;
    };
    self
      .scopes
      .reference_by_element(base.id())
      .and_then(nib_analysis::scope::Reference::definition)
      .is_some_and(|id| self.scopes.scope(self.scopes.definition(id).scope).node == lambda.id())
      && nib_analysis::arguments::nixpkgs(self.db, self.file).is_some_and(|root| {
        nib_analysis::packages::by_name(&root, name.text()) == *self.file.path(self.db)
      })
  }

  // Only an override of this expression or its own finalPackage is relevant.
  fn overridden(&self, switch: &str) -> bool {
    let Some(argument) = self.drv.call.argument() else {
      return false;
    };
    let lambda = unparenthesise(argument.syntax());
    self
      .drv
      .attrs
      .syntax()
      .descendants()
      .filter_map(Element::as_node)
      .chain(self.drv.call.syntax().ancestors())
      .filter_map(Apply::cast)
      .any(|call| {
        let Some(Expression::Select(select)) = call.function() else {
          return false;
        };
        let Some(attrs) = call.argument().and_then(callee::arguments) else {
          return false;
        };
        if !callee::has_entry(attrs, switch) || select.or_token().is_some() {
          return false;
        }
        let Some(base) = select.value().map(|e| unparenthesise(e.syntax())) else {
          return false;
        };
        let Some(path) = select.path() else {
          return false;
        };
        let Some(names) = path
          .components()
          .map(AttributeComponent::static_name)
          .collect::<Option<Vec<_>>>()
        else {
          return false;
        };
        match names.as_slice() {
          [method] if method == "overrideAttrs" => {
            base == self.drv.call.syntax() || self.names_package(base)
          },
          [package, method] if package == "finalPackage" && method == "overrideAttrs" => {
            self
              .scopes
              .reference_by_element(base.id())
              .and_then(nib_analysis::scope::Reference::definition)
              .is_some_and(|id| self.scopes.definition(id).node() == lambda.id())
          },
          _ => false,
        }
      })
  }
}

pub(crate) struct Body<'a> {
  pub site:  PhaseBinding<'a>,
  script:    OnceCell<Option<Script>>,
  fragments: OnceCell<Facts>,
}

impl Body<'_> {
  pub(crate) fn script(&self) -> Option<&Script> {
    self
      .script
      .get_or_init(|| {
        Script::project(StringExpression::cast(unparenthesise(
          self.site.binding.value()?.syntax(),
        ))?)
      })
      .as_ref()
  }

  pub(crate) fn into_script(self) -> Option<Script> {
    self.script.into_inner().flatten()
  }

  pub(crate) fn literal(&self) -> bool {
    matches!(self.site.binding.value(), Some(Expression::String(s)) if !s.parts().any(|p| matches!(p, StringPart::Interpolation(_))))
  }

  pub(crate) fn facts(&self, build: &Build<'_>) -> &Facts {
    if let Some(script) = self.script() {
      return script.facts();
    }
    // As in the editor, only inspect arguments that actually yield shell
    // text. A string in an optionalString condition is not a phase body.
    self.fragments.get_or_init(|| {
      let mut facts = Facts::default();
      let mut found = false;
      for string in self
        .site
        .binding
        .syntax()
        .descendants()
        .filter_map(Element::as_node)
        .filter_map(StringExpression::cast)
      {
        if hooks::phase_binding(build.parsed, build.scopes, string)
          .is_some_and(|b| b.syntax() == self.site.binding.syntax())
          && let Some(script) = Script::project(string)
        {
          facts.record(&script);
          found = true;
        }
      }
      facts.usage.uncertain |= !found;
      facts
    })
  }
}
