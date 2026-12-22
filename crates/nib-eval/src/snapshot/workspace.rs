//! The evaluation of every configuration of a workspace, and which of them a
//! file belongs to.

use std::{
  collections::HashMap,
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_analysis::{
  module::Segment,
  types::{Evaluation, FileScopes, Inline, Name, Problem, Root, Scope, ScopeId, Submodule, Type},
};

use super::EvalSnapshot;
use crate::bindings::{Binding, Bindings, Given};

/// Everything evaluated in a workspace.
#[derive(Clone, Default)]
pub struct WorkspaceEvaluation {
  // The first ambient target serves as the fallback for unmatched files.
  targets:  Vec<Arc<EvalSnapshot>>,
  bindings: Arc<Bindings>,
  // The scopes of the entries that name an evaluated configuration, by the
  // path of the entry.
  scopes:   HashMap<PathBuf, ScopeId>,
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
  #[must_use]
  pub fn new(targets: Vec<Arc<EvalSnapshot>>, bindings: Arc<Bindings>) -> Self {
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
      bindings,
      scopes,
    }
  }

  #[must_use]
  pub fn has(&self, root: Root) -> bool {
    self.of(root).is_some()
  }

  fn of(&self, root: Root) -> Option<&EvalSnapshot> {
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
    self.of(root)?.type_at(root, path)
  }

  fn name(&self, root: Root, path: &[String]) -> Option<Name> {
    self.of(root)?.name(root, path)
  }

  fn names(&self, root: Root, path: &[String]) -> Option<Arc<[String]>> {
    self.of(root)?.names(root, path)
  }

  fn submodule(&self, root: Root, path: &[String]) -> Option<Submodule> {
    self.of(root)?.submodule(root, path)
  }

  fn resolve(&self, scope: ScopeId, path: &[Segment]) -> Option<Arc<[String]>> {
    self.of(Root::Options(scope))?.resolve(scope, path)
  }

  fn scope(&self, id: ScopeId) -> Option<Scope> {
    self.of(Root::Options(id))?.scope(id)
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
      }) => self.of(Root::Options(scope)),
      _ => self.ambient().next(),
    };
    Some(target?.packages())
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    let mut problems = Vec::new();
    for problem in self.targets.iter().flat_map(|target| target.problems(file)) {
      // Deduplicate identical diagnostics from configurations sharing a module.
      if !problems.contains(&problem) {
        problems.push(problem);
      }
    }
    problems
  }
}
