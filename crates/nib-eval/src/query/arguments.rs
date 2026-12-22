//! Module argument names and package function signatures.
//!
//! Listing argument names avoids forcing values such as `pkgs`.

use std::path::Path;

use nib_analysis::arguments::Parameters;
use serde::{Deserialize, Serialize};

use super::run;
use crate::{
  Cache,
  Context,
  EvalError,
  NixCli,
  Run,
  eval::json_literal,
  hash_key,
  target::Target,
  workspace::Workspace,
};

/// The module arguments query.
pub const ARGUMENTS_NIX: &str = include_str!("../nix/arguments.nix");

pub(crate) const FUNCTION_ARGS_NIX: &str = include_str!("../nix/function-args.nix");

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

pub(crate) const PARAMETERS: &str = "parameters";

/// Whether `path` is in the Nix store, where nothing changes.
pub(crate) fn in_store(path: &Path) -> bool {
  let store = crate::store::store_dir(&|name| std::env::var_os(name));
  !store.is_empty() && path.starts_with(store)
}

// Package signatures must work even in a checkout with no system configuration.
// Those of a store path are cached on disk. Source locations do not include all
// transitive inputs, so those of mutable trees are not.
#[must_use]
pub(crate) fn function_args(
  backend: &NixCli,
  cache: Option<&Cache>,
  root: &Path,
  path: &[String],
  run: &Run,
) -> Option<Parameters> {
  let root = root.canonicalize().ok()?;
  let expression = format!(
    "({FUNCTION_ARGS_NIX}) (import {} {{ config = {{}}; overlays = []; }}) {}",
    nib_analysis::syntax::quote(root.to_str()?),
    json_literal(&path)
  );
  let cache = cache.filter(|_| in_store(&root));
  let key = hash_key(&(backend.cache_key(), &expression));
  let evaluate = || {
    let value = backend.eval(&expression, &Context::default(), run).ok();
    let value = value.filter(|_| !run.cancel.is_cancelled()).ok_or(())?;
    serde_json::from_value(value).map_err(|_| ())
  };
  Cache::or_compute(cache, Some(&root), PARAMETERS, &key, evaluate)
    .ok()
    .map(|(parameters, _)| parameters)
}
