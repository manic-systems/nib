use nib_analysis::{
  callee::{ArgumentKind, argument_kind, derivation_arguments, has_entry},
  nixon::ast::{AttributeComponent, AttributeEntry},
};

use crate::{Context, Fix, TextEdit, rules::similar::edit_distance};

define_rule! {
  MKDERIVATION_TYPO {
    name: "mkderivation-typo",
    summary: "Possible typo in a builder argument",
    category: Correctness,
    default: On(Warning),
    check: derivation(check),
  }
}

fn check<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  let drv = build.drv;
  let set = drv.attrs;
  for entry in set.entries() {
    let AttributeEntry::Binding(binding) = entry else {
      continue;
    };
    let Some(component) = binding.path().and_then(|path| path.components().next()) else {
      continue;
    };
    let Some(name) = component.static_name() else {
      continue;
    };
    if argument_kind(&name).is_some() || nib_analysis::arguments::wrapper_argument(drv, &name) {
      continue;
    }
    let mut candidates = near_misses(&name);
    // Uppercase environment variables (e.g. LDFLAGS) can have a separate
    // meaning from a wrapper's lowercase parameter.
    if name.bytes().any(|c| c.is_ascii_lowercase()) {
      candidates.extend(drv.parameters().filter(|key| similar(&name, key)));
      candidates.sort_unstable();
      candidates.dedup();
    }
    if candidates.iter().any(|key| key.eq_ignore_ascii_case(&name)) {
      candidates.retain(|key| key.eq_ignore_ascii_case(&name));
    } else {
      candidates.retain(|key| !has_entry(set, key));
    }
    let Some(first) = candidates.first() else {
      continue;
    };
    if build.argument_used(&name) || build.flag_hook(&name).is_some() {
      continue;
    }
    let range = nib_analysis::syntax::component_range(component);
    let shown = candidates
      .iter()
      .map(|candidate| format!("`{candidate}`"))
      .collect::<Vec<_>>()
      .join(" or ");
    let diagnostic = context.report(
      range,
      format!("unknown argument `{name}`. Did you mean {shown}?"),
    );
    if candidates.len() == 1 && !has_entry(set, first) {
      let replacement = match component {
        AttributeComponent::String(_) => format!("\"{first}\""),
        _ => (*first).to_owned(),
      };
      diagnostic.fix(Fix::unsafe_(format!("Rename to `{first}`"), vec![
        TextEdit::replace(range, replacement),
      ]));
    }
  }
}

fn near_misses(name: &str) -> Vec<&'static str> {
  if argument_kind(name).is_some() {
    return Vec::new();
  }
  derivation_arguments()
    .iter()
    .filter(|(_, kind)| *kind == ArgumentKind::Core)
    .map(|(known, _)| *known)
    .filter(|known| similar(name, known))
    .collect()
}

fn similar(name: &str, known: &str) -> bool {
  name.eq_ignore_ascii_case(known)
    || (known.len().abs_diff(name.len()) <= 1
      && known.len() >= 7
      && name.len() >= 7
      && edit_distance(&name.to_ascii_lowercase(), &known.to_ascii_lowercase()) == 1)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn table_is_sorted_and_unique() {
    assert!(
      derivation_arguments()
        .windows(2)
        .all(|pair| pair[0].0 < pair[1].0)
    );
  }

  #[test]
  fn real_names_never_flag_each_other() {
    for (name, _) in derivation_arguments() {
      assert!(near_misses(name).is_empty(), "{name}");
    }
  }

  #[test]
  fn finds_typos() {
    assert_eq!(near_misses("buildinputs"), ["buildInputs"]);
    assert_eq!(near_misses("nativeBuildInput"), ["nativeBuildInputs"]);
    assert_eq!(near_misses("postinstall"), ["postInstall"]);
    assert_eq!(near_misses("myCustomVariable"), [] as [&str; 0]);
  }
}
