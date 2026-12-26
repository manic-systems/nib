use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_config::{
  self as config,
  Config,
  ConfigurationPreference,
  Contexts,
  EditorSettings,
  EvalSection,
  FormatSection,
  HintsSection,
  Layer,
  Origin,
};
use nib_lint::LintConfig;

#[derive(Clone, Debug, Default)]
pub(crate) struct DocumentConfig {
  /// The root of the project holding the document, or the workspace folder
  /// when there is none.
  pub root:   Option<PathBuf>,
  pub lint:   LintConfig,
  pub format: FormatSection,
  pub hints:  HintsSection,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Broken {
  pub origin:  Origin,
  pub message: String,
}

/// Cache configuration by directory. Project settings override user files,
/// and editor settings come above or below both as they ask.
#[derive(Debug, Default)]
pub(crate) struct Configs {
  folders:  Vec<PathBuf>,
  user:     Vec<PathBuf>,
  editor:   EditorSettings,
  only:     Option<Vec<String>>,
  // Keyed by the directory a document lives in, so siblings share one
  // lookup.
  cache:    HashMap<PathBuf, Arc<DocumentConfig>>,
  reported: HashMap<Origin, String>,
}

impl Configs {
  #[must_use]
  pub(crate) fn new(folders: Vec<PathBuf>, user: Vec<PathBuf>, only: Option<Vec<String>>) -> Self {
    Self {
      folders,
      user,
      only,
      ..Self::default()
    }
  }

  /// Changing roots invalidates the search bounds for every document.
  pub(crate) fn set_folders(&mut self, folders: Vec<PathBuf>) {
    self.folders = folders;
    self.cache.clear();
  }

  #[must_use]
  pub(crate) fn folders(&self) -> &[PathBuf] {
    &self.folders
  }

  /// Replaces the editor settings. Returns whether they changed.
  pub(crate) fn set_editor(&mut self, editor: EditorSettings) -> bool {
    if self.editor == editor {
      return false;
    }
    self.editor = editor;
    self.cache.clear();
    self.reported.clear();
    true
  }

  /// The files of [`Self::settings_files`], the user's context files and those
  /// of projects around a workspace folder.
  #[must_use]
  pub(crate) fn outside_files(&self) -> Vec<PathBuf> {
    let mut files = self.settings_files();
    for contexts in self.contexts() {
      for (layer, file) in contexts.files() {
        let is_watched =
          layer == Layer::Project && self.folders.iter().any(|folder| file.starts_with(folder));
        if !is_watched && !files.iter().any(|known| known == file) {
          files.push(file.to_owned());
        }
      }
    }
    files
  }

  /// The user-wide settings files + any file named in the editor settings.
  #[must_use]
  pub(crate) fn settings_files(&self) -> Vec<PathBuf> {
    let mut files = self.user.clone();
    let Some(path) = self.editor.path() else {
      return files;
    };
    let mut push = |resolved: PathBuf| {
      if !files.contains(&resolved) {
        files.push(resolved);
      }
    };
    if self.folders.is_empty() {
      push(resolve_path(path, None));
    } else {
      for folder in &self.folders {
        push(resolve_path(path, Some(folder)));
      }
    }
    files
  }

  fn layers(
    &self,
    project: Option<&Path>,
    base: Option<&Path>,
  ) -> Result<(Config, config::Layers), config::ConfigError> {
    let file = project.map(Config::file).transpose()?.flatten();
    let layers = self
      .editor
      .layers(&self.user, file.as_deref(), |path| resolve_path(path, base))?;
    let config = layers.finish()?;
    Ok((config, layers))
  }

  /// Returns the `context.nix` files for each project in the workspace,
  /// deduplicating folders that share a project root. Folders outside a project
  /// use their own root, and with no folders open only user context files
  /// apply.
  ///
  /// `--only` ignores all context files.
  #[must_use]
  pub(crate) fn contexts(&self) -> Vec<Contexts> {
    if self.only.is_some() {
      return self
        .folders
        .iter()
        .map(|folder| Contexts::outside_project(Some(folder.clone()), &[]))
        .collect();
    }
    if self.folders.is_empty() {
      return vec![Contexts::outside_project(None, &self.user)];
    }
    let mut found = Vec::new();
    for folder in &self.folders {
      let contexts = self.project_root(Some(folder)).map_or_else(
        || Contexts::outside_project(Some(folder.clone()), &self.user),
        |root| Contexts::of_project(root, &self.user),
      );
      if !found.contains(&contexts) {
        found.push(contexts);
      }
    }
    found
  }

  /// Returns the `[eval]` table of the first workspace folder's
  /// configuration combined with user and editor settings.
  ///
  /// All folders share one set of builtins. If the configuration is
  /// invalid, [`Self::resolve`] or [`Self::check_workspace`] reports it
  /// and this method uses the defaults.
  #[must_use]
  pub(crate) fn eval_section(&self) -> EvalSection {
    let base = self.folders.first().map(PathBuf::as_path);
    let project = self.project_root(base);
    self
      .layers(project.as_deref(), base)
      .map_or_else(|_| EvalSection::default(), |(config, _)| config.eval)
  }

  pub(crate) fn reload(&mut self) {
    self.cache.clear();
  }

  /// Checks the workspace configuration when no document is open, returning
  /// any newly broken configuration to report.
  pub(crate) fn check_workspace(&mut self) -> Option<Broken> {
    let dir = self.folders.first().cloned();
    self.load_and_record(dir.as_deref()).1
  }

  /// Returns the configuration for a document at `path`, or the defaults
  /// for documents without one, and a newly broken configuration to report.
  ///
  /// Report a configuration error again only if its message changes.
  pub(crate) fn resolve(&mut self, path: Option<&Path>) -> (Arc<DocumentConfig>, Option<Broken>) {
    let Some(dir) = path.and_then(Path::parent) else {
      let (resolved, broken) = self.load_and_record(None);
      return (Arc::new(resolved), broken);
    };
    if let Some(cached) = self.cache.get(dir) {
      return (Arc::clone(cached), None);
    }
    let (resolved, broken) = self.load_and_record(Some(dir));
    let resolved = Arc::new(resolved);
    self.cache.insert(dir.to_owned(), Arc::clone(&resolved));
    (resolved, broken)
  }

  fn load_and_record(&mut self, dir: Option<&Path>) -> (DocumentConfig, Option<Broken>) {
    let (resolved, broken) = self.load(dir);
    let broken = self.record(resolved.root.as_deref(), broken);
    (resolved, broken)
  }

  fn record(&mut self, root: Option<&Path>, broken: Option<Broken>) -> Option<Broken> {
    if broken.is_none() {
      // A repaired file is reported again if it breaks again.
      if let Some(root) = root {
        self.reported.retain(
          |origin, _| !matches!(origin, Origin::File(file) if Config::root_of(file) == Some(root)),
        );
      }
      for file in self.settings_files() {
        self.reported.remove(&Origin::File(file));
      }
      self.reported.remove(&Origin::Editor);
    }
    broken.filter(|broken| {
      let previous = self
        .reported
        .insert(broken.origin.clone(), broken.message.clone());
      previous.as_ref() != Some(&broken.message)
    })
  }

  fn project_root(&self, dir: Option<&Path>) -> Option<PathBuf> {
    if self.editor.configuration_preference == ConfigurationPreference::EditorOnly {
      return None;
    }
    dir.and_then(Config::root)
  }

  fn load(&self, dir: Option<&Path>) -> (DocumentConfig, Option<Broken>) {
    let folder = dir.and_then(|dir| innermost(&self.folders, |folder| Some(folder), dir).cloned());
    let base = folder
      .as_deref()
      .or_else(|| self.folders.first().map(PathBuf::as_path));
    let project = self.project_root(dir);
    let loaded = self.layers(project.as_deref(), base);
    let root = project.or(folder);
    let (config, layers, mut broken) = match loaded {
      Ok((config, layers)) => (config, Some(layers), None),
      Err(error) => {
        let origin = error.origin();
        let message = nib_eval::error_chain(&error);
        (Config::default(), None, Some(Broken { origin, message }))
      },
    };
    let lint = self.only.as_ref().map_or_else(
      || LintConfig::new(&config, root.clone()),
      |selectors| {
        let selectors = selectors.iter().map(String::as_str).collect::<Vec<_>>();
        LintConfig::only(&selectors)
      },
    );
    let lint = match lint {
      Ok(lint) => lint.with_root(root.clone()),
      Err(error) => {
        let origin = layers
          .as_ref()
          .and_then(|layers| {
            layers
              .find_origin(|layer| LintConfig::new(layer, None).is_err())
              .or_else(|| layers.last())
              .cloned()
          })
          .unwrap_or_else(|| {
            Origin::File(
              root
                .as_deref()
                .and_then(|root| Config::file(root).ok().flatten())
                .unwrap_or_else(|| PathBuf::from(config::PROJECT_FILE)),
            )
          });
        broken.get_or_insert_with(|| {
          let message = format!("{origin}: {}", nib_eval::error_chain(&error));
          Broken { origin, message }
        });
        LintConfig::default().with_root(root.clone())
      },
    };
    let resolved = DocumentConfig {
      root,
      lint,
      format: config.format,
      hints: config.hints,
    };
    (resolved, broken)
  }
}

fn resolve_path(path: &Path, base: Option<&Path>) -> PathBuf {
  let expanded = expand_home(path);
  let joined = match base {
    Some(base) => base.join(expanded),
    None => expanded,
  };
  if joined.is_absolute() {
    nib_analysis::resolve::normalise(&joined)
  } else {
    joined
  }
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

/// Prefers the innermost workspace folder containing the path. Leaves out
/// items without a root.
pub(crate) fn innermost<'a, T>(
  items: impl IntoIterator<Item = &'a T>,
  root: impl Fn(&T) -> Option<&Path>,
  path: &Path,
) -> Option<&'a T> {
  items
    .into_iter()
    .filter(|item| root(item).is_some_and(|root| path.starts_with(root)))
    .max_by_key(|item| root(item).map(|root| root.components().count()))
}
