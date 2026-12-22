//! Settings an editor sends to the language server.
//!
//! `configuration` names a file or holds inline settings with the keys of
//! `nib.toml`, and `configurationPreference` decides whether they override
//! the user and project files.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{Config, ConfigError, Layer, Layers, Origin};

/// How editor configuration combines with `nib.toml` files.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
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

/// A configuration file or validated inline settings.
#[derive(Clone, Debug, PartialEq)]
pub enum EditorConfiguration {
  Path(PathBuf),
  Inline(toml::Table),
}

/// The settings an editor keeps under `nib`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct EditorSettings {
  /// A configuration file, or inline settings with the keys of `nib.toml`.
  pub configuration:            Option<EditorConfiguration>,
  /// How `configuration` combines with `nib.toml` files.
  pub configuration_preference: ConfigurationPreference,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
struct RawEditorSettings {
  configuration:            Option<RawEditorConfiguration>,
  configuration_preference: ConfigurationPreference,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawEditorConfiguration {
  Path(PathBuf),
  Inline(Map<String, Value>),
}

impl EditorSettings {
  /// Reads and validates settings from `initializationOptions` or
  /// `workspace/didChangeConfiguration`. They may be wrapped in an object
  /// under `nib`.
  ///
  /// Returns `Ok(None)` when the payload is absent (`null`, `{}`, or a `nib`
  /// wrapper holding `null` or `{}`).
  ///
  /// # Errors
  ///
  /// Returns an error for unknown keys or values of the wrong type,
  /// including inside inline configuration.
  pub fn from_value(value: Value) -> Result<Option<Self>, serde_json::Error> {
    let value = match value {
      Value::Object(mut map) => map.remove("nib").unwrap_or_else(|| Value::Object(map)),
      value => value,
    };
    if value.is_null() || value.as_object().is_some_and(Map::is_empty) {
      return Ok(None);
    }
    let raw = serde_json::from_value::<RawEditorSettings>(value)?;
    let configuration = match raw.configuration {
      None => None,
      Some(RawEditorConfiguration::Path(path)) if path.as_os_str().is_empty() => None,
      Some(RawEditorConfiguration::Path(path)) => Some(EditorConfiguration::Path(path)),
      Some(RawEditorConfiguration::Inline(mut map)) => {
        serde_json::from_value::<Config>(Value::Object(map.clone()))?;
        strip_null_fields(&mut map);
        let table = serde_json::from_value::<toml::Table>(Value::Object(map))?;
        Some(EditorConfiguration::Inline(table))
      },
    };
    Ok(Some(Self {
      configuration,
      configuration_preference: raw.configuration_preference,
    }))
  }

  /// The raw configuration file path named in the settings, if any.
  #[must_use]
  pub fn path(&self) -> Option<&Path> {
    match &self.configuration {
      Some(EditorConfiguration::Path(path)) => Some(path),
      _ => None,
    }
  }

  /// Collects the user `files`, the `project` file if any and the editor
  /// configuration in the order the preference asks for. `resolve` turns a
  /// configured path into an absolute filesystem path.
  ///
  /// # Errors
  ///
  /// Returns an error when a file cannot be read or parsed, or when the
  /// configured file does not exist.
  pub fn layers(
    &self,
    user: &[PathBuf],
    project: Option<&Path>,
    resolve: impl FnOnce(&Path) -> PathBuf,
  ) -> Result<Layers, ConfigError> {
    let mut layers = Layers::default();
    let files = |layers: &mut Layers| -> Result<(), ConfigError> {
      for file in user {
        layers.add_file(file, Layer::User)?;
      }
      if let Some(project) = project {
        layers.add_file(project, Layer::Project)?;
      }
      Ok(())
    };
    match self.configuration_preference {
      ConfigurationPreference::EditorFirst => {
        files(&mut layers)?;
        self.add_to(&mut layers, resolve)?;
      },
      ConfigurationPreference::FilesystemFirst => {
        self.add_to(&mut layers, resolve)?;
        files(&mut layers)?;
      },
      ConfigurationPreference::EditorOnly => self.add_to(&mut layers, resolve)?,
    }
    Ok(layers)
  }

  fn add_to(
    &self,
    layers: &mut Layers,
    resolve: impl FnOnce(&Path) -> PathBuf,
  ) -> Result<(), ConfigError> {
    match &self.configuration {
      None => Ok(()),
      Some(EditorConfiguration::Path(path)) => {
        layers.add_required_file(&resolve(path), Layer::User)
      },
      Some(EditorConfiguration::Inline(table)) => {
        layers.add_table(table.clone(), Origin::Editor);
        Ok(())
      },
    }
  }
}

/// Drops JSON `null` fields from objects after schema validation so the
/// object converts cleanly into a TOML table (which has no `null`).
fn strip_null_fields(map: &mut Map<String, Value>) {
  map.retain(|_, value| !value.is_null());
  for value in map.values_mut() {
    if let Value::Object(nested) = value {
      strip_null_fields(nested);
    }
  }
}
