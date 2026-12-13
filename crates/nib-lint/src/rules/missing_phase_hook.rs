use nib_analysis::callee;

use super::prelude::*;
use crate::build::Build;

define_rule! {
  MISSING_PHASE_HOOK {
    name: "missing-phase-hook",
    summary: "Missing hook in an overridden phase",
    category: Style,
    default: Off(Warning),
    check: derivation(check),
  }
}

fn check(context: &mut Context<'_>, build: &Build<'_>) {
  for body in build.bodies() {
    let Some(phase) = body.site.body() else {
      continue;
    };
    if !body.literal() {
      continue;
    }
    let facts = body.facts(build);
    // A replacement that delegates to the original phase can still run its
    // hooks.
    if facts.usage.uncertain
      || facts.usage.calls.is_empty()
      || facts.usage.calls.contains(phase.name())
      || facts.usage.calls.contains(build.dispatch(phase).name())
    {
      continue;
    }
    let mut hooks = facts.usage.hooks.clone();
    for function in build.hooks().reachable(facts) {
      hooks.extend(function.usage.hooks.iter().cloned());
    }
    let specific = context.diagnostics.iter().any(|d| {
      d.rule == super::phases::UNREACHABLE_SETUP_HOOK.meta.name
        && body.site.binding.syntax().range().contains_range(d.range)
    });
    let missing = build
      .body_hooks(phase)
      .into_iter()
      .filter(|key| !(hooks.contains(*key) || specific && build.skipped_hook(key).is_some()))
      .map(|name| format!("`runHook {name}`"))
      .collect::<Vec<_>>();
    if !missing.is_empty()
      && let Some((name, key)) = callee::single_name(body.site.binding)
    {
      let calls = missing.join(" and ");
      context.report(component_range(key), format!("`{name}` is missing {calls}"));
    }
  }
}
