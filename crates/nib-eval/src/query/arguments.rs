//! Module argument names and package function signatures.
//!
//! Listing argument names avoids forcing values such as `pkgs`.

use nib_analysis::arguments::Parameters;
use serde::{Deserialize, Serialize};

use super::run;
use crate::{EvalError, NixCli, Run, target::Target, workspace::Workspace};

/// The module arguments query.
pub const ARGUMENTS_NIX: &str = include_str!("../nix/arguments.nix");

/// Additional module arguments from `_module.args` and `specialArgs`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModuleArguments {
  /// The names of `_module.args`, sorted.
  pub args:    Vec<String>,
  /// The names of the `specialArgs`, sorted.
  pub special: Vec<String>,
}

/// Lists argument names supplied to modules of `target`.
///
/// # Errors
///
/// Fails if evaluation fails or the returned names cannot be decoded.
pub fn module_arguments(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  run_with: &Run,
) -> Result<ModuleArguments, EvalError> {
  run(backend, workspace, target, ARGUMENTS_NIX, &(), run_with)
}

// Package signatures must work even in a checkout with no system configuration.
#[must_use]
pub(crate) fn function_args(
  backend: &NixCli,
  cache: Option<&crate::Cache>,
  root: &std::path::Path,
  path: &[String],
  run: &Run,
  provisional: impl FnOnce(Parameters),
) -> Option<Parameters> {
  use crate::{Answer, Context, eval::json_literal};
  const QUERY: &str = include_str!("../nix/function-args.nix");
  let root = root.canonicalize().ok()?;
  let expression = format!(
    "({QUERY}) (import {} {{ config = {{}}; overlays = []; }}) {}",
    nib_analysis::syntax::quote(root.to_str()?),
    json_literal(&path)
  );
  let store = crate::store::store_dir(&|key| std::env::var_os(key));
  let immutable = !store.is_empty() && root.starts_with(store);
  let key = format!("{}\n{expression}", backend.cache_key());
  // Source locations do not include all transitive inputs. Always refresh
  // mutable trees, even when all reported definitions still match.
  let stamps = |parameters: &Parameters| {
    if immutable {
      return String::new();
    }
    let paths = parameters
      .fields
      .values()
      .filter_map(|f| Some(&f.position.as_ref()?.file))
      .filter(|path| path.starts_with(&root))
      .collect::<std::collections::BTreeSet<_>>();
    paths
      .into_iter()
      .map(|path| crate::key::stamp(path))
      .collect::<Vec<_>>()
      .join("\n")
  };
  if let Some(answer) =
    cache.and_then(|cache| cache.load::<Answer<Parameters>>("answer-parameters", &key))
  {
    if immutable {
      return Some(answer.value);
    }
    if !answer.depends.is_empty() && answer.depends == stamps(&answer.value) {
      provisional(answer.value);
    }
  }
  let value = backend.eval(&expression, &Context::default(), run).ok()?;
  let value = serde_json::from_value(value).ok()?;
  let answer = Answer {
    depends: stamps(&value),
    value,
  };
  if run.cancel.is_cancelled() {
    return None;
  }
  if let Some(cache) = cache {
    let _ = cache.store("answer-parameters", &key, &answer);
  }
  Some(answer.value)
}
