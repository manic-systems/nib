use std::collections::BTreeSet;

use nib_analysis::{
  callee::{self, Derivation},
  nixon::ast::{AttributeComponent, AttributeEntry, AttributeSet, Binding, Expression},
  syntax,
};

use super::Model;

/// Output names and shell variables visible in a phase.
pub struct Variables {
  /// Variables with unknown values, including setup hook declarations.
  pub names:   BTreeSet<String>,
  /// Declared outputs, or the default output when omitted.
  pub outputs: Vec<String>,
}

impl Model {
  /// Collects shell names without evaluating attribute values.
  #[must_use]
  pub fn variables(&self, drv: Derivation<'_>) -> Variables {
    let mut variables = self
      .scripts
      .iter()
      .flat_map(|s| s.variables.iter().cloned())
      .collect::<BTreeSet<_>>();
    let mut outputs = Vec::new();
    if let Some(environment) = &self.environment {
      variables.extend(environment.variables.iter().cloned());
      outputs.clone_from(&environment.outputs);
    } else {
      attributes(drv.attrs, &mut variables, false);
      if let Some(Expression::List(list)) =
        callee::binding(drv.attrs, "outputs").and_then(Binding::value)
      {
        outputs.extend(list.items().filter_map(|item| {
          match item {
            Expression::String(string) => syntax::plain_string(string),
            _ => None,
          }
        }));
      } else if !callee::has_entry(drv.attrs, "outputs") {
        outputs.push("out".to_owned());
      }
    }

    Variables {
      names: variables,
      outputs,
    }
  }
}

fn attributes(set: AttributeSet<'_, '_>, names: &mut BTreeSet<String>, nested: bool) {
  for entry in set.entries() {
    match entry {
      AttributeEntry::Inherit(inherit) => {
        names.extend(
          inherit
            .attributes()
            .filter_map(AttributeComponent::static_name)
            .map(std::borrow::Cow::into_owned),
        );
      },
      AttributeEntry::Binding(binding) => {
        let Some(path) = binding.path() else { continue };
        let mut components = path.components();
        let Some(key) = components.next().and_then(AttributeComponent::static_name) else {
          continue;
        };
        if !nested && key == "env" {
          if let Some(component) = components.next() {
            names.extend(component.static_name().map(std::borrow::Cow::into_owned));
          } else if let Some(Expression::AttributeSet(env)) = binding.value() {
            attributes(env, names, true);
          }
        } else if nested || !matches!(&*key, "meta" | "passthru") {
          names.insert(key.into_owned());
        }
      },
    }
  }
}
