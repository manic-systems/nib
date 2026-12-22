//! Configuration discovery and selection.
//!
//! Flake discovery forces the names under [`OUTPUTS`] without evaluating
//! individual configurations. Outside a flake, `[eval] configuration` names
//! a file or supplies a Nix expression.

use std::{fs, path::Path};

use nib_analysis::syntax::quote;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
  EvalError,
  NixCli,
  Run,
  eval::json_literal,
  workspace::{Workspace, WorkspaceKind},
};

/// The flake outputs configurations are found under, in order of
/// preference.
pub const OUTPUTS: &[&str] = &[
  "nixosConfigurations",
  "darwinConfigurations",
  "homeConfigurations",
  "finixConfigurations",
];

/// Lists the configurations of a flake.
pub const CONFIGURATIONS_NIX: &str = include_str!("nix/configurations.nix");

/// Normalises a configuration to a target.
pub const TARGET_NIX: &str = include_str!("nix/target.nix");

/// Module system inferred from the flake output or explicit configuration.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum System {
  /// NixOS, or finix under `nixosConfigurations`.
  Nixos,
  /// nix-darwin.
  Darwin,
  /// home-manager.
  Home,
  /// finix.
  Finix,
  /// Named by `[eval] configuration` outside a flake.
  Custom,
}

/// One configuration of a workspace.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Configuration {
  /// The flake output it is under, or `None` outside a flake.
  pub output: Option<String>,
  /// Its attribute name, or the configured file or expression.
  pub name:   String,
  /// Its module system.
  pub system: System,
}

impl Configuration {
  /// Configuration identifier accepted by `[eval] configuration`.
  ///
  /// Uses `output.name` for flakes and the configured text otherwise.
  #[must_use]
  pub fn id(&self) -> String {
    self.output.as_ref().map_or_else(
      || self.name.clone(),
      |output| format!("{output}.{}", self.name),
    )
  }
}

/// Every configuration of a workspace, and the chosen one.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Configurations {
  /// All of them, by output in the order of [`OUTPUTS`], then by name.
  pub all:    Vec<Configuration>,
  /// The index of the chosen one in [`Configurations::all`].
  pub chosen: Option<usize>,
}

impl Configurations {
  /// Returns the chosen configuration.
  #[must_use]
  pub fn chosen(&self) -> Option<&Configuration> {
    self.all.get(self.chosen?)
  }
}

/// Lists workspace configurations and selects one with [`choose`].
///
/// Outside a flake, only an explicit configuration is listed.
///
/// # Errors
///
/// Fails if the flake query fails or its output cannot be decoded.
pub fn configurations(
  backend: &NixCli,
  workspace: &Workspace,
  configured: Option<&str>,
  host: Option<&str>,
  user: Option<&str>,
  run: &Run,
) -> Result<Configurations, EvalError> {
  let WorkspaceKind::Flake(flake) = &workspace.kind else {
    let all = configured.map_or_default(|name| {
      vec![Configuration {
        output: None,
        name:   name.to_owned(),
        system: System::Custom,
      }]
    });
    let chosen = (!all.is_empty()).then_some(0);
    return Ok(Configurations { all, chosen });
  };
  let expression = format!("({CONFIGURATIONS_NIX}) {flake} {}", json_literal(&OUTPUTS));
  let answer = backend.eval(&expression, &workspace.context, run)?;
  let all = OUTPUTS
    .iter()
    .flat_map(|output| {
      let names = answer
        .get(*output)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
      names.into_iter().filter_map(move |name| {
        Some(Configuration {
          output: Some((*output).to_owned()),
          name:   name.as_str()?.to_owned(),
          system: system_of(output),
        })
      })
    })
    .collect::<Vec<_>>();
  Ok(choose(all, configured, host, user))
}

fn system_of(output: &str) -> System {
  match output {
    "darwinConfigurations" => System::Darwin,
    "homeConfigurations" => System::Home,
    "finixConfigurations" => System::Finix,
    _ => System::Nixos,
  }
}

/// Selects an explicit identifier or name, leaving an unmatched request unset.
///
/// Without a request, takes the first host match, then falls back to the
/// first configuration. With a known host, Home Manager also matches
/// `user@host` and `user`.
#[must_use]
pub fn choose(
  all: Vec<Configuration>,
  configured: Option<&str>,
  host: Option<&str>,
  user: Option<&str>,
) -> Configurations {
  if let Some(configured) = configured {
    let chosen = all
      .iter()
      .position(|configuration| configuration.id() == configured)
      .or_else(|| {
        all
          .iter()
          .position(|configuration| configuration.name == configured)
      });
    return Configurations { all, chosen };
  }
  let matches = |configuration: &Configuration| {
    let Some(host) = host else { return false };
    if configuration.name == host {
      return true;
    }
    configuration.system == System::Home
      && user.is_some_and(|user| {
        configuration.name == format!("{user}@{host}") || configuration.name == user
      })
  };
  let chosen = all
    .iter()
    .position(matches)
    .or_else(|| (!all.is_empty()).then_some(0));
  Configurations { all, chosen }
}

/// Reads the host name from the Linux kernel, `/etc/hostname` or `HOSTNAME`,
/// in that order.
#[must_use]
pub fn host_name() -> Option<String> {
  ["/proc/sys/kernel/hostname", "/etc/hostname"]
    .iter()
    .find_map(|file| fs::read_to_string(file).ok())
    .or_else(|| std::env::var("HOSTNAME").ok())
    .map(|name| name.trim().to_owned())
    .filter(|name| !name.is_empty())
}

/// A configuration of another module system inside an option's value, such as
/// one Home Manager user's.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Instance {
  /// The option in the configuration around it.
  pub option: Vec<String>,
  /// Its attribute, list index or flake-parts system, when it has one.
  pub name:   Option<String>,
  /// Where its value is in the configuration around it, with `None` for list
  /// elements.
  pub place:  Vec<Option<String>>,
}

impl Instance {
  /// Returns where its value is in the configuration around it.
  #[must_use]
  pub fn path(&self) -> Vec<String> {
    self
      .option
      .iter()
      .chain(self.name.iter())
      .cloned()
      .collect()
  }
}

/// A configuration ready to be queried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Target {
  pub configuration: Configuration,
  /// The nested configurations leading to this one, outermost first. Empty
  /// for the configuration itself.
  pub instances:     Vec<Instance>,
  /// An expression that yields the normalised configuration.
  pub expression:    String,
}

impl Target {
  /// Builds a query target without evaluating the configuration.
  ///
  /// Outside a flake, a whitespace-free name pointing to a file imports
  /// that file as an evaluated configuration or a NixOS module. Other
  /// names are used directly as Nix expressions.
  #[must_use]
  pub fn new(workspace: &Workspace, configuration: Configuration) -> Self {
    let value = match (&workspace.kind, &configuration.output) {
      (WorkspaceKind::Flake(flake), Some(output)) => {
        format!("{flake}.{}.{}", quote(output), quote(&configuration.name))
      },
      _ => custom(&workspace.root, &configuration.name),
    };
    let expression = format!("(({TARGET_NIX}).of ({value}))");
    Self {
      configuration,
      instances: Vec::new(),
      expression,
    }
  }

  /// Returns the target for `instance`, a configuration nested in this one.
  #[must_use]
  pub fn nested(&self, instance: &Instance) -> Self {
    let mut instances = self.instances.clone();
    instances.push(instance.clone());
    Self {
      configuration: self.configuration.clone(),
      instances,
      expression: format!(
        "(({TARGET_NIX}).child ({}) {})",
        self.expression,
        json_literal(instance)
      ),
    }
  }

  /// Identifies the target to users, as [`Configuration::id`] followed by the
  /// path of each nested configuration.
  #[must_use]
  pub fn id(&self) -> String {
    std::iter::once(self.configuration.id())
      .chain(
        self
          .instances
          .iter()
          .map(|instance| instance.path().join(".")),
      )
      .collect::<Vec<_>>()
      .join(" ")
  }

  // Identifies it within a workspace.
  pub(crate) fn key(&self) -> (&Configuration, &[Instance]) {
    (&self.configuration, &self.instances)
  }
}

fn custom(root: &Path, name: &str) -> String {
  let file = root.join(name);
  if !name.contains(char::is_whitespace) && file.is_file() {
    let file = quote(&file.display().to_string());
    return format!(
      "(let file = {file}; value = import file; in if builtins.isAttrs value && value ? options \
       && value ? config then value else import <nixpkgs/nixos> {{ configuration = file; }})"
    );
  }
  format!("({name})")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn configuration(output: &str, name: &str) -> Configuration {
    Configuration {
      output: Some(output.to_owned()),
      name:   name.to_owned(),
      system: system_of(output),
    }
  }

  #[test]
  fn chooses_in_order() {
    let all = vec![
      configuration("nixosConfigurations", "a"),
      configuration("nixosConfigurations", "b"),
      configuration("homeConfigurations", "me@c"),
    ];
    let chosen = |configured, host| {
      let found = choose(all.clone(), configured, host, Some("me"));
      found.chosen().map(Configuration::id)
    };
    assert_eq!(
      chosen(Some("homeConfigurations.me@c"), Some("b")),
      Some("homeConfigurations.me@c".to_owned())
    );
    assert_eq!(
      chosen(Some("b"), None),
      Some("nixosConfigurations.b".to_owned())
    );
    assert_eq!(chosen(Some("x"), None), None);
    assert_eq!(
      chosen(None, Some("b")),
      Some("nixosConfigurations.b".to_owned())
    );
    assert_eq!(
      chosen(None, Some("c")),
      Some("homeConfigurations.me@c".to_owned())
    );
    assert_eq!(
      chosen(None, Some("z")),
      Some("nixosConfigurations.a".to_owned())
    );
  }
}
