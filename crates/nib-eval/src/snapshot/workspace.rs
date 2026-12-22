//! The evaluation of every configuration of a workspace, and which of them a
//! file belongs to.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_analysis::{
  module::Segment,
  types::{
    Evaluation,
    FileArguments,
    FileScopes,
    Inline,
    Name,
    Problem,
    Root,
    Scope,
    ScopeId,
    ScopeRoot,
    SourcePosition,
    Submodule,
    Type,
  },
};

use super::{EvalSnapshot, problems::unread};
use crate::{
  bindings::{Binding, Bindings, Given},
  target::Origin,
  values::ContextValues,
};

/// Everything evaluated in a workspace.
#[derive(Clone, Default)]
pub struct WorkspaceEvaluation {
  // The first ambient target serves as the fallback for unmatched files.
  targets:  Vec<Arc<EvalSnapshot>>,
  bindings: Arc<Bindings>,
  // The scopes of the entries that name an evaluated configuration, by the
  // path of the entry.
  scopes:   HashMap<PathBuf, ScopeId>,
  // What is wrong with the entries of the context files.
  unread:   HashMap<PathBuf, Vec<Problem>>,
  values:   Option<ContextValues>,
}

/// How a file's context is resolved, in precedence order.
enum Claim<'a> {
  /// A context file names the file itself.
  Exact(Entry<'a>),
  /// Evaluated configurations import it.
  Imported {
    modules: Vec<ScopeId>,
    inline:  Vec<Inline>,
  },
  /// A context file names a directory holding it.
  Directory(Entry<'a>),
  /// No explicit context applies; fall back to an ambient configuration.
  Ambient,
}

struct Entry<'a> {
  binding: &'a Binding,
  /// The scope of its configuration, if that is evaluated.
  scope:   Option<ScopeId>,
}

impl WorkspaceEvaluation {
  /// Creates a workspace evaluation. Without `values`, `context.nix` argument
  /// values are not probed.
  #[must_use]
  pub fn new(
    targets: Vec<Arc<EvalSnapshot>>,
    bindings: Arc<Bindings>,
    values: Option<ContextValues>,
  ) -> Self {
    let scopes = bindings
      .entries
      .iter()
      .filter_map(|(path, binding)| {
        let configuration = binding.configuration()?;
        let target = targets
          .iter()
          .find(|target| *target.configuration() == configuration)?;
        Some((path.clone(), target.scope_id()))
      })
      .collect();
    Self {
      targets,
      unread: unread(&bindings),
      bindings,
      scopes,
      values,
    }
  }

  #[must_use]
  pub fn has(&self, root: Root) -> bool {
    root.scope().is_some_and(|scope| self.of(scope).is_some())
      || self.values.as_ref().is_some_and(|values| values.has(root))
  }

  fn of(&self, root: ScopeRoot) -> Option<&EvalSnapshot> {
    self
      .targets
      .iter()
      .find(|target| target.has(root))
      .map(|target| &**target)
  }

  // Fallback configurations for files with no explicit context.
  fn ambient(&self) -> impl Iterator<Item = &EvalSnapshot> {
    self
      .targets
      .iter()
      .map(|target| &**target)
      .filter(|target| target.configuration().origin.is_ambient())
  }

  fn called(&self, file: &Path) -> Option<ScopeId> {
    self.targets.iter().find_map(|target| target.called(file))
  }

  fn claim(&self, file: &Path) -> Claim<'_> {
    // Context files name paths without symbolic links.
    let canonical = file.canonicalize().ok();
    let canonical = canonical.as_deref().unwrap_or(file);
    let entry = |(path, binding): (&PathBuf, _)| {
      Entry {
        binding,
        scope: self.scopes.get(path).copied(),
      }
    };
    if let Some(found) = self.bindings.exact(canonical) {
      return Claim::Exact(entry(found));
    }
    let imports = self
      .targets
      .iter()
      .filter_map(|target| target.imports(file))
      .collect::<Vec<_>>();
    if !imports.is_empty() {
      let (modules, inline): (Vec<_>, Vec<_>) = imports.into_iter().unzip();
      return Claim::Imported {
        modules: modules.concat(),
        inline:  inline.concat(),
      };
    }
    self
      .bindings
      .nearest(canonical)
      .map_or(Claim::Ambient, |found| Claim::Directory(entry(found)))
  }
}

impl Evaluation for WorkspaceEvaluation {
  fn type_at(&self, root: Root, path: &[String]) -> Option<Type> {
    let Some(scope) = root.scope() else {
      return self.values.as_ref()?.type_at(root, path);
    };
    self.of(scope)?.type_at(scope, path)
  }

  fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    let scope = root.scope()?;
    self.of(scope)?.name(scope, path)
  }

  fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    let Some(scope) = root.scope() else {
      return self.values.as_ref()?.names(root, path);
    };
    self.of(scope)?.names(scope, path)
  }

  fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    let scope = root.scope()?;
    self.of(scope)?.submodule(scope, path)
  }

  fn resolve(&self, scope: ScopeId, path: &[Segment]) -> Option<Arc<[String]>> {
    self.of(ScopeRoot::Options(scope))?.resolve(scope, path)
  }

  fn scope(&self, id: ScopeId) -> Option<Scope> {
    self.of(ScopeRoot::Options(id))?.scope(id)
  }

  fn file_scopes(&self, file: &Path) -> FileScopes {
    let mut ambient = self.ambient().peekable();
    let scopes = FileScopes {
      ambient: ambient.peek().map(|target| target.scope_id()),
      ..FileScopes::default()
    };
    match self.claim(file) {
      Claim::Exact(entry) => {
        FileScopes {
          member: Some(entry.binding.given == Given::Module),
          modules: entry.scope.into_iter().collect(),
          ..scopes
        }
      },
      Claim::Imported { modules, inline } => {
        FileScopes {
          called: self.called(file),
          member: (!modules.is_empty()).then_some(true),
          modules: modules.into(),
          inline: inline.into(),
          ..scopes
        }
      },
      // Without an explicit module graph, rely on the file's syntax to detect
      // modules.
      Claim::Directory(Entry {
        scope: Some(scope), ..
      }) => {
        FileScopes {
          modules: Arc::from([scope]),
          ..scopes
        }
      },
      Claim::Directory(_) | Claim::Ambient => {
        let is_outside = ambient.peek().is_some() && ambient.all(|target| target.excludes(file));
        FileScopes {
          called: self.called(file),
          member: is_outside.then_some(false),
          ..scopes
        }
      },
    }
  }

  fn packages(&self, file: &Path) -> Option<ScopeId> {
    let target = match self.claim(file) {
      Claim::Exact(Entry {
        scope: Some(scope), ..
      })
      | Claim::Directory(Entry {
        scope: Some(scope), ..
      }) => self.of(ScopeRoot::Options(scope)),
      _ => {
        self.ambient().next().or_else(|| {
          let mut targets = self.targets.iter().map(|target| &**target);
          targets.find(|target| target.configuration().origin == Origin::FlakeParts)
        })
      },
    };
    Some(target?.packages())
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    let mut problems = Vec::new();
    let unread = self.unread.get(file).into_iter().flatten().cloned();
    let targets = self.targets.iter().flat_map(|target| target.problems(file));
    for problem in unread.chain(targets) {
      // Deduplicate identical diagnostics from configurations sharing a module.
      if !problems.contains(&problem) {
        problems.push(problem);
      }
    }
    problems
  }

  fn arguments(&self, file: &Path) -> Option<FileArguments> {
    let context = self.values.as_ref()?;
    let (ids, directory) = context
      .own_arguments(file)
      .map(|ids| (ids, false))
      .or_else(|| {
        match self.claim(file) {
          Claim::Exact(entry) => Some((context.arguments_of(entry.binding)?, false)),
          Claim::Directory(entry) => Some((context.arguments_of(entry.binding)?, true)),
          Claim::Imported { .. } | Claim::Ambient => None,
        }
      })?;
    Some(FileArguments {
      values: ids.into_iter().map(Root::Value).collect(),
      directory,
    })
  }

  fn position(&self, root: Root, path: &[String]) -> Option<SourcePosition> {
    self.values.as_ref()?.position(root, path)
  }
}
