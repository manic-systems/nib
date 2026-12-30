use nib_analysis::{callee, phase::Phase};

use super::prelude::*;
use crate::{
  Severity,
  build::{Build, Flag},
};

define_rule! {
  INEFFECTIVE_BUILDER_ARGUMENT {
    name: "ineffective-builder-argument",
    summary: "Argument ignored by a phase or hook",
    category: Correctness,
    default: On(Warning),
    check: derivation(check),
  }
}

fn check(context: &mut Context<'_>, build: &Build<'_>) {
  if !build.standard_dispatch() {
    return;
  }
  super::disabled_tests::cargo::misplaced_skip(context, build);
  disabled_phases(context, build);
  if build.drv.name == "mkDerivation" {
    disabled_inputs(context, build);
  }
  for binding in build
    .drv
    .attrs
    .syntax()
    .child_nodes()
    .filter_map(Binding::cast)
  {
    let Some((key, component)) = callee::single_name(binding) else {
      continue;
    };
    if build.drv.declares(&key) {
      continue;
    }
    let message = match callee::argument_kind(&key) {
      Some(callee::ArgumentKind::Hook) => bypassed_hook(build, &key),
      None if key.ends_with("Flags") => ignored_flag(build, &key),
      _ => None,
    };
    if let Some(message) = message {
      context.report(component_range(component), message);
    }
  }
}

fn ignored_flag(build: &Build<'_>, key: &str) -> Option<String> {
  let (hook, tool) = build.flag_hook(key)?;
  if build.argument_used(key) {
    return None;
  }
  let mut alternatives = hook
    .usage
    .reads
    .iter()
    .filter(|k| k.starts_with(tool) && k.ends_with("Flags"));
  Some(match (alternatives.next(), alternatives.next()) {
    (Some(other), None) => format!("`{}` reads `{other}` instead of `{key}`", hook.name),
    _ => format!("`{}` does not read `{key}`", hook.name),
  })
}

fn disabled_phases(context: &mut Context<'_>, build: &Build<'_>) {
  for body in build.bodies() {
    let Some(original) = body.site.phase else {
      continue;
    };
    let phase = body.site.body().map_or(original, |p| build.dispatch(p));
    let (gate, enabled) = phase.gate();
    let stage = build.stage(phase);
    let Some(switch) = stage.control.as_deref() else {
      continue;
    };
    // Wrapper arguments need evidence of how they reach stdenv. A
    // same-named boolean alone does not establish the effective gate.
    let redirected = switch != gate;
    if !redirected && build.drv.name != "mkDerivation" {
      continue;
    }
    let name = &body.site.name;
    let (severity, message) = match stage.enabled() {
      Flag::Explicit(false) => {
        let value = !enabled;
        // Packages often keep the test script while disabling a flaky suite.
        let severity = match phase {
          Phase::Check | Phase::InstallCheck if switch == original.gate().0 => Severity::Hint,
          _ => Severity::Warning,
        };
        (
          severity,
          format!("`{name}` is skipped by `{switch} = {value}`"),
        )
      },
      Flag::Default(false) if !redirected && enabled && body.site.body().is_some() => {
        let other = match phase {
          Phase::Check => Phase::InstallCheck,
          Phase::InstallCheck => Phase::Check,
          _ => continue,
        };
        if body.script().is_none() || !body.facts(build).has_command {
          continue;
        }
        let only = !callee::has_entry(build.drv.attrs, other.name());
        let (alternate, _) = other.gate();
        if only && build.flag(alternate) == Flag::Explicit(true) {
          (
            Severity::Warning,
            format!("`{alternate}` leaves `{name}` disabled. Set `{switch} = true`"),
          )
        } else {
          let inputs =
            build.inputs(phase).next().is_some() || (only && build.inputs(other).next().is_some());
          (
            if inputs {
              Severity::Warning
            } else {
              Severity::Hint
            },
            format!("`{name}` is disabled by default without `{switch} = true`"),
          )
        }
      },
      _ => continue,
    };
    if build.invoked_elsewhere(body, gate) {
      continue;
    }
    if let Some((_, key)) = callee::single_name(body.site.binding) {
      let diagnostic = context.report(component_range(key), message);
      diagnostic.severity = severity;
      if body.site.body().is_some() {
        for (input, binding) in build.inputs(phase) {
          if let Some((_, key)) = callee::single_name(binding) {
            diagnostic.note_at(component_range(key), format!("`{input}` is also disabled"));
          }
        }
      }
    }
  }
}

// stdenv adds check inputs only when the corresponding switch is set.
// Attach these to a phase diagnostic above when the package defines one.
fn disabled_inputs(context: &mut Context<'_>, build: &Build<'_>) {
  for phase in [Phase::Check, Phase::InstallCheck] {
    if callee::has_entry(build.drv.attrs, phase.name()) {
      continue;
    }
    let (switch, _) = phase.gate();
    for (name, binding) in build.inputs(phase) {
      if !matches!(
        build.enabled(phase),
        Flag::Default(false) | Flag::Explicit(false)
      ) || build.uses(name)
        || context.diagnostics.iter().any(|d| {
          d.rule == super::phases::UNREACHABLE_SETUP_HOOK.meta.name
            && binding.syntax().range().contains_range(d.range)
        })
      {
        continue;
      }
      if let Some((_, key)) = callee::single_name(binding) {
        context
          .report(
            component_range(key),
            format!("`{name}` requires `{switch} = true`"),
          )
          .severity = Severity::Hint;
      }
    }
  }
}

fn bypassed_hook(build: &Build<'_>, key: &str) -> Option<String> {
  let (name, reason) = build.blocked_reader(key)?;
  Some(match reason {
    crate::build::Blocked::Suppressed(phase) => {
      format!("`{phase}` bypasses `{name}`, which reads `{key}`")
    },
    _ => format!("`{key}` has no effect because `{name}` cannot run"),
  })
}
