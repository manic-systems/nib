use std::{
  path::{Path, PathBuf},
  sync::Arc,
};

use nib_analysis::{
  module::Segment,
  types::{
    Evaluation,
    FileArguments,
    FileScopes,
    Name,
    Problem,
    Root,
    Scope,
    ScopeId,
    SourcePosition,
    Submodule,
    Type,
  },
};
use nib_eval::snapshot::WorkspaceEvaluation;

use crate::config::innermost;

pub(super) struct Folders(pub(super) Vec<(Option<PathBuf>, WorkspaceEvaluation)>);

impl Folders {
  fn of(&self, root: Root) -> Option<&WorkspaceEvaluation> {
    self
      .0
      .iter()
      .map(|(_, evaluation)| evaluation)
      .find(|evaluation| evaluation.has(root))
  }

  fn holding(&self, file: &Path) -> Option<&WorkspaceEvaluation> {
    innermost(&self.0, |(root, _)| root.as_deref(), file)
      // A rootless evaluation applies to every file.
      .or_else(|| self.0.iter().find(|(root, _)| root.is_none()))
      .map(|(_, evaluation)| evaluation)
  }

  fn assumed(&self, file: &Path) -> Option<&WorkspaceEvaluation> {
    self
      .holding(file)
      .or_else(|| self.0.first().map(|(_, evaluation)| evaluation))
  }
}

impl Evaluation for Folders {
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
    self
      .holding(file)
      .map_or_else(FileScopes::default, |evaluation| {
        evaluation.file_scopes(file)
      })
  }

  fn packages(&self, file: &Path) -> Option<ScopeId> {
    self.assumed(file)?.packages(file)
  }

  fn arguments(&self, file: &Path) -> Option<FileArguments> {
    self.assumed(file)?.arguments(file)
  }

  fn position(&self, root: Root, path: &[String]) -> Option<SourcePosition> {
    self.of(root)?.position(root, path)
  }

  fn problems(&self, file: &Path) -> Vec<Problem> {
    self
      .holding(file)
      .map_or_else(Vec::new, |evaluation| evaluation.problems(file))
  }
}

#[cfg(test)]
mod tests {
  use nib_eval::{
    query::{
      diagnostics::{Check, Diagnostics, Toplevel},
      graph::ModuleGraph,
    },
    session::Cached,
    snapshot::{Answers, EvalSnapshot},
    target::{Configuration, Origin},
  };

  use super::*;

  fn fresh<T>(value: T) -> Cached<T> {
    Cached {
      value: Arc::new(value),
      fresh: true,
    }
  }

  fn folder(root: &str) -> (Option<PathBuf>, WorkspaceEvaluation) {
    let root = PathBuf::from(root);
    let module = root.join("module.nix");
    let answers = Answers {
      graph: Some(fresh(ModuleGraph::Available {
        files:     [module.clone()].into(),
        anonymous: [].into(),
      })),
      diagnostics: Some(fresh(Diagnostics {
        assertions: Vec::new(),
        warnings:   vec![Check {
          message:   format!("warned in {}", root.display()),
          file:      Some(module),
          mentioned: Vec::new(),
        }],
        checks:     None,
        toplevel:   Toplevel::Skipped,
        sources:    std::collections::BTreeMap::new(),
      })),
      ..Answers::default()
    };
    let configuration = Configuration {
      origin: Origin::Configured,
      name:   "test".to_owned(),
    };
    let target = EvalSnapshot::new(Some(&root), configuration, answers);
    let evaluation = WorkspaceEvaluation::new(vec![Arc::new(target)], Arc::default(), None);
    (Some(root), evaluation)
  }

  #[test]
  fn files_are_answered_by_their_folder() {
    let folders = Folders(["/one", "/two"].map(folder).into());
    for root in ["/one", "/two"] {
      let module = Path::new(root).join("module.nix");
      let scopes = folders.file_scopes(&module);
      assert_eq!((scopes.member, scopes.modules.len()), (Some(true), 1));
      let problems = folders.problems(&module);
      assert_eq!(
        problems
          .iter()
          .map(|problem| problem.message.as_str())
          .collect::<Vec<_>>(),
        [format!("warned in {root}")]
      );
    }
    assert_eq!(
      folders.file_scopes(Path::new("/two/other.nix")).member,
      Some(false)
    );
    assert_eq!(
      folders.file_scopes(Path::new("/three/module.nix")),
      FileScopes::default()
    );
    assert_eq!(folders.problems(Path::new("/three/module.nix")), []);
  }
}
