//! Layered configuration and where its files are.
//!
//! A project is the nearest directory with a `.nib.toml` or a `.nib/`
//! directory, the latter holding `context.nix`. Its settings are in
//! `.nib.toml` or `.nib/config.toml`. `~/.config/nib` holds the user's
//! settings and evaluation context.
//!
//! Project settings override user settings. Editor settings sit above or
//! below both, see [`EditorSettings`]. Tables merge by key, while arrays
//! and scalar values replace earlier values. Serde rejects unknown keys and
//! `nib-lint` validates rule selectors. A checked out project is not
//! trusted to choose which programs run or how much time and memory
//! evaluation may use ([`Layer`]).
//!
//! The `schemars` feature derives the JSON schema of `.nib.toml` and
//! `nib.toml`.

mod editor;

use std::{
  ffi::OsString,
  fmt,
  path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

pub use crate::editor::{ConfigurationPreference, EditorConfiguration, EditorSettings};

/// The settings file of the user's directory.
pub const FILE_NAME: &str = "nib.toml";

/// The settings file of a project.
pub const PROJECT_FILE: &str = ".nib.toml";

/// The settings file of a project that keeps it in [`PROJECT_DIR`] instead of
/// using a [`PROJECT_FILE`].
pub const NESTED_PROJECT_FILE: &str = ".nib/config.toml";

/// The directory with a project's evaluation context and optional settings.
pub const PROJECT_DIR: &str = ".nib";

/// The evaluation context, in [`PROJECT_DIR`] or the user's directory.
pub const CONTEXT_NAME: &str = "context.nix";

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

/// Whether `path` is named like a project's settings file.
#[must_use]
pub fn is_project_file(path: &Path) -> bool {
  path.ends_with(PROJECT_FILE) || path.ends_with(NESTED_PROJECT_FILE)
}

/// Whether `path` is a project's `context.nix`.
#[must_use]
pub fn is_context(path: &Path) -> bool {
  path.file_name().is_some_and(|name| name == CONTEXT_NAME)
    && path
      .parent()
      .and_then(Path::file_name)
      .is_some_and(|name| name == PROJECT_DIR)
}

/// The `context.nix` files evaluated for a project.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Contexts {
  /// The project's root, or the directory standing in for one. Relative names
  /// in every configuration file are relative to it. `None` without any
  /// directory, where only the user's files apply.
  pub root: Option<PathBuf>,
  files:    Vec<(Layer, PathBuf)>,
}

impl Contexts {
  /// Returns the files for the project at `root`, and those beside the user's
  /// settings files `user`.
  #[must_use]
  pub fn of_project(root: PathBuf, user: &[PathBuf]) -> Self {
    let project = root.join(PROJECT_DIR).join(CONTEXT_NAME);
    let mut contexts = Self::outside_project(Some(root), user);
    contexts.files.push((Layer::Project, project));
    contexts
  }

  /// Returns only the files beside the user's settings files `user`, for a
  /// directory without a project or for none at all.
  #[must_use]
  pub fn outside_project(root: Option<PathBuf>, user: &[PathBuf]) -> Self {
    let files = user
      .iter()
      .map(|file| (Layer::User, file.with_file_name(CONTEXT_NAME)))
      .collect();
    Self { root, files }
  }

  /// Returns the files in increasing precedence. They need not exist.
  pub fn files(&self) -> impl Iterator<Item = (Layer, &Path)> {
    self
      .files
      .iter()
      .map(|(layer, file)| (*layer, file.as_path()))
  }
}

/// Settings read from `nib.toml` or the editor.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
#[cfg_attr(
  feature = "schemars",
  schemars(
    title = "nib.toml",
    extend("$id" = "https://raw.githubusercontent.com/manic-systems/nib/main/nib.schema.json")
  )
)]
pub struct Config {
  /// Rule selection and fixes.
  pub lint:   LintSection,
  /// The formatter for Nix files.
  pub format: FormatSection,
  /// Nix evaluation.
  pub eval:   EvalSection,
  /// Inlay hints in the editor.
  pub hints:  HintsSection,
}

/// Rule selection for `nib check` and the editor.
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

/// Rule selection for files matching `paths`.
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

/// The formatter used by the editor.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct FormatSection {
  /// A known formatter or an argument list. If unset, look for `nixfmt`
  /// and then `alejandra` on `PATH`.
  pub command: Option<FormatCommand>,
}

/// A known formatter's name, or a command as an argument list.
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

/// Nix evaluation for completion, hover and diagnostics.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct EvalSection {
  /// Path or executable name used for evaluation and builtin discovery.
  pub binary:                 String,
  /// Time limit per evaluation. Defaults to 30 seconds, or 120 for heavy
  /// queries.
  pub timeout_seconds:        Option<u64>,
  /// Memory limit per evaluation in MiB. Defaults to 2048.
  #[cfg_attr(feature = "schemars", schemars(extend("default" = 2048)))]
  pub max_memory_mb:          Option<u64>,
  /// Allow evaluation to build derivations to import their outputs.
  pub import_from_derivation: bool,
  /// The configurations to evaluate.
  /// These can be one of:
  /// - flake outputs
  /// - files         |-v
  /// - Nix expressions | outside a flake.
  ///
  /// The first configuration is used as the
  /// fallback for files not imported by any configuration. Chosen
  /// automatically when empty.
  pub configurations:         Vec<String>,
  /// Accept the experimental `|>` and `<|` operators. If unset, ask the
  /// binary, and accept both if the answer is inconclusive.
  pub pipe_operators:         Option<bool>,
}

impl Default for EvalSection {
  fn default() -> Self {
    Self {
      binary:                 "nix".to_owned(),
      timeout_seconds:        None,
      max_memory_mb:          None,
      import_from_derivation: false,
      configurations:         Vec::new(),
      pipe_operators:         None,
    }
  }
}

/// Inlay hints shown in the editor.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct HintsSection {
  /// Show each package's evaluated version after its name.
  pub package_versions:        bool,
  /// Show the name of a multi-line binding after its closing `;`.
  pub binding_names:           bool,
  /// The number of lines a binding must span to show its name.
  pub binding_names_min_lines: u32,
}

impl Default for HintsSection {
  fn default() -> Self {
    Self {
      package_versions:        true,
      binding_names:           true,
      binding_names_min_lines: 25,
    }
  }
}

/// Where a configuration layer came from.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Origin {
  File(PathBuf),
  Editor,
}

impl fmt::Display for Origin {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::File(path) => path.display().fmt(f),
      Self::Editor => f.write_str("editor settings"),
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
  #[error("parsing {origin}")]
  Parse {
    origin: Origin,
    #[source]
    cause:  toml::de::Error,
  },
  #[error("{path}: `{key}` is only allowed in the user configuration")]
  Untrusted { path: PathBuf, key: String },
  /// A project has both a [`PROJECT_FILE`] and a [`NESTED_PROJECT_FILE`].
  #[error("{path} and {other} both exist, remove one of them")]
  Ambiguous { path: PathBuf, other: PathBuf },
}

impl ConfigError {
  /// The file or editor origin the error applies to.
  #[must_use]
  pub fn origin(&self) -> Origin {
    match self {
      Self::Read { path, .. } | Self::Untrusted { path, .. } | Self::Ambiguous { path, .. } => {
        Origin::File(path.clone())
      },
      Self::Parse { origin, .. } => origin.clone(),
    }
  }
}

/// Who wrote a configuration file.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layer {
  /// The user or the system administrator.
  User,
  /// The project, whose authors the user need not trust. It cannot set
  /// [`USER_KEYS`].
  Project,
}

/// Tables and keys that run a program, allow builds or limit evaluation.
const USER_KEYS: &[(&str, &str)] = &[
  ("eval", "binary"),
  ("eval", "import-from-derivation"),
  ("eval", "max-memory-mb"),
  ("eval", "timeout-seconds"),
  ("format", "command"),
];

/// Configuration layers collected so far, later ones overriding earlier ones
/// key by key when folded in [`Self::finish`].
#[derive(Clone, Debug, Default)]
pub struct Layers {
  entries: Vec<(Origin, toml::Table)>,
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
      layers.add_file(file, Layer::User)?;
    }
    Ok(layers)
  }

  /// Validates and records one TOML configuration, using `path` in errors.
  /// On failure the existing layers stay unchanged.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Parse`] for malformed TOML, unknown keys or
  /// values that fail schema validation, and [`ConfigError::Untrusted`] for
  /// a project that sets a key reserved for the user.
  pub fn add(&mut self, text: &str, path: &Path, layer: Layer) -> Result<(), ConfigError> {
    let parse_error = |cause| {
      ConfigError::Parse {
        origin: Origin::File(path.to_owned()),
        cause,
      }
    };
    // Each layer is checked on its own, so an error names the one at fault.
    // Parsing the text directly keeps line numbers in the error.
    toml::from_str::<Config>(text).map_err(parse_error)?;
    let table = toml::from_str::<toml::Table>(text).map_err(parse_error)?;
    if layer == Layer::Project
      && let Some((section, key)) = USER_KEYS
        .iter()
        .find(|(section, key)| table.get(*section).is_some_and(|t| t.get(*key).is_some()))
    {
      return Err(ConfigError::Untrusted {
        path: path.to_owned(),
        key:  format!("[{section}] {key}"),
      });
    }
    self.entries.push((Origin::File(path.to_owned()), table));
    Ok(())
  }

  pub(crate) fn add_table(&mut self, table: toml::Table, origin: Origin) {
    self.entries.push((origin, table));
  }

  /// Merges `path` if present. Returns `false` if the file is missing.
  ///
  /// # Errors
  ///
  /// Returns an error when it exists but cannot be read or [added](Self::add).
  pub fn add_file(&mut self, path: &Path, layer: Layer) -> Result<bool, ConfigError> {
    match std::fs::read_to_string(path) {
      Ok(text) => self.add(&text, path, layer).map(|()| true),
      Err(cause) if cause.kind() == std::io::ErrorKind::NotFound => Ok(false),
      Err(cause) => {
        Err(ConfigError::Read {
          path: path.to_owned(),
          cause,
        })
      },
    }
  }

  /// Reads and merges `path`, failing if it does not exist.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Read`] if the file cannot be read, or
  /// [`ConfigError::Parse`] / [`ConfigError::Untrusted`] if it is invalid.
  pub fn add_required_file(&mut self, path: &Path, layer: Layer) -> Result<(), ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|cause| {
      ConfigError::Read {
        path: path.to_owned(),
        cause,
      }
    })?;
    self.add(&text, path, layer)
  }

  /// Merges the settings of the project at `root`, if it has any.
  ///
  /// # Errors
  ///
  /// Returns an error when the file is [ambiguous](Config::file), or exists
  /// but cannot be read or [added](Self::add).
  pub fn add_project(&mut self, root: &Path) -> Result<(), ConfigError> {
    if let Some(file) = Config::file(root)? {
      self.add_file(&file, Layer::Project)?;
    }
    Ok(())
  }

  /// The last origin added to these layers, if any.
  #[must_use]
  pub fn last(&self) -> Option<&Origin> {
    self.entries.last().map(|(origin, _)| origin)
  }

  /// Returns the last origin whose layer alone satisfies `predicate`.
  #[must_use]
  pub fn find_origin(&self, predicate: impl Fn(&Config) -> bool) -> Option<&Origin> {
    self.entries.iter().rev().find_map(|(origin, table)| {
      table
        .clone()
        .try_into::<Config>()
        .ok()
        .filter(&predicate)
        .map(|_| origin)
    })
  }

  /// Returns the merged configuration.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Parse`] with the last layer's origin if the
  /// merged table fails schema validation.
  pub fn finish(&self) -> Result<Config, ConfigError> {
    let mut merged = toml::Table::new();
    for (_, table) in &self.entries {
      merge(&mut merged, table.clone());
    }
    merged.try_into().map_err(|cause| {
      ConfigError::Parse {
        origin: self
          .last()
          .cloned()
          .unwrap_or_else(|| Origin::File(PathBuf::from(FILE_NAME))),
        cause,
      }
    })
  }
}

fn merge(base: &mut toml::Table, over: toml::Table) {
  for (key, value) in over {
    match (base.get_mut(&key), value) {
      (Some(toml::Value::Table(base)), toml::Value::Table(over)) => {
        merge(base, over);
      },
      (_, value) => {
        base.insert(key, value);
      },
    }
  }
}

impl Config {
  /// Parses one configuration in isolation, using `path` in errors.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Parse`] for malformed TOML or invalid settings.
  pub fn parse(text: &str, path: &Path) -> Result<Self, ConfigError> {
    let mut layers = Layers::default();
    layers.add(text, path, Layer::User)?;
    layers.finish()
  }

  /// Reads the settings of the project at `dir` alone, or returns the
  /// defaults when it has none.
  ///
  /// # Errors
  ///
  /// Returns an error when the file is [ambiguous](Self::file), or exists but
  /// cannot be read or [added](Layers::add).
  pub fn load(dir: &Path) -> Result<Self, ConfigError> {
    let mut layers = Layers::default();
    layers.add_project(dir)?;
    layers.finish()
  }

  /// Returns the settings file of the project at `root`, if it has one.
  ///
  /// # Errors
  ///
  /// Returns [`ConfigError::Ambiguous`] when it has both a [`PROJECT_FILE`]
  /// and a [`NESTED_PROJECT_FILE`].
  pub fn file(root: &Path) -> Result<Option<PathBuf>, ConfigError> {
    let path = root.join(PROJECT_FILE);
    let other = root.join(NESTED_PROJECT_FILE);
    match (path.is_file(), other.is_file()) {
      (true, true) => Err(ConfigError::Ambiguous { path, other }),
      (true, false) => Ok(Some(path)),
      (false, true) => Ok(Some(other)),
      (false, false) => Ok(None),
    }
  }

  /// Walks up from `start` to the nearest directory with a [`PROJECT_FILE`]
  /// or [`PROJECT_DIR`].
  #[must_use]
  pub fn root(start: &Path) -> Option<PathBuf> {
    start
      .ancestors()
      .find(|dir| dir.join(PROJECT_FILE).is_file() || dir.join(PROJECT_DIR).is_dir())
      .map(Path::to_owned)
  }

  /// Returns the root of the project whose settings are in `file`.
  #[must_use]
  pub fn root_of(file: &Path) -> Option<&Path> {
    let dir = file.parent()?;
    if file.ends_with(NESTED_PROJECT_FILE) {
      dir.parent()
    } else {
      Some(dir)
    }
  }

  /// Applies the nearest project configuration above or at `start` over
  /// the user files. Returns the merged configuration and the project
  /// directory, if found.
  ///
  /// # Errors
  ///
  /// Returns an error when one of the files cannot be read or parsed, or the
  /// project's file is [ambiguous](Self::file).
  pub fn discover(start: &Path, user: &[PathBuf]) -> Result<(Option<PathBuf>, Self), ConfigError> {
    let mut layers = Layers::user(user)?;
    let root = Self::root(start);
    if let Some(root) = &root {
      layers.add_project(root)?;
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
    let user = r#"
      [eval]
      binary = "iets"
      timeout-seconds = 5

      [lint]
      ignore = ["unused-with"]
      unsafe-fixes = true
    "#;
    let project = r#"
      [eval]
      pipe-operators = true

      [lint]
      ignore = ["style"]
    "#;
    assert!(
      layers
        .add(user, Path::new("/home/u/nib.toml"), Layer::User)
        .is_ok()
    );
    assert!(
      layers
        .add(project, Path::new("/work/.nib.toml"), Layer::Project)
        .is_ok()
    );
    let config = layers.finish().ok();
    let config = config.as_ref();
    assert_eq!(config.map(|c| c.eval.binary.as_str()), Some("iets"));
    assert_eq!(config.and_then(|c| c.eval.timeout_seconds), Some(5));
    assert_eq!(config.and_then(|c| c.eval.pipe_operators), Some(true));
    assert_eq!(
      config.map(|c| c.lint.ignore.clone()),
      Some(vec!["style".to_owned()])
    );
    assert_eq!(config.map(|c| c.lint.unsafe_fixes), Some(true));
    assert!(matches!(
      Layers::default().add("[eval]\nbinry = 1", Path::new("/u/nib.toml"), Layer::User),
      Err(ConfigError::Parse { origin, .. }) if origin == Origin::File(PathBuf::from("/u/nib.toml"))
    ));
  }

  #[test]
  fn project_cannot_set_limits() {
    for key in ["max-memory-mb", "timeout-seconds"] {
      let text = format!("[eval]\n{key} = 5");
      let add = |layer| Layers::default().add(&text, Path::new("/work/.nib.toml"), layer);
      assert!(add(Layer::User).is_ok());
      assert!(matches!(
        add(Layer::Project),
        Err(ConfigError::Untrusted { key: rejected, .. }) if rejected == format!("[eval] {key}")
      ));
    }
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
