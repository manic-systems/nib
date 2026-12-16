//! Settings an editor sends to the language server.
//!
//! As in ruff, `configuration` names a file or holds inline settings with
//! the keys of `nib.toml`, and `configurationPreference` decides whether
//! they override the user and project files.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Config, ConfigError, Layers};

/// The origin named in errors about inline editor configuration.
pub const EDITOR_ORIGIN: &str = "editor settings";

/// How editor configuration combines with `nib.toml` files.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase")]
pub enum ConfigurationPreference {
  /// Editor configuration overrides `nib.toml` files.
  #[default]
  EditorFirst,
  /// `nib.toml` files override editor configuration.
  FilesystemFirst,
  /// Ignore `nib.toml` files and use only editor configuration.
  EditorOnly,
}

/// A configuration file or inline settings.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum EditorConfiguration {
  /// The path of a file in the format of `nib.toml`. A leading `~/`
  /// expands to the home directory; relative paths resolve against the
  /// workspace folder.
  Path(PathBuf),
  /// Settings with the keys of `nib.toml`.
  Inline(
    #[cfg_attr(feature = "schemars", schemars(with = "crate::Config"))]
    serde_json::Map<String, Value>,
  ),
}

/// The settings an editor keeps under `nib`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(title = "nib editor settings"))]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct EditorSettings {
  /// A configuration file, or inline settings with the keys of `nib.toml`.
  pub configuration:            Option<EditorConfiguration>,
  /// How `configuration` combines with `nib.toml` files.
  pub configuration_preference: ConfigurationPreference,
}

impl EditorSettings {
  /// The JSON schema of the editor settings.
  #[cfg(feature = "schemars")]
  #[must_use]
  pub fn schema() -> Value {
    crate::schema_for::<Self>().to_value()
  }

  /// Reads and validates settings from `initializationOptions` or
  /// `workspace/didChangeConfiguration`. They may be wrapped in an object
  /// under `nib`. `null` means the defaults.
  ///
  /// # Errors
  ///
  /// Returns an error for unknown keys or values of the wrong type,
  /// including inside inline configuration.
  pub fn from_value(value: Value) -> Result<Self, serde_json::Error> {
    let value = match value {
      Value::Object(mut map) => map.remove("nib").unwrap_or_else(|| Value::Object(map)),
      value => value,
    };
    if value.is_null() {
      return Ok(Self::default());
    }
    let mut settings = serde_json::from_value::<Self>(value)?;
    match &settings.configuration {
      Some(EditorConfiguration::Path(path)) if path.as_os_str().is_empty() => {
        settings.configuration = None;
      },
      Some(EditorConfiguration::Inline(map)) => {
        serde_json::from_value::<Config>(Value::Object(map.clone()))?;
      },
      _ => {},
    }
    Ok(settings)
  }

  /// The configuration file the settings name, with `~/` expanded,
  /// relative paths resolved against `base`, and `.`/`..` normalised.
  #[must_use]
  pub fn file(&self, base: Option<&Path>) -> Option<PathBuf> {
    match &self.configuration {
      Some(EditorConfiguration::Path(path)) => Some(resolve_path(path, base)),
      _ => None,
    }
  }

  /// Merges the user `files`, the `project` file if any and the editor
  /// configuration in the order the preference asks for. Relative paths
  /// in `configuration` resolve against `base`.
  ///
  /// # Errors
  ///
  /// Returns an error when a file or the inline settings cannot be read
  /// or parsed, or when the configured file does not exist.
  pub fn layers(
    &self,
    user: &[PathBuf],
    project: Option<&Path>,
    base: Option<&Path>,
  ) -> Result<Layers, ConfigError> {
    let mut layers = Layers::default();
    let files = |layers: &mut Layers| -> Result<(), ConfigError> {
      for file in user.iter().map(PathBuf::as_path).chain(project) {
        layers.add_file(file)?;
      }
      Ok(())
    };
    match self.configuration_preference {
      ConfigurationPreference::EditorFirst => {
        files(&mut layers)?;
        self.add_to(&mut layers, base)?;
      },
      ConfigurationPreference::FilesystemFirst => {
        self.add_to(&mut layers, base)?;
        files(&mut layers)?;
      },
      ConfigurationPreference::EditorOnly => self.add_to(&mut layers, base)?,
    }
    Ok(layers)
  }

  fn add_to(&self, layers: &mut Layers, base: Option<&Path>) -> Result<(), ConfigError> {
    match &self.configuration {
      None => Ok(()),
      Some(EditorConfiguration::Path(path)) => {
        let path = resolve_path(path, base);
        let text = std::fs::read_to_string(&path).map_err(|cause| {
          ConfigError::Read {
            path: path.clone(),
            cause,
          }
        })?;
        layers.add(&text, &path)
      },
      Some(EditorConfiguration::Inline(map)) => {
        layers.add_json(map.clone(), Path::new(EDITOR_ORIGIN))
      },
    }
  }
}

fn resolve_path(path: &Path, base: Option<&Path>) -> PathBuf {
  let expanded = expand_home(path);
  let joined = if expanded.is_relative()
    && let Some(base) = base
  {
    base.join(expanded)
  } else {
    expanded
  };
  normalise(&joined)
}

fn expand_home(path: &Path) -> PathBuf {
  let home = std::env::var_os("HOME")
    .map(PathBuf::from)
    .filter(|home| home.is_absolute());
  match (path.strip_prefix("~"), home) {
    (Ok(rest), Some(home)) => home.join(rest),
    _ => path.to_owned(),
  }
}

fn normalise(path: &Path) -> PathBuf {
  let mut out = PathBuf::new();
  for component in path.components() {
    match component {
      Component::CurDir => {},
      Component::ParentDir => {
        match out.components().next_back() {
          Some(Component::Normal(_)) => {
            out.pop();
          },
          Some(Component::RootDir | Component::Prefix(_)) => {},
          None | Some(Component::CurDir | Component::ParentDir) => {
            out.push(component);
          },
        }
      },
      component => out.push(component),
    }
  }
  if out.as_os_str().is_empty() {
    PathBuf::from(".")
  } else {
    out
  }
}
