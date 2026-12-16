use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_config::{self as config, Config, EvalSection, FormatSection, HintsSection};
use nib_lint::LintConfig;

#[derive(Clone, Debug, Default)]
pub(crate) struct DocumentConfig {
  /// The directory holding the governing `nib.toml`, or the workspace
  /// folder when there is none.
  pub root:   Option<PathBuf>,
  pub lint:   LintConfig,
  pub format: FormatSection,
  pub hints:  HintsSection,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Broken {
  pub path:    PathBuf,
  pub message: String,
}

/// Cache configuration by directory. Project settings override user files.
#[derive(Debug, Default)]
pub(crate) struct Configs {
  folders:  Vec<PathBuf>,
  user:     Vec<PathBuf>,
  only:     Option<Vec<String>>,
  // Keyed by the directory a document lives in, so siblings share one
  // lookup.
  cache:    HashMap<PathBuf, Arc<DocumentConfig>>,
  reported: HashMap<PathBuf, String>,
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

  #[must_use]
  pub(crate) fn user_files(&self) -> &[PathBuf] {
    &self.user
  }

  /// Returns the `[eval]` table of the first workspace folder's
  /// configuration, or the user-wide one without a folder.
  ///
  /// All folders share one set of builtins. If the file is invalid,
  /// [`Self::resolve`] reports it and this method uses the defaults.
  #[must_use]
  pub(crate) fn eval_section(&self) -> EvalSection {
    let config = self.folders.first().map_or_else(
      || config::Layers::user(&self.user).and_then(|layers| layers.finish()),
      |folder| Config::discover(folder, &self.user).map(|(_, config)| config),
    );
    config.map_or_else(|_| EvalSection::default(), |config| config.eval)
  }

  pub(crate) fn reload(&mut self) {
    self.cache.clear();
  }

  /// Returns the configuration for a document at `path`, or the defaults
  /// for documents without one, and a newly broken `nib.toml` to report.
  ///
  /// Report a configuration error again only if its message changes.
  pub(crate) fn resolve(&mut self, path: Option<&Path>) -> (Arc<DocumentConfig>, Option<Broken>) {
    let Some(dir) = path.and_then(Path::parent) else {
      return (Arc::new(self.load(None).0), None);
    };
    if let Some(cached) = self.cache.get(dir) {
      return (Arc::clone(cached), None);
    }
    let (resolved, broken) = self.load(Some(dir));
    let resolved = Arc::new(resolved);
    self.cache.insert(dir.to_owned(), Arc::clone(&resolved));
    if broken.is_none() {
      // A repaired file is reported again if it breaks again.
      if let Some(root) = &resolved.root {
        self.reported.remove(&root.join(config::FILE_NAME));
      }
      for file in &self.user {
        self.reported.remove(file);
      }
    }
    let broken = broken.filter(|broken| {
      let previous = self
        .reported
        .insert(broken.path.clone(), broken.message.clone());
      previous.as_ref() != Some(&broken.message)
    });
    (resolved, broken)
  }

  fn load(&self, dir: Option<&Path>) -> (DocumentConfig, Option<Broken>) {
    let folder = dir.and_then(|dir| innermost(&self.folders, |folder| folder, dir).cloned());
    let project = dir.and_then(Config::root);
    let loaded = config::Layers::user(&self.user).and_then(|mut layers| {
      if let Some(project) = &project {
        layers.add_file(&project.join(config::FILE_NAME))?;
      }
      layers.finish()
    });
    let root = project.or(folder);
    let (config, mut broken) = match loaded {
      Ok(config) => (config, None),
      Err(error) => {
        let path = config_path(&error);
        let message = nib_eval::error_chain(&error);
        (Config::default(), Some(Broken { path, message }))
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
        let path = root.as_deref().map_or_else(
          || PathBuf::from(config::FILE_NAME),
          |root| root.join(config::FILE_NAME),
        );
        broken.get_or_insert_with(|| {
          Broken {
            path,
            message: nib_eval::error_chain(&error),
          }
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

fn config_path(error: &config::ConfigError) -> PathBuf {
  match error.origin() {
    config::Origin::File(path) => path,
    config::Origin::Editor => PathBuf::from(config::Origin::Editor.to_string()),
  }
}
