//! Evaluation selects dependencies before stdenv reads each runtime gate.
use nib_analysis::{
  callee,
  nixon::{TextRange, ast::AstNode as _},
  phase::Phase,
};

use super::{Build, Flag};
use crate::hooks::{Function, HookInput, Registration};

enum Guard<'a> {
  Possible,
  Suppressed(&'a str),
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Blocked<'a> {
  Excluded(&'a str),
  Disabled(&'a str),
  /// In the wrong list. `needs` is a switch the right list's phase also
  /// needs.
  WrongList {
    list:  &'static str,
    needs: Option<&'a str>,
  },
  /// In the wrong list, and the right list's phase is also off.
  Dormant {
    list:   &'static str,
    switch: &'a str,
  },
  Suppressed(&'a str),
  Skipped,
  Multiple,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Placement<'a> {
  Blocked(Blocked<'a>),
  /// Runs, but only because another phase's list loads it.
  Misplaced(&'static str),
}

fn combine<'a>(previous: Option<Blocked<'a>>, reason: Blocked<'a>) -> Blocked<'a> {
  if previous == Some(Blocked::Skipped) || reason == Blocked::Skipped {
    Blocked::Skipped
  } else if previous.is_some_and(|p| p != reason) {
    Blocked::Multiple
  } else {
    reason
  }
}

/// A stdenv phase and the settings that control its execution.
/// Shell writes can change the schedule after Nix selects inputs.
pub struct Stage {
  /// Standard dispatch slot.
  pub phase:       Phase,
  /// Caller setting controlling this slot, if any.
  pub control:     Option<String>,
  /// Gate at evaluation time, normalised to true for enabled.
  pub evaluated:   Flag,
  /// Direct or forwarded replacement body and its source.
  pub replacement: Option<(String, TextRange)>,
  /// A preceding script may change the gate.
  pub mutable:     bool,
}

impl Stage {
  /// Returns [`Flag::Unknown`] if an earlier script may change the setting.
  #[must_use]
  pub const fn enabled(&self) -> Flag {
    if self.mutable {
      Flag::Unknown
    } else {
      self.evaluated
    }
  }
}

impl Build<'_> {
  /// Computes and caches one phase without loading setup scripts.
  #[must_use]
  pub fn stage(&self, phase: Phase) -> &Stage {
    self.stages[phase as usize].get_or_init(|| {
      let (key, required) = phase.gate();
      let rewrite = self.rewrite(key);
      let control = rewrite
        .as_ref()
        .map_or_else(|| Some(key.to_owned()), |r| r.from.clone());
      let gate = if !self.standard_dispatch()
        || self.overridden(key)
        || control
          .as_ref()
          .is_some_and(|k| k != key && self.overridden(k))
      {
        Flag::Unknown
      } else if let Some(r) = &rewrite {
        match &r.from {
          Some(k) if callee::has_entry(self.drv.attrs, k) => self.flag(k),
          _ => Flag::Default(r.fallback),
        }
      } else if self.drv.name == "mkDerivation" {
        match self.flag(key) {
          Flag::Unknown
            if phase.test_inputs().is_none() && !callee::has_entry(self.drv.attrs, key) =>
          {
            Flag::Default(false)
          },
          v => v,
        }
      } else if phase.test_inputs().is_some() || callee::has_entry(self.drv.attrs, key) {
        self.flag(key)
      } else {
        Flag::Unknown
      };
      let evaluated = match gate {
        Flag::Explicit(v) => Flag::Explicit(v == required),
        Flag::Default(v) => Flag::Default(v == required),
        Flag::Unknown => Flag::Unknown,
      };
      let replacement = self
        .bodies()
        .iter()
        .find(|b| b.site.body().is_some_and(|p| self.dispatch(p) == phase))
        .map(|b| (b.site.name.to_string(), b.site.binding.syntax().range()));
      let mutable = self.bodies().iter().any(|b| {
        b.site.phase.is_none_or(|p| self.dispatch(p) < phase) && b.facts(self).writes.contains(key)
      });
      Stage {
        phase,
        control,
        evaluated,
        replacement,
        mutable,
      }
    })
  }

  /// Returns the runtime phase that receives the declared phase body.
  #[must_use]
  pub fn dispatch(&self, phase: Phase) -> Phase {
    if self.drv.name == "mkDerivation" {
      return phase;
    }
    Phase::ALL
      .iter()
      .copied()
      .find(|p| *p != phase && self.forwards_to(phase.name(), p.name()))
      .unwrap_or(phase)
  }

  /// Returns the declared phase's pre- and post-hooks unless the forwarded
  /// body calls only the receiving phase's hooks.
  #[must_use]
  pub fn body_hooks(&self, phase: Phase) -> [&'static str; 2] {
    let target = self.dispatch(phase);
    if target != phase
      && let Some(body) = self.body(phase.name())
    {
      let called = &body.facts(self).usage.hooks;
      let uses = |p: Phase| p.hooks().iter().any(|k| called.contains(*k));
      if !uses(phase) && uses(target) {
        return target.hooks();
      }
    }
    phase.hooks()
  }

  /// Returns the unique default phase function if the caller supplies no body.
  #[must_use]
  pub fn implementation(&self, phase: Phase) -> Option<&Function> {
    if self.stage(phase).replacement.is_some() || callee::has_entry(self.drv.attrs, phase.name()) {
      return None;
    }
    let mut candidates = self.hooks().functions().filter(|f| {
      f.registrations
        .iter()
        .any(|r| r.list == phase.name() && self.guards_allow(r))
    });
    let implementation = candidates.next()?;
    candidates.next().is_none().then_some(implementation)
  }

  pub(super) fn guards_allow(&self, r: &Registration) -> bool {
    !r.guards.partial && matches!(self.guard(r), Some(Guard::Possible))
  }

  /// Lists functions registered in `<hook>Hooks` whose guards allow them to
  /// run.
  pub fn registered(&self, hook: &str) -> impl Iterator<Item = &Function> {
    let list = format!("{hook}Hooks");
    self.hooks().functions().filter(move |f| {
      f.registrations
        .iter()
        .any(|r| r.list == list && self.guards_allow(r))
    })
  }

  // A hook runs only if its list loads and its phase runs. Either way, it
  // belongs in the list of that phase.
  pub(crate) fn placement(&self, input: &HookInput) -> Option<Placement<'_>> {
    let functions = input.functions();
    let file = functions.first()?.file;
    if input.list == nib_analysis::phase::PROPAGATED.native
      || !self.hooks().unique_input(file)
      || self.overridden(input.list)
    {
      return None;
    }
    let loaded = input.gate.map(|p| self.stage(p).evaluated);
    if matches!(loaded, Some(Flag::Default(false) | Flag::Explicit(false))) {
      return self.omitted(input).map(Placement::Blocked);
    }
    let misplaced = self
      .expected(input)
      .filter(|&(phase, _)| self.input_phase(input.list) != Some(phase))
      .map(|(_, list)| list);
    let mut result = None;
    let mut unblocked = false;
    for f in functions.iter().filter(|f| !f.registrations.is_empty()) {
      let Some(reason) = self.blocked_function(f) else {
        unblocked = true;
        continue;
      };
      // Replacing a default implementation is normal. A propagated tool
      // can also be used independently of the hook that provides it.
      if matches!(reason, Blocked::Suppressed(_))
        && (f.default_phase().is_some() || self.uses_propagated_tool(input))
      {
        return None;
      }
      result = Some(combine(result, reason));
    }
    match (unblocked, result, misplaced) {
      (false, Some(Blocked::Disabled(switch)), Some(list)) => {
        Some(Placement::Blocked(Blocked::WrongList {
          list,
          needs: Some(switch),
        }))
      },
      (false, result, _) => result.map(Placement::Blocked),
      (true, _, Some(list))
        if matches!(
          loaded,
          None | Some(Flag::Default(true) | Flag::Explicit(true))
        ) && !self.used_directly(input) =>
      {
        Some(Placement::Misplaced(list))
      },
      (true, ..) => None,
    }
  }

  // An omitted input cannot register even when the package calls runHook.
  // Prefer moving it to a phase the package already uses over enabling more
  // tests.
  fn omitted(&self, input: &HookInput) -> Option<Blocked<'_>> {
    let gate = input.gate?;
    let stage = self.stage(gate);
    let switch = stage.control.as_deref()?;
    match stage.evaluated {
      Flag::Default(false) => {},
      Flag::Explicit(false)
        if switch != gate.gate().0
          && gate.test_inputs().is_some_and(|i| i.native == input.list) => {},
      _ => return None,
    }
    let mut moved = None;
    let mut dormant = None;
    let mut local = false;
    for r in input.functions().iter().flat_map(|f| &f.registrations) {
      if !matches!(self.guard(r), Some(Guard::Possible)) {
        return None;
      }
      // A phase list schedules independent commands, even when the
      // subsequent phase (e.g. distPhase) is disabled.
      if r.list.ends_with("Phases") || Phase::of_script(r.hook()) == Some(gate) {
        local = true;
        continue;
      }
      let (phase, list) = self.expected_list(r)?;
      match self.enabled(phase) {
        Flag::Explicit(true) | Flag::Default(true) => moved = Some(list),
        Flag::Unknown
          if self
            .stage(phase)
            .replacement
            .as_ref()
            .and_then(|(name, _)| self.body(name))
            .is_some_and(|body| body.facts(self).usage.hooks.contains(r.hook())) =>
        {
          moved = Some(list);
        },
        Flag::Unknown => {},
        Flag::Default(false) | Flag::Explicit(false) => {
          // Moving alone does not run the hook, but the list is still wrong.
          if let Some(switch) = self.stage(phase).control.as_deref() {
            dormant = Some(Blocked::Dormant { list, switch });
          }
        },
      }
    }
    moved
      .map(|list| Blocked::WrongList { list, needs: None })
      .or_else(|| local.then_some(Blocked::Excluded(switch)))
      .or(dormant)
  }

  /// The list `input` belongs in, and its phase.
  fn expected(&self, input: &HookInput) -> Option<(Phase, &'static str)> {
    let mut lists = input
      .functions()
      .iter()
      .flat_map(|f| &f.registrations)
      .map(|r| self.expected_list(r));
    let first = lists.next()??;
    lists.all(|l| l == Some(first)).then_some(first)
  }

  /// The list a hook registered by `r` belongs in, and its phase.
  fn expected_list(&self, r: &Registration) -> Option<(Phase, &'static str)> {
    if r.list.ends_with("Phases") {
      return None;
    }
    let phase = Phase::of_script(r.hook())?;
    Some((phase, self.native_inputs(phase)?))
  }

  // A builder can route another phase's list into this one, e.g. Python
  // runs nativeCheckInputs in installCheckPhase. That list is its convention.
  fn native_inputs(&self, phase: Phase) -> Option<&'static str> {
    let lists = Phase::ALL
      .iter()
      .filter_map(|p| Some((p.test_inputs()?.native, *p)))
      .filter(|&(list, _)| self.input_phase(list) == Some(phase))
      .collect::<Vec<_>>();
    let routed = lists.iter().filter(|&&(_, own)| own != phase);
    match (lists.as_slice(), routed.clone().count()) {
      ([(list, _)], _) => Some(list),
      (_, 1) => routed.map(|&(list, _)| list).next(),
      _ => None,
    }
  }

  // The package can call the hook's functions or tools from any phase.
  fn used_directly(&self, input: &HookInput) -> bool {
    let functions = input.functions();
    self.uses_propagated_tool(input)
      || self.bodies().iter().any(|b| {
        let facts = b.facts(self);
        facts.usage.uncertain
          || functions
            .iter()
            .any(|f| facts.usage.calls.contains(&f.name))
      })
      || functions
        .iter()
        .any(|f| f.registrations.iter().any(|r| self.may_invoke(f, r)))
  }

  fn uses_propagated_tool(&self, input: &HookInput) -> bool {
    !input.propagated.is_empty()
      && self.bodies().iter().any(|b| {
        b.script()
          .and_then(crate::shell::Script::commands)
          .is_none_or(|commands| {
            commands.iter().any(|cmd| {
              // An external script can invoke the program on our behalf.
              cmd.name.raw.contains('/')
                || std::iter::once(&cmd.name)
                  .chain(&cmd.args)
                  .filter_map(|word| word.literal)
                  .any(|word| input.propagated.contains(word))
            })
          })
      })
  }

  // A literal replacement can disprove a required emptiness test even
  // when the remaining conditions are unknown. Respect opt-outs.
  fn guard(&self, r: &Registration) -> Option<Guard<'_>> {
    let mut state = Guard::Possible;
    for key in &r.guards.empty {
      if let Some(phase) = Phase::of_script(key).filter(|p| p.name() == key)
        && let Some((name, _)) = &self.stage(phase).replacement
      {
        let body = self.body(name)?;
        if !body.literal() || body.script()?.text.trim().is_empty() || self.overridden(name) {
          return None;
        }
        state = Guard::Suppressed(name);
      } else if callee::has_entry(self.drv.attrs, key) && self.flag(key) != Flag::Explicit(false) {
        return None;
      }
    }
    Some(state)
  }

  // Omitted inputs can contain readers absent from the shell model.
  // Prefer a unique visible reader.
  pub(crate) fn blocked_reader(&self, key: &str) -> Option<(&str, Blocked<'_>)> {
    let model = self.hooks();
    let mut readers = model.functions().filter(|f| f.usage.reads.contains(key));
    let (reader, reason) = if let Some(f) = readers.next() {
      if readers.next().is_some() {
        return None;
      }
      (f, self.blocked_function(f)?)
    } else {
      let mut omitted = model.declarations.iter().flat_map(|input| {
        input
          .functions()
          .iter()
          .filter(|f| f.usage.reads.contains(key))
          .map(move |f| (input, f))
      });
      let (input, f) = omitted.next()?;
      if omitted.next().is_some() {
        return None;
      }
      // A misplaced hook in a disabled phase is reported once, at the input.
      match self.placement(input)? {
        Placement::Blocked(b) if !matches!(b, Blocked::Dormant { .. }) => (f, b),
        _ => return None,
      }
    };
    if self.uses(key)
      || self.used_in_nix(key)
      || self
        .bodies()
        .iter()
        .any(|b| !b.literal() || b.facts(self).usage.uncertain)
    {
      return None;
    }
    Some((&reader.name, reason))
  }

  // Every path must be blocked, including manual invocation.
  pub(crate) fn blocked_function(&self, f: &Function) -> Option<Blocked<'_>> {
    let mut result = None;
    for r in &f.registrations {
      let hook = r.hook();
      let reason = if let Guard::Suppressed(name) = self.guard(r)? {
        Blocked::Suppressed(name)
      } else {
        let phase = Phase::of_script(hook)?;
        let stage = self.stage(phase);
        match stage.enabled() {
          Flag::Default(false) if phase.gate().1 => Blocked::Disabled(stage.control.as_deref()?),
          Flag::Default(true) | Flag::Explicit(true)
            if r.list.ends_with("Hooks") && !r.guards.partial =>
          {
            let body = self.body(&stage.replacement.as_ref()?.0)?;
            if body.script()?.text.trim().is_empty()
              || !body.literal()
              || self.registered(hook).count() != 1
              || self
                .hooks()
                .functions()
                .filter(|g| g.name == f.name)
                .count()
                != 1
            {
              return None;
            }
            Blocked::Skipped
          },
          _ => return None,
        }
      };
      if self.may_invoke(f, r) {
        return None;
      }
      result = Some(combine(result, reason));
    }
    result
  }

  fn may_invoke(&self, f: &Function, r: &Registration) -> bool {
    let hook = r.hook();
    self.bodies().iter().any(|b| {
      let facts = b.facts(self);
      // Indirection inside a replacement may dispatch the original hook.
      // Unrelated helpers (e.g. wrapProgram in postInstall) also use eval.
      let replaces = b.site.body().is_some_and(|p| {
        let phase = self.dispatch(p);
        Some(phase) == Phase::of_script(hook) || r.guards.empty.contains(phase.name())
      });
      facts.usage.uncertain
        || facts.usage.calls.contains(&f.name)
        || facts.usage.hooks.contains(hook)
        || facts.usage.hooks.contains(&f.name)
        || facts
          .writes
          .iter()
          .any(|key| r.guards.empty.contains(key) || key == &r.list)
        || facts
          .usage
          .calls
          .iter()
          .any(|k| k.ends_with("Phase") || k == "runPhase")
        || self.hooks().reachable(facts).iter().any(|g| {
          (replaces && g.usage.uncertain) || g.usage.hooks.contains(hook) || g.name == f.name
        })
    }) || self.hooks().functions().any(|g| {
      !g.registrations.is_empty()
        && (g.usage.hooks.contains(hook)
          || g.usage.hooks.contains(&f.name)
          || g.usage.calls.contains(&f.name))
    })
  }

  /// A uniquely registered function bypassed by the replacement body.
  #[must_use]
  pub fn skipped_hook(&self, hook: &str) -> Option<&Function> {
    let phase = Phase::of_script(hook)?;
    if !self.standard_dispatch()
      || self.stage(phase).replacement.is_none()
      || !matches!(
        self.enabled(phase),
        Flag::Default(true) | Flag::Explicit(true)
      )
    {
      return None;
    }
    let f = self.registered(hook).next()?;
    (self.blocked_function(f) == Some(Blocked::Skipped)).then_some(f)
  }
}
