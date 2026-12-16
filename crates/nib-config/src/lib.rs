//! Layered `nib.toml` and editor configuration.
//!
//! Project settings override user settings. Editor settings sit above or
//! below both, see [`EditorSettings`]. Tables merge by key, while arrays
//! and scalar values replace earlier values. Serde rejects unknown keys and
//! `nib-lint` validates rule selectors.
//!
//! The `schemars` feature derives the JSON schemas of both.

mod editor;

use std::{
  ffi::OsString,
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub use crate::editor::{
  ConfigurationPreference,
  EDITOR_ORIGIN,
  EditorConfiguration,
  EditorSettings,
};

pub const FILE_NAME: &str = "nib.toml";

/// Overrides XDG lookup with one user file. An empty value disables it.
pub const USER_VARIABLE: &str = "NIB_USER_CONFIG";

/// Lists candidate user files in increasing precedence without probing disk.
///
/// [`USER_VARIABLE`] overrides discovery. Otherwise search for
/// `nib/nib.toml` in absolute `XDG_CONFIG_DIRS` entries in reverse order
/// (default `/etc/xdg`), then `XDG_CONFIG_HOME` (default `~/.config`).
#[must_use]
pub fn user_files() -> Vec<PathBuf> {
  user_files_from(|name| std::env::var_os(name))
}

fn user_files_from(env: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
  if let Some(file) = env(USER_VARIABLE) {
    return if file.is_empty() {
      Vec::new()
    } else {
      vec![PathBuf::from(file)]
    };
  }
  let absolute = |name: &str| {
    env(name)
      .map(PathBuf::from)
      .filter(|path| path.is_absolute())
  };
  let dirs = env("XDG_CONFIG_DIRS").unwrap_or_else(|| "/etc/xdg".into());
  let mut files = std::env::split_paths(&dirs)
    .filter(|dir| dir.is_absolute())
    .map(|dir| dir.join("nib").join(FILE_NAME))
    .collect::<Vec<_>>();
  files.reverse();
  files.extend(
    absolute("XDG_CONFIG_HOME")
      .or_else(|| absolute("HOME").map(|home| home.join(".config")))
      .map(|dir| dir.join("nib").join(FILE_NAME)),
  );
  files
}

/// Settings from `nib.toml` or the editor.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[cfg_attr(feature = "schemars", schemars(title = "nib.toml"))]
pub struct Config {
  /// Rule selection and fixes.
  pub lint:   LintSection,
  /// The formatter for Nix files.
  pub format: FormatSection,
  /// Nix evaluation.
  pub eval:   EvalSection,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LintSection {
  /// Rules, categories or `"all"` to enable in addition to the defaults.
  pub select:       Vec<String>,
  /// Rules, categories or `"all"` to disable. Takes precedence over
  /// `select`.
  pub ignore:       Vec<String>,
  /// Allow fixes that may change evaluation results.
  pub unsafe_fixes: bool,
  /// Per-path adjustments, applied in order after `select` and `ignore`.
  pub overrides:    Vec<LintOverride>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct LintOverride {
  /// Globs relative to the project root, even in user configuration.
  pub paths:  Vec<String>,
  /// Rules, categories or `"all"` to enable for matching files.
  pub select: Vec<String>,
  /// Rules, categories or `"all"` to disable for matching files.
  pub ignore: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct FormatSection {
  /// A known formatter or an argument list. If unset, look for `nixfmt`
  /// and then `alejandra` on `PATH`.
  pub command: Option<FormatCommand>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum FormatCommand {
  Known(KnownFormatter),
  /// A command that reads stdin and writes the formatted source to stdout.
  Argv(#[cfg_attr(feature = "schemars", schemars(length(min = 1)))] Vec<String>),
}

/// A formatter nib knows how to run.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum KnownFormatter {
  Nixfmt,
  Alejandra,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EvalSection {
  /// Enable evaluation-backed features unless `NIB_EVAL=0`. Without
  /// evaluation, builtin and global names come from static data.
  pub enable:                 bool,
  /// Path or executable name used for evaluation and builtin discovery.
  pub binary:                 String,
  /// Time limit per evaluation. Defaults to 30 seconds, or 120 for heavy
  /// queries.
  pub timeout_seconds:        Option<u64>,
  /// Memory limit per evaluation in MiB. Defaults to 2048.
  pub max_memory_mb:          Option<u64>,
  /// Allow evaluation to build derivations to import their outputs.
  pub import_from_derivation: bool,
  /// The configuration to evaluate: a flake output, or a file or Nix
  /// expression outside a flake. Chosen automatically in flakes.
  pub configuration:          Option<String>,
  /// Accept the experimental `|>` and `<|` operators. If unset, ask the
  /// binary, and accept both if the answer is inconclusive.
  pub pipe_operators:         Option<bool>,
}

impl Default for EvalSection {
  fn default() -> Self {
    Self {
      enable:                 true,
      binary:                 "nix".to_owned(),
      timeout_seconds:        None,
      max_memory_mb:          None,
      import_from_derivation: false,
      configuration:          None,
      pipe_operators:         None,
    }
  }
}

/// Why a configuration could not be loaded.
#[derive(Debug, flub::Error)]
pub enum ConfigError {
  #[error("reading {path}")]
  Read {
    path:  PathBuf,
    #[source]
    cause: std::io::Error,
  },
  #[error("parsing {path}")]
  Parse {
    path:  PathBuf,
    #[source]
    cause: toml::de::Error,
  },
  #[error("invalid configuration in {path}")]
  Invalid {
    path:  PathBuf,
    #[source]
    cause: serde_json::Error,
  },
}

impl ConfigError {
  /// The file or origin the error applies to.
  #[must_use]
  pub fn path(&self) -> &Path {
    match self {
      Self::Read { path, .. } | Self::Parse { path, .. } | Self::Invalid { path, .. } => path,
    }
  }
}

/// Configuration layers merged so far, later ones overriding earlier ones
/// key by key.
#[derive(Clone, Debug, Default)]
pub struct Layers {
  table: serde_json::Map<String, serde_json::Value>,
  last:  Option<PathBuf>,
}

impl Layers {
  /// Reads the user-wide `files`, skipping those that do not exist.
  ///
  /// # Errors
  ///
  /// Returns an error when one exists but cannot be read or parsed.
  pub fn user(files: &[PathBuf]) -> Result<Self, ConfigError> {
    let mut layers = Self::default();
    for file in files {
      layers.add_file(file)?;
    }
    Ok(layers)
  }

  /// Validates and merges one configuration, using `path` in errors.
  /// On failure the existing layers stay unchanged.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Parse`] for malformed TOML, unknown keys or
  /// values that fail schema validation.
  pub fn add(&mut self, text: &str, path: &Path) -> Result<(), ConfigError> {
    let parse_error = |cause| {
      ConfigError::Parse {
        path: path.to_owned(),
        cause,
      }
    };
    // Each layer is checked on its own, so an error names the one at fault.
    // Parsing the text directly keeps line numbers in the error.
    toml::from_str::<Config>(text).map_err(parse_error)?;
    let table = toml::from_str::<toml::Table>(text).map_err(parse_error)?;
    self.push(toml_table_to_json(table), path);
    Ok(())
  }

  /// Validates and merges an inline JSON configuration, using `origin` in
  /// errors. On failure the existing layers stay unchanged.
  pub(crate) fn add_json(
    &mut self,
    map: serde_json::Map<String, serde_json::Value>,
    origin: &Path,
  ) -> Result<(), ConfigError> {
    serde_json::from_value::<Config>(serde_json::Value::Object(map.clone())).map_err(|cause| {
      ConfigError::Invalid {
        path: origin.to_owned(),
        cause,
      }
    })?;
    self.push(map, origin);
    Ok(())
  }

  fn push(&mut self, table: serde_json::Map<String, serde_json::Value>, origin: &Path) {
    merge(&mut self.table, table);
    self.last = Some(origin.to_owned());
  }

  /// The last file or origin added to these layers, if any.
  #[must_use]
  pub fn last(&self) -> Option<&Path> {
    self.last.as_deref()
  }

  /// Merges `path` if present. Returns `false` if the file is missing.
  ///
  /// # Errors
  ///
  /// Returns an error when it exists but cannot be read or parsed.
  pub fn add_file(&mut self, path: &Path) -> Result<bool, ConfigError> {
    match std::fs::read_to_string(path) {
      Ok(text) => self.add(&text, path).map(|()| true),
      Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(false),
      Err(cause) => {
        Err(ConfigError::Read {
          path: path.to_owned(),
          cause,
        })
      },
    }
  }

  /// Returns the merged configuration.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Invalid`] with the last layer's origin if the
  /// merged table fails schema validation.
  pub fn finish(self) -> Result<Config, ConfigError> {
    serde_json::from_value(serde_json::Value::Object(self.table)).map_err(|cause| {
      ConfigError::Invalid {
        path: self.last.unwrap_or_else(|| PathBuf::from(FILE_NAME)),
        cause,
      }
    })
  }
}

/// Generates a draft-07 schema with every subschema inlined, unwrapped
/// doc-comment descriptions and flattened `anyOf` unions.
#[cfg(feature = "schemars")]
pub(crate) fn schema_for<T: schemars::JsonSchema>() -> schemars::Schema {
  use schemars::transform::{RecursiveTransform, Transform};
  let mut schema = schemars::generate::SchemaSettings::draft07()
    .with(|settings| settings.inline_subschemas = true)
    .into_generator()
    .into_root_schema_for::<T>();
  RecursiveTransform(normalise_schema).transform(&mut schema);
  schema
}

#[cfg(feature = "schemars")]
fn normalise_schema(schema: &mut schemars::Schema) {
  let Some(object) = schema.as_object_mut() else {
    return;
  };
  if let Some(description) = object
    .get("description")
    .and_then(serde_json::Value::as_str)
  {
    let unwrapped = unwrap_prose(description);
    object.insert(
      "description".to_owned(),
      serde_json::Value::String(unwrapped),
    );
  }
  flatten_any_of(object);
}

#[cfg(feature = "schemars")]
fn unwrap_prose(text: &str) -> String {
  text
    .split("\n\n")
    .map(|paragraph| {
      paragraph
        .split('\n')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
    })
    .collect::<Vec<_>>()
    .join("\n\n")
}

#[cfg(feature = "schemars")]
fn flatten_any_of(object: &mut serde_json::Map<String, serde_json::Value>) {
  let Some(serde_json::Value::Array(arms)) = object.get_mut("anyOf") else {
    return;
  };
  let mut flat = Vec::with_capacity(arms.len());
  for arm in std::mem::take(arms) {
    match arm {
      serde_json::Value::Object(mut map)
        if map.get("anyOf").is_some_and(serde_json::Value::is_array)
          && map
            .keys()
            .all(|key| matches!(key.as_str(), "anyOf" | "description")) =>
      {
        if let Some(serde_json::Value::Array(inner)) = map.remove("anyOf") {
          flat.extend(inner);
        }
      },
      other => flat.push(other),
    }
  }
  *arms = flat;
}

/// Removes JSON `null` types and `null` defaults for TOML schemas, since
/// TOML has no `null` value.
#[cfg(feature = "schemars")]
fn strip_nulls(schema: &mut schemars::Schema) {
  let Some(object) = schema.as_object_mut() else {
    return;
  };
  if object
    .get("default")
    .is_some_and(serde_json::Value::is_null)
  {
    object.remove("default");
  }
  if let Some(serde_json::Value::Array(types)) = object.get_mut("type") {
    types.retain(|kind| kind.as_str() != Some("null"));
    if types.len() == 1
      && let Some(single) = types.pop()
    {
      object.insert("type".to_owned(), single);
    }
  }
  if let Some(serde_json::Value::Array(arms)) = object.get_mut("anyOf") {
    arms.retain(|arm| {
      !arm.as_object().is_some_and(|map| {
        map.len() == 1 && map.get("type").and_then(|v| v.as_str()) == Some("null")
      })
    });
  }
}

fn toml_table_to_json(table: toml::Table) -> serde_json::Map<String, serde_json::Value> {
  table
    .into_iter()
    .map(|(key, value)| (key, toml_value_to_json(value)))
    .collect()
}

fn toml_value_to_json(value: toml::Value) -> serde_json::Value {
  match value {
    toml::Value::String(value) => serde_json::Value::String(value),
    toml::Value::Integer(value) => serde_json::Value::from(value),
    toml::Value::Float(value) => serde_json::Value::from(value),
    toml::Value::Boolean(value) => serde_json::Value::Bool(value),
    toml::Value::Datetime(value) => serde_json::Value::String(value.to_string()),
    toml::Value::Array(values) => {
      serde_json::Value::Array(values.into_iter().map(toml_value_to_json).collect())
    },
    toml::Value::Table(table) => serde_json::Value::Object(toml_table_to_json(table)),
  }
}

fn merge(
  base: &mut serde_json::Map<String, serde_json::Value>,
  over: serde_json::Map<String, serde_json::Value>,
) {
  for (key, value) in over {
    match (base.get_mut(&key), value) {
      (Some(serde_json::Value::Object(base)), serde_json::Value::Object(over)) => {
        merge(base, over);
      },
      (_, value) => {
        base.insert(key, value);
      },
    }
  }
}

impl Config {
  /// The JSON schema of `nib.toml` and of inline editor configuration.
  #[cfg(feature = "schemars")]
  #[must_use]
  pub fn schema() -> serde_json::Value {
    use schemars::transform::{RecursiveTransform, Transform};
    let mut schema = schema_for::<Self>();
    RecursiveTransform(strip_nulls).transform(&mut schema);
    schema.to_value()
  }

  /// Parses one configuration in isolation, using `path` in errors.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Parse`] for malformed TOML or invalid settings.
  pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
    let mut layers = Layers::default();
    layers.add(text, path)?;
    layers.finish()
  }

  /// Reads `<dir>/nib.toml` alone, or returns the defaults when it does not
  /// exist.
  ///
  /// # Errors
  ///
  /// Returns an error when the file exists but cannot be read or parsed.
  pub fn load(dir: &Path) -> Result<Self, ConfigError> {
    let mut layers = Layers::default();
    layers.add_file(&dir.join(FILE_NAME))?;
    layers.finish()
  }

  /// Walks up from `start` to the nearest directory containing `nib.toml`.
  #[must_use]
  pub fn root(start: &Path) -> Option<PathBuf> {
    start
      .ancestors()
      .find(|dir| dir.join(FILE_NAME).is_file())
      .map(Path::to_owned)
  }

  /// Applies the nearest project configuration above or at `start` over
  /// the user files. Returns the merged configuration and the project
  /// directory, if found.
  ///
  /// # Errors
  ///
  /// Returns an error when one of the files cannot be read or parsed.
  pub fn discover(start: &Path, user: &[PathBuf]) -> Result<(Option<PathBuf>, Self), ConfigError> {
    let mut layers = Layers::user(user)?;
    let root = Self::root(start);
    if let Some(root) = &root {
      layers.add_file(&root.join(FILE_NAME))?;
    }
    Ok((root, layers.finish()?))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn layers() {
    let mut layers = Layers::default();
    let user = concat!(
      "[eval]\nbinary = \"iets\"\n",
      "[lint]\nignore = [\"unused-with\"]\nunsafe-fixes = true",
    );
    let project = "[eval]\ntimeout-seconds = 5\n[lint]\nignore = [\"style\"]";
    assert!(layers.add(user, Path::new("/home/u/nib.toml")).is_ok());
    assert!(layers.add(project, Path::new("/work/nib.toml")).is_ok());
    let config = layers.finish().ok();
    let config = config.as_ref();
    assert_eq!(config.map(|c| c.eval.binary.as_str()), Some("iets"));
    assert_eq!(config.and_then(|c| c.eval.timeout_seconds), Some(5));
    assert_eq!(
      config.map(|c| c.lint.ignore.clone()),
      Some(vec!["style".to_owned()])
    );
    assert_eq!(config.map(|c| c.lint.unsafe_fixes), Some(true));
    assert!(matches!(
      Layers::default().add("[eval]\nbinry = 1", Path::new("/u/nib.toml")),
      Err(ConfigError::Parse { path, .. }) if path == Path::new("/u/nib.toml")
    ));
  }

  #[test]
  fn user_files() {
    let files = |vars: &[(&str, &str)]| {
      user_files_from(|name| {
        vars
          .iter()
          .find(|(key, _)| *key == name)
          .map(|(_, value)| OsString::from(value))
      })
    };
    let paths = |paths: &[&str]| paths.iter().map(PathBuf::from).collect::<Vec<_>>();
    assert_eq!(
      files(&[("HOME", "/h")]),
      paths(&["/etc/xdg/nib/nib.toml", "/h/.config/nib/nib.toml"])
    );
    assert_eq!(
      files(&[
        ("HOME", "/h"),
        ("XDG_CONFIG_HOME", "/c"),
        ("XDG_CONFIG_DIRS", "/a:/b")
      ]),
      paths(&["/b/nib/nib.toml", "/a/nib/nib.toml", "/c/nib/nib.toml"])
    );
    assert_eq!(
      files(&[("HOME", "/h"), (USER_VARIABLE, "/x.toml")]),
      paths(&["/x.toml"])
    );
    assert_eq!(files(&[("HOME", "/h"), (USER_VARIABLE, "")]), paths(&[]));
  }
}
