//! Configuration discovery and selection.
//!
//! Flake discovery forces the names under each [`Output`] without evaluating
//! individual configurations. Outside a flake, `[eval] configurations` names
//! files or supplies Nix expressions. A flake that uses flake-parts has that
//! module system too, and a Nixpkgs checkout falls back to the base NixOS
//! module system.

use std::{
  collections::HashMap,
  fmt,
  fs,
  path::{Path, PathBuf},
};

use nib_analysis::syntax::quote;
use nib_config::{CONTEXT_NAME, Layer};
use serde::{Deserialize, Serialize};

use crate::{
  EvalError,
  NixCli,
  Run,
  bindings::loader,
  eval::json_literal,
  query::decode,
  workspace::{Workspace, WorkspaceKind},
};

/// A flake output configurations are found under.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Output {
  NixosConfigurations,
  DarwinConfigurations,
  HomeConfigurations,
  FinixConfigurations,
}

impl Output {
  /// All of them, in order of preference.
  pub const ALL: [Self; 4] = [
    Self::NixosConfigurations,
    Self::DarwinConfigurations,
    Self::HomeConfigurations,
    Self::FinixConfigurations,
  ];

  /// Returns the attribute name of the output.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::NixosConfigurations => "nixosConfigurations",
      Self::DarwinConfigurations => "darwinConfigurations",
      Self::HomeConfigurations => "homeConfigurations",
      Self::FinixConfigurations => "finixConfigurations",
    }
  }
}

impl fmt::Display for Output {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.as_str())
  }
}

/// Lists the configurations of a flake.
pub const CONFIGURATIONS_NIX: &str = include_str!("nix/configurations.nix");

/// Normalises a configuration to a target.
pub const TARGET_NIX: &str = include_str!("nix/target.nix");

/// Where a configuration comes from.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Origin {
  /// An output of the workspace's flake.
  Flake { output: Output },
  /// The flake's own modules, evaluated by flake-parts.
  FlakeParts,
  /// Base NixOS module system in a Nixpkgs checkout
  /// (`nixos/lib/eval-config.nix` with `modules = [ ]`).
  Nixpkgs,
  /// `[eval] configurations` outside a flake.
  Configured,
  /// An entry of a `context.nix`.
  Context { file: PathBuf, layer: Layer },
}

impl Origin {
  /// Whether this configuration acts as the fallback for files with no other
  /// context. Flake-parts modules and context-file entries are not fallbacks.
  #[must_use]
  pub const fn is_ambient(&self) -> bool {
    match self {
      Self::Flake { .. } | Self::Nixpkgs | Self::Configured => true,
      Self::FlakeParts | Self::Context { .. } => false,
    }
  }
}

/// One configuration of a workspace.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct Configuration {
  pub origin: Origin,
  /// Its attribute name, the configured file or expression, or the name of the
  /// entry.
  pub name:   String,
}

impl Configuration {
  /// Names the configuration to users. `[eval] configurations` accepts the name
  /// of a flake output and the configured text.
  #[must_use]
  pub fn id(&self) -> String {
    let name = &self.name;
    match &self.origin {
      Origin::Flake { output } => format!("{output}.{name}"),
      Origin::FlakeParts | Origin::Nixpkgs | Origin::Configured => name.clone(),
      Origin::Context { layer, .. } => {
        let owner = match layer {
          Layer::User => "user's ",
          Layer::Project => "",
        };
        format!("{} of the {owner}{CONTEXT_NAME}", quote(name))
      },
    }
  }

  /// Returns the fallback file (such as `flake.nix` or `context.nix`) used
  /// for diagnostics that have no specific source location.
  #[must_use]
  pub fn entry_file(&self, root: Option<&Path>) -> Option<PathBuf> {
    match &self.origin {
      Origin::Flake { .. } | Origin::FlakeParts | Origin::Nixpkgs => Some(root?.join("flake.nix")),
      Origin::Configured => {
        let file = root?.join(&self.name);
        Some(if file.is_file() {
          file
        } else {
          root?.join("default.nix")
        })
      },
      Origin::Context { file, .. } => Some(file.clone()),
    }
  }
}

/// The chosen configurations of a workspace.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Configurations {
  /// In the order requested, without repeats.
  pub chosen:  Vec<Configuration>,
  /// Missing configurations from `[eval] configurations`.
  pub missing: Vec<String>,
}

/// Lists workspace configurations and selects from them with [`choose`].
///
/// Outside a flake, only explicit configurations are listed, and without a
/// root there are none. A Nixpkgs checkout falls back to the base NixOS module
/// system.
///
/// # Errors
///
/// Fails if the flake query fails or its output cannot be decoded.
pub fn configurations(
  backend: &NixCli,
  workspace: &Workspace,
  configured: &[String],
  host: Option<&str>,
  user: Option<&str>,
  run: &Run,
) -> Result<Configurations, EvalError> {
  let Some(root) = &workspace.root else {
    return Ok(Configurations::default());
  };
  let WorkspaceKind::Flake(flake) = &workspace.kind else {
    let mut all = configured
      .iter()
      .map(|name| {
        Configuration {
          origin: Origin::Configured,
          name:   name.clone(),
        }
      })
      .collect::<Vec<_>>();
    if all.is_empty() {
      all.extend(nixpkgs(root));
    }
    return Ok(choose(&all, configured, host, user));
  };
  let expression = format!(
    "(({CONFIGURATIONS_NIX}) {flake} ({TARGET_NIX}).unchecked).list {}",
    json_literal(&Output::ALL)
  );
  let answer = backend.eval(&expression, &workspace.context, run)?;
  let Listed {
    mut names,
    flake_parts,
  } = decode(answer)?;
  let mut all = Output::ALL
    .into_iter()
    .flat_map(|output| {
      let names = names.remove(&output).unwrap_or_default();
      names.into_iter().map(move |name| {
        Configuration {
          origin: Origin::Flake { output },
          name,
        }
      })
    })
    .collect::<Vec<_>>();
  if flake_parts {
    all.push(Configuration {
      origin: Origin::FlakeParts,
      name:   "flake-parts".to_owned(),
    });
  }
  if all.is_empty() {
    all.extend(nixpkgs(root));
  }
  Ok(choose(&all, configured, host, user))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listed {
  names:       HashMap<Output, Vec<String>>,
  /// Whether the flake's own modules are evaluated by flake-parts.
  flake_parts: bool,
}

const EVAL_CONFIG: &str = "nixos/lib/eval-config.nix";

// Base NixOS module system (`eval-config.nix { modules = [ ]; }`) for a
// Nixpkgs checkout.
fn nixpkgs(root: &Path) -> Option<Configuration> {
  let is_checkout = [EVAL_CONFIG, "pkgs/top-level/all-packages.nix"]
    .iter()
    .all(|file| root.join(file).is_file());
  is_checkout.then(|| {
    Configuration {
      origin: Origin::Nixpkgs,
      name:   "nixos".to_owned(),
    }
  })
}

/// Selects explicit identifiers or names in the order requested, or reports
/// them as missing.
///
/// Without a request, takes the first host match, then falls back to the
/// first configuration. With a known host, Home Manager also matches
/// `user@host` and `user`.
///
/// The flake's [own modules](Origin::FlakeParts) are always added, since those
/// are separate from any host configuration.
#[must_use]
pub fn choose(
  all: &[Configuration],
  configured: &[String],
  host: Option<&str>,
  user: Option<&str>,
) -> Configurations {
  let mut found = Configurations::default();
  if configured.is_empty() {
    let matches = |configuration: &&Configuration| {
      let Some(host) = host else { return false };
      if configuration.name == host {
        return true;
      }
      let output = Output::HomeConfigurations;
      configuration.origin == Origin::Flake { output }
        && user.is_some_and(|user| {
          configuration.name == format!("{user}@{host}") || configuration.name == user
        })
    };
    let mut hosts = all
      .iter()
      .filter(|configuration| configuration.origin.is_ambient());
    let chosen = hosts.clone().find(matches).or_else(|| hosts.next());
    found.chosen.extend(chosen.cloned());
  }
  for wanted in configured {
    let configuration = all
      .iter()
      .find(|configuration| configuration.id() == *wanted)
      .or_else(|| {
        all
          .iter()
          .find(|configuration| configuration.name == *wanted)
      });
    match configuration {
      Some(configuration) if found.chosen.contains(configuration) => {},
      Some(configuration) => found.chosen.push(configuration.clone()),
      None => found.missing.push(wanted.clone()),
    }
  }
  let own = all
    .iter()
    .find(|configuration| configuration.origin == Origin::FlakeParts)
    .filter(|own| !found.chosen.contains(own));
  found.chosen.extend(own.cloned());
  found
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
  /// A [configured](Origin::Configured) name without whitespace pointing to a
  /// file imports that file as an evaluated configuration or a NixOS module.
  /// Other configured names are used directly as Nix expressions.
  #[must_use]
  pub fn new(workspace: &Workspace, configuration: Configuration) -> Self {
    let name = &configuration.name;
    let value = match &configuration.origin {
      Origin::Flake { output } => {
        format!(
          "{}.{output}.{}",
          workspace.flake().unwrap_or("null"),
          quote(name)
        )
      },
      Origin::FlakeParts => {
        format!(
          "(({CONFIGURATIONS_NIX}) {} ({TARGET_NIX}).unchecked).flakeParts",
          workspace.flake().unwrap_or("null")
        )
      },
      Origin::Nixpkgs => {
        let root = workspace.root.as_deref().unwrap_or_else(|| Path::new("/"));
        let file = quote(&root.join(EVAL_CONFIG).display().to_string());
        format!("(import {file} {{ modules = [ ]; }}) // {{ checked = false; }}")
      },
      Origin::Configured => custom(workspace.root.as_deref(), name),
      Origin::Context { file, .. } => {
        format!("({}.module {})", loader(workspace, file), quote(name))
      },
    };
    Self {
      configuration,
      instances: Vec::new(),
      expression: format!("(({TARGET_NIX}).of ({value}))"),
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

fn custom(root: Option<&Path>, name: &str) -> String {
  let file = root
    .filter(|_| !name.contains(char::is_whitespace))
    .map(|root| root.join(name))
    .filter(|file| file.is_file());
  if let Some(file) = file {
    let file = quote(&file.display().to_string());
    return format!(
      "(let file = {file}; value = import file; in if ({TARGET_NIX}).isConfiguration value then \
       value else import <nixpkgs/nixos> {{ configuration = file; }})"
    );
  }
  format!("({name})")
}

#[cfg(test)]
mod tests {
  use super::*;

  fn configuration(output: Output, name: &str) -> Configuration {
    Configuration {
      origin: Origin::Flake { output },
      name:   name.to_owned(),
    }
  }

  #[test]
  fn chooses_in_order() {
    let all = vec![
      configuration(Output::NixosConfigurations, "a"),
      configuration(Output::NixosConfigurations, "b"),
      configuration(Output::HomeConfigurations, "me@c"),
    ];
    let chosen = |configured: Option<&str>, host| {
      let configured = configured.map(str::to_owned);
      let found = choose(&all, configured.as_slice(), host, Some("me"));
      found.chosen.first().map(Configuration::id)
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
