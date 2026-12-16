use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_config::{
  self as config,
  Config,
  ConfigurationPreference,
  EditorSettings,
  EvalSection,
  FormatSection,
};
use nib_lint::LintConfig;

#[derive(Clone, Debug, Default)]
pub(crate) struct DocumentConfig {
  /// The directory holding the governing `nib.toml`, or the workspace
  /// folder when there is none.
  pub root:   Option<PathBuf>,
  pub lint:   LintConfig,
  pub format: FormatSection,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Broken {
  pub path:    PathBuf,
  pub message: String,
}

/// Cache configuration by directory. Project settings override user files,
/// and editor settings come above or below both as they ask.
#[derive(Debug, Default)]
pub(crate) struct Configs {
  folders:  Vec<PathBuf>,
  user:     Vec<PathBuf>,
  editor:   EditorSettings,
  outside:  Vec<PathBuf>,
  only:     Option<Vec<String>>,
  // Keyed by the directory a document lives in, so siblings share one
  // lookup.
  cache:    HashMap<PathBuf, Arc<DocumentConfig>>,
  reported: HashMap<PathBuf, String>,
}

impl Configs {
  #[must_use]
  pub(crate) fn new(folders: Vec<PathBuf>, user: Vec<PathBuf>, only: Option<Vec<String>>) -> Self {
    let mut configs = Self {
      folders,
      user,
      only,
      ..Self::default()
    };
    configs.outside = configs.compute_outside_files();
    configs
  }

  /// Changing roots invalidates the search bounds for every document.
  /// Returns whether the watched outside files changed.
  pub(crate) fn set_folders(&mut self, folders: Vec<PathBuf>) -> bool {
    self.folders = folders;
    self.cache.clear();
    self.update_outside_files()
  }

  #[must_use]
  pub(crate) fn folders(&self) -> &[PathBuf] {
    &self.folders
  }

  /// Replaces the editor settings. Returns whether the watched outside
  /// files changed, which calls for new file watchers.
  pub(crate) fn set_editor(&mut self, editor: EditorSettings) -> bool {
    self.editor = editor;
    self.cache.clear();
    self.reported.clear();
    self.update_outside_files()
  }

  /// The user-wide files and any file named in the editor settings, which
  /// may lie outside the workspace.
  #[must_use]
  pub(crate) fn outside_files(&self) -> &[PathBuf] {
    &self.outside
  }

  fn update_outside_files(&mut self) -> bool {
    let next = self.compute_outside_files();
    if next == self.outside {
      return false;
    }
    self.outside = next;
    true
  }

  fn compute_outside_files(&self) -> Vec<PathBuf> {
    let mut files = self.user.clone();
    let mut push = |path: PathBuf| {
      if !files.contains(&path) {
        files.push(path);
      }
    };
    if self.folders.is_empty() {
      if let Some(file) = self.editor.file(None) {
        push(file);
      }
    } else {
      for folder in &self.folders {
        if let Some(file) = self.editor.file(Some(folder)) {
          push(file);
        }
      }
    }
    files
  }

  fn layers(
    &self,
    project: Option<&Path>,
    base: Option<&Path>,
  ) -> Result<(Config, Option<PathBuf>), config::ConfigError> {
    let file = project.map(|project| project.join(config::FILE_NAME));
    let layers = self.editor.layers(&self.user, file.as_deref(), base)?;
    let last = layers.last().map(Path::to_owned);
    Ok((layers.finish()?, last))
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
    let dir = self.folders.first().map(PathBuf::as_path);
    let (resolved, broken) = self.load(dir);
    self.record(resolved.root.as_deref(), broken)
  }

  /// Returns the configuration for a document at `path`, or the defaults
  /// for documents without one, and a newly broken configuration to report.
  ///
  /// Report a configuration error again only if its message changes.
  pub(crate) fn resolve(&mut self, path: Option<&Path>) -> (Arc<DocumentConfig>, Option<Broken>) {
    let Some(dir) = path.and_then(Path::parent) else {
      let (resolved, broken) = self.load(None);
      let broken = self.record(resolved.root.as_deref(), broken);
      return (Arc::new(resolved), broken);
    };
    if let Some(cached) = self.cache.get(dir) {
      return (Arc::clone(cached), None);
    }
    let (resolved, broken) = self.load(Some(dir));
    let broken = self.record(resolved.root.as_deref(), broken);
    let resolved = Arc::new(resolved);
    self.cache.insert(dir.to_owned(), Arc::clone(&resolved));
    (resolved, broken)
  }

  fn record(&mut self, root: Option<&Path>, broken: Option<Broken>) -> Option<Broken> {
    if broken.is_none() {
      // A repaired file is reported again if it breaks again.
      if let Some(root) = root {
        self.reported.remove(&root.join(config::FILE_NAME));
      }
      for file in &self.outside {
        self.reported.remove(file);
      }
      self.reported.remove(Path::new(config::EDITOR_ORIGIN));
    }
    broken.filter(|broken| {
      let previous = self
        .reported
        .insert(broken.path.clone(), broken.message.clone());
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
    let folder = dir.and_then(|dir| innermost(&self.folders, |folder| folder, dir).cloned());
    let base = folder
      .as_deref()
      .or_else(|| self.folders.first().map(PathBuf::as_path));
    let project = self.project_root(dir);
    let loaded = self.layers(project.as_deref(), base);
    let root = project.or(folder);
    let (config, origin, mut broken) = match loaded {
      Ok((config, origin)) => (config, origin, None),
      Err(error) => {
        let path = error.path().to_owned();
        let message = nib_eval::error_chain(&error);
        (Config::default(), None, Some(Broken { path, message }))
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
        let path = origin.unwrap_or_else(|| {
          root.as_deref().map_or_else(
            || PathBuf::from(config::FILE_NAME),
            |root| root.join(config::FILE_NAME),
          )
        });
        broken.get_or_insert_with(|| {
          let message = format!("{}: {}", path.display(), nib_eval::error_chain(&error));
          Broken { path, message }
        });
        LintConfig::default().with_root(root.clone())
      },
    };
    let resolved = DocumentConfig {
      root,
      lint,
      format: config.format,
    };
    (resolved, broken)
  }
}

/// Prefers the innermost workspace folder containing the path.
pub(crate) fn innermost<'a, T>(
  items: impl IntoIterator<Item = &'a T>,
  root: impl Fn(&T) -> &Path,
  path: &Path,
) -> Option<&'a T> {
  items
    .into_iter()
    .filter(|item| path.starts_with(root(item)))
    .max_by_key(|item| root(item).components().count())
}
