use nib_analysis::{callee, phase::Phase};

use super::prelude::*;
use crate::build::{Blocked, Build, Flag, Placement};

define_rule! {
  UNREACHABLE_SETUP_HOOK {
    name: "unreachable-setup-hook",
    summary: "A setup hook cannot run",
    category: Correctness,
    default: Off(Warning),
    check: derivation(unreachable),
  }
}

fn unreachable(context: &mut Context<'_>, build: &Build<'_>) {
  if !build.standard_dispatch() {
    return;
  }
  for input in &build.hooks().declarations {
    let Some(Placement::Blocked(blocked)) = build.placement(input) else {
      continue;
    };
    let name = &input.name;
    let message = match blocked {
      Blocked::Excluded(key) => format!("`{name}` requires `{key} = true`"),
      Blocked::Disabled(key) => format!("`{name}` cannot run without `{key} = true`"),
      Blocked::WrongList { list, .. } | Blocked::Dormant { list, .. } => {
        format!("Move `{name}` to `{list}`")
      },
      Blocked::Suppressed(key) => format!("`{key}` disables automatic `{name}` registration"),
      Blocked::Multiple => format!("No enabled phase runs `{name}`"),
      Blocked::Skipped => continue, // Report at the replacement phase below.
    };
    let diagnostic = context.report(input.range, message);
    // A custom runner can still need tools supplied by this input.
    if matches!(blocked, Blocked::Suppressed(_)) && !input.propagated.is_empty() {
      diagnostic.severity = crate::Severity::Hint;
    }
    match blocked {
      Blocked::Dormant { switch, .. } => {
        diagnostic.severity = crate::Severity::Hint;
        diagnostic.note(format!("`{name}` also needs `{switch} = true` to run"));
      },
      Blocked::WrongList {
        needs: Some(switch),
        ..
      } => {
        diagnostic.note(format!("`{name}` also needs `{switch} = true` to run"));
      },
      _ => {},
    }
  }
  for body in build.bodies() {
    let Some(phase) = body.site.body().map(|p| build.dispatch(p)) else {
      continue;
    };
    let Some((name, key)) = callee::single_name(body.site.binding) else {
      continue;
    };
    for hook in phase.hooks() {
      if let Some(function) = build.skipped_hook(hook) {
        context.report(
          component_range(key),
          format!(
            "`{name}` skips `{}` without `runHook {hook}`",
            function.name
          ),
        );
      }
    }
  }
}

define_rule! {
  MISPLACED_SETUP_HOOK {
    name: "misplaced-setup-hook",
    summary: "A setup hook runs from another phase's input list",
    category: Correctness,
    default: Off(Warning),
    check: derivation(misplaced),
  }
}

fn misplaced(context: &mut Context<'_>, build: &Build<'_>) {
  if !build.standard_dispatch() {
    return;
  }
  for input in &build.hooks().declarations {
    let Some(Placement::Misplaced(list)) = build.placement(input) else {
      continue;
    };
    let name = &input.name;
    context
      .report(input.range, format!("Move `{name}` to `{list}`"))
      .note(format!(
        "`{}` loads `{name}` into phases that do not use it",
        input.list
      ));
  }
}

define_rule! {
  OVERWRITTEN_BUILDER_ARGUMENT {
    name: "overwritten-builder-argument",
    summary: "Builder ignores a phase switch",
    category: Correctness,
    default: Off(Warning),
    check: derivation(overwritten),
  }
}

fn overwritten(context: &mut Context<'_>, build: &Build<'_>) {
  if build.drv.name == "mkDerivation" || build.drv.extension.is_some() {
    return;
  }
  for &phase in Phase::ALL {
    let (key, _) = phase.gate();
    let Some(component) = build.drv.attrs.entries().find_map(|entry| {
      match entry {
        AttributeEntry::Binding(b) => {
          let (name, component) = callee::single_name(b)?;
          (name == key).then_some(component)
        },
        AttributeEntry::Inherit(i) => {
          i.attributes()
            .find(|c| c.static_name().as_deref() == Some(key))
        },
      }
    }) else {
      continue;
    };
    let Some(rewrite) = build.rewrite(key).filter(|r| r.unused) else {
      continue;
    };
    let diagnostic = context.report(
      component_range(component),
      format!("`{}` ignores `{key}`", build.drv.name),
    );
    if let Some(from) = rewrite.from {
      diagnostic.note(format!("`{from}` controls `{}`", phase.name()));
    }
  }
}

define_rule! {
  PHASE_HOOK_ORDER {
    name: "phase-hook-order",
    summary: "Repeated or reversed phase hooks",
    category: Correctness,
    default: Off(Warning),
    check: derivation(order),
  }
}

fn order(context: &mut Context<'_>, build: &Build<'_>) {
  if !build.standard_dispatch() {
    return;
  }
  for body in build.bodies() {
    let Some(phase) = body.site.body() else {
      continue;
    };
    if body.script().is_none() {
      continue;
    }
    let facts = body.facts(build);
    if facts.usage.uncertain || facts.hook_calls.len() < 2 {
      continue;
    }
    let hooks = build.body_hooks(phase);
    let mut seen = [None; 2];
    for (name, range) in &facts.hook_calls {
      let Some(i) = hooks.iter().position(|k| k == name) else {
        continue;
      };
      let issue = match (seen[i], i, seen[1]) {
        (Some(first), ..) => Some((first, format!("`runHook {name}` runs twice"))),
        (None, 0, Some(first)) => {
          Some((
            first,
            format!("`runHook {name}` belongs before `runHook {}`", hooks[1]),
          ))
        },
        _ => None,
      };
      if let Some((first, message)) = issue {
        let diagnostic = context.report(*range, message);
        diagnostic.note_at(first, "earlier hook call");
        if matches!(
          build.enabled(build.dispatch(phase)),
          Flag::Explicit(false) | Flag::Default(false)
        ) {
          diagnostic.severity = crate::Severity::Hint;
        }
      }
      seen[i] = Some(*range);
    }
  }
}

define_rule! {
  LATE_PHASE_SWITCH {
    name: "late-phase-switch",
    summary: "Phase switch set after dispatch",
    category: Correctness,
    default: Off(Warning),
    check: derivation(late),
  }
}

fn late(context: &mut Context<'_>, build: &Build<'_>) {
  if !build.standard_dispatch() || build.drv.name != "mkDerivation" {
    return;
  }
  for body in build.bodies() {
    let Some(phase) = body.site.phase else {
      continue;
    };
    let (key, _) = phase.gate();
    let Some(script) = body.script() else {
      continue;
    };
    let facts = script.facts();
    if facts.usage.uncertain
      || !facts.writes.contains(key)
      || build.uses(key)
      || build.invoked_elsewhere(body, key)
    {
      continue;
    }
    for (name, range, _) in &facts.assignments {
      if name == key {
        context.report(
          *range,
          format!("`{key}` is checked before `{}` runs", body.site.name),
        );
      }
    }
  }
}

define_rule! {
  GATED_CHECK_INPUTS {
    name: "gated-check-inputs",
    summary: "Runtime switch cannot add test inputs",
    category: Correctness,
    default: Off(Warning),
    check: derivation(gated),
  }
}

fn gated(context: &mut Context<'_>, build: &Build<'_>) {
  if build.drv.name != "mkDerivation" || !build.standard_dispatch() {
    return;
  }
  for phase in [Phase::Check, Phase::InstallCheck] {
    let (key, _) = phase.gate();
    let names = build
      .inputs(phase)
      .map(|(k, _)| format!("`{k}`"))
      .collect::<Vec<_>>();
    if names.is_empty()
      || !matches!(
        build.stage(phase).evaluated,
        Flag::Default(false) | Flag::Explicit(false)
      )
    {
      continue;
    }
    for body in build.bodies() {
      let Some(earlier) = body.site.phase.filter(|p| *p < phase) else {
        continue;
      };
      let Some(script) = body.script() else {
        continue;
      };
      if script.facts().usage.uncertain
        || !matches!(
          build.enabled(earlier),
          Flag::Explicit(true) | Flag::Default(true)
        )
      {
        continue;
      }
      for (name, range, on) in &script.facts().assignments {
        if name == key && *on {
          context.report(
            *range,
            format!(
              "Set `{key} = true` in Nix to include {}",
              names.join(" and ")
            ),
          );
        }
      }
    }
  }
}
