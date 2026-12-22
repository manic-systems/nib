use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
};

use nib_analysis::{resolve::resolve_literal, syntax::quote, types::source_hash};
use nib_config::{CONTEXT_NAME, Layer};
use serde::{Deserialize, Serialize};

use crate::{
  EvalError,
  EvalFailure,
  NixCli,
  Run,
  cache::{Digest, hash_key},
  query::decode,
  session::Query,
  target::{Configuration, Origin},
  workspace::Workspace,
};

pub const CONTEXT_NIX: &str = include_str!("nix/context.nix");

/// Returns a Nix expression loading the context file `file`.
pub(crate) fn loader(workspace: &Workspace, file: &Path) -> String {
  let root = workspace.root.as_ref().map_or_else(
    || "null".to_owned(),
    |root| quote(&root.display().to_string()),
  );
  format!(
    "(({CONTEXT_NIX}) {{ file = {}; root = {root}; flake = {}; isConfiguration = \
     ({}).isConfiguration; }})",
    quote(&file.display().to_string()),
    workspace.flake().unwrap_or("null"),
    crate::target::TARGET_NIX,
  )
}

/// What a `context.nix` entry says about the files it names.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum Given {
  /// Positional arguments supplied to the file's function.
  Arguments { count: usize },
  /// Evaluated module-system configuration.
  Module,
}

/// One entry of a context file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Binding {
  pub file:  PathBuf,
  pub layer: Layer,
  /// Entry key as written in the context file.
  pub key:   String,
  pub given: Given,
}

impl Binding {
  /// Returns the configuration that files it names are modules of.
  #[must_use]
  pub fn configuration(&self) -> Option<Configuration> {
    (self.given == Given::Module).then(|| {
      Configuration {
        origin: Origin::Context {
          file:  self.file.clone(),
          layer: self.layer,
        },
        name:   self.key.clone(),
      }
    })
  }
}

/// Why an entry of a context file could not be read.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Unread {
  pub file:    PathBuf,
  /// The entry's name as written, or `None` when the file itself failed.
  pub key:     Option<String>,
  pub failure: EvalFailure,
  /// The [`source_hash`] of the file.
  pub source:  Option<u64>,
}

/// The entries of every context file of a workspace.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Bindings {
  /// By the path each names, without symbolic links. An entry of a later file
  /// replaces those of earlier files for the same path.
  pub entries: BTreeMap<PathBuf, Binding>,
  pub unread:  Vec<Unread>,
}

impl Bindings {
  /// Returns the entry that names `file` itself, with its path.
  #[must_use]
  pub fn exact(&self, file: &Path) -> Option<(&PathBuf, &Binding)> {
    self.entries.get_key_value(file)
  }

  /// Returns the entry of the innermost directory holding `file`, with its
  /// path.
  #[must_use]
  pub fn nearest(&self, file: &Path) -> Option<(&PathBuf, &Binding)> {
    file
      .ancestors()
      .skip(1)
      .find_map(|directory| self.entries.get_key_value(directory))
  }

  /// Returns the configurations that files of `workspace` can be modules of.
  pub fn configurations(&self, workspace: &Workspace) -> impl Iterator<Item = Configuration> {
    self
      .entries
      .iter()
      .filter(|(path, _)| workspace.meets(path))
      .filter_map(|(_, binding)| binding.configuration())
  }
}

/// Reads the context files of the workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BindingsQuery;

impl Query for BindingsQuery {
  type Output = Bindings;

  const HEAVY: bool = true;
  const INTERACTIVE: bool = true;
  const KIND: &'static str = "context";
  const PERSIST: bool = true;

  fn identity(&self) -> String {
    CONTEXT_NAME.to_owned()
  }

  fn key_digest(&self) -> Digest {
    hash_key(&Self::KIND)
  }

  fn evaluate(
    &self,
    backend: &NixCli,
    workspace: &Workspace,
    run: &Run,
  ) -> Result<Bindings, EvalError> {
    let mut named = BTreeMap::new();
    let mut found = Bindings::default();
    let mut record_error = |file: &Path,
                            key: Option<String>,
                            source: Option<u64>,
                            error: EvalError|
     -> Result<(), EvalError> {
      found.unread.push(Unread {
        file: file.to_path_buf(),
        key,
        failure: per_file(error)?,
        source,
      });
      Ok(())
    };
    let files = workspace.contexts.files();
    for (layer, file) in files.filter(|(_, file)| file.is_file()) {
      let expression = format!("{}.names", loader(workspace, file));
      let names = match backend
        .eval(&expression, &workspace.context, run)
        .and_then(decode::<Vec<String>>)
      {
        Ok(names) => names,
        Err(error) => {
          let source = fs::read(file).ok().map(|text| source_hash(&text));
          record_error(file, None, source, error)?;
          continue;
        },
      };
      for name in names {
        if let Some(path) = resolve(&name, workspace.root.as_deref()) {
          named.insert(path, (layer, file, name));
        }
      }
    }
    let mut by_file = BTreeMap::<_, Vec<_>>::new();
    for (path, (layer, file, key)) in named {
      if workspace.meets(&path) {
        by_file.entry((file, layer)).or_default().push((path, key));
      }
    }
    for ((file, layer), entries) in by_file {
      let functions = entries
        .iter()
        .map(|(_, key)| format!("{{ target }}: target.given {}", quote(key)))
        .collect::<Vec<_>>();
      let source = fs::read(file).ok().map(|text| source_hash(&text));
      let answers = match backend.eval_all(
        &loader(workspace, file),
        &functions,
        &workspace.context,
        run,
      ) {
        Ok(answers) => answers,
        Err(error) => {
          record_error(file, None, source, error)?;
          continue;
        },
      };
      for ((path, key), answer) in entries.into_iter().zip(answers) {
        let given = match answer {
          Ok(given) => {
            match decode::<Given>(given) {
              Ok(given) => given,
              Err(error) => {
                record_error(file, Some(key), source, error)?;
                continue;
              },
            }
          },
          Err(failure) => {
            record_error(file, Some(key), source, EvalError::Evaluation(failure))?;
            continue;
          },
        };
        found.entries.insert(path, Binding {
          file: file.to_path_buf(),
          layer,
          key,
          given,
        });
      }
    }
    Ok(found)
  }
}

// Returns the failure of one context file, or `Err` for cancellation.
fn per_file(error: EvalError) -> Result<EvalFailure, EvalError> {
  match error {
    EvalError::Cancelled { .. } => Err(error),
    EvalError::Evaluation(failure) => Ok(failure),
    error => Ok(EvalFailure::message(error.to_string())),
  }
}

// Names are absolute, start from `~`, or are relative to the root. Returns
// `None` when there is no home directory or root to start from.
fn resolve(name: &str, root: Option<&Path>) -> Option<PathBuf> {
  let literal = if name == "~" { "~/" } else { name };
  let is_relative = !literal.starts_with('/') && !literal.starts_with("~/");
  let path = if is_relative {
    resolve_literal(literal, root?)?
  } else {
    resolve_literal(literal, Path::new("/"))?
  };
  Some(path.canonicalize().unwrap_or(path))
}
