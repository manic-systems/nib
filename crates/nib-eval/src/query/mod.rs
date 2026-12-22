//! Configuration queries returning typed JSON data.
//!
//! Each Nix function receives the normalised target, a bounded value
//! printer and JSON arguments. Strict evaluation forces the entire result.

pub mod arguments;
pub mod diagnostics;
pub mod graph;
pub mod options;
pub mod packages;

use std::sync::LazyLock;

use serde::{Serialize, de::DeserializeOwned};

use crate::{
  EvalError,
  NixCli,
  Run,
  cache::{Digest, hash_key},
  eval::json_literal,
  session::Query,
  target::Target,
  workspace::Workspace,
};

/// The bounded printer every query may use.
pub const RENDER_NIX: &str = include_str!("../nix/render.nix");

/// Digest of every embedded Nix script. Cached answers depend on it, so an
/// edited script never serves the answers of its previous version.
pub(crate) static SCRIPTS: LazyLock<Digest> = LazyLock::new(|| {
  hash_key(&[
    RENDER_NIX,
    arguments::ARGUMENTS_NIX,
    arguments::FUNCTION_ARGS_NIX,
    diagnostics::CHECKS_NIX,
    diagnostics::TOPLEVEL_NIX,
    graph::GRAPH_NIX,
    options::OPTIONS_NIX,
    options::OPTION_NIX,
    packages::PACKAGES_NIX,
    packages::PACKAGE_NIX,
    packages::VERSIONS_NIX,
    crate::environment::ENVIRONMENT_NIX,
    crate::target::CONFIGURATIONS_NIX,
    crate::target::TARGET_NIX,
    crate::workspace::FLAKE_NIX,
  ])
});

/// Maximum number of rendered characters retained before the ellipsis.
pub const MAX_RENDERED: usize = 4096;

/// Returns the expression that applies `query` to `target` with `args`.
#[must_use]
pub fn expression(query: &str, target: &Target, args: &impl Serialize) -> String {
  format!(
    "({query}) {{ target = {}; render = ({RENDER_NIX}); args = {}; }}",
    target.expression,
    json_literal(args)
  )
}

/// Evaluates `query` against `target` in `workspace` and decodes the
/// answer as `T`.
///
/// # Errors
///
/// Returns an error when the evaluation fails or the answer has another
/// shape.
pub fn run<T: DeserializeOwned>(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  query: &str,
  args: &impl Serialize,
  run: &Run,
) -> Result<T, EvalError> {
  let expression = expression(query, target, args);
  let value = backend.eval(&expression, &workspace.context, run)?;
  serde_json::from_value(value).map_err(|cause| {
    EvalError::Output {
      command: "the answer to a query".to_owned(),
      cause,
    }
  })
}

/// Keeps up to [`MAX_RENDERED`] characters and appends `…` if truncated.
#[must_use]
pub fn cap(text: String) -> String {
  if text.chars().count() <= MAX_RENDERED {
    return text;
  }
  let mut cut = text.chars().take(MAX_RENDERED).collect::<String>();
  cut.push('…');
  cut
}

/// The configurations of the workspace ([`crate::target::configurations`]).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConfigurationsQuery {
  /// `[eval] configuration`.
  pub configured: Option<String>,
  /// The host name ([`crate::target::host_name`]).
  pub host:       Option<String>,
  pub user:       Option<String>,
}

impl Query for ConfigurationsQuery {
  type Output = crate::target::Configurations;

  const HEAVY: bool = false;
  const PERSIST: bool = true;
  const KIND: &'static str = "configurations";

  fn identity(&self) -> String {
    format!("{:?} {:?} {:?}", self.configured, self.host, self.user)
  }

  fn key_digest(&self) -> Digest {
    hash_key(&(Self::KIND, &self.configured, &self.host, &self.user))
  }

  fn evaluate(
    &self,
    backend: &NixCli,
    workspace: &Workspace,
    run: &Run,
  ) -> Result<Self::Output, EvalError> {
    crate::target::configurations(
      backend,
      workspace,
      self.configured.as_deref(),
      self.host.as_deref(),
      self.user.as_deref(),
      run,
    )
  }
}

// Extra fields guide evaluation but do not participate in cache identity.
macro_rules! target_query {
  ($(
    $(#[$doc:meta])*
    $name:ident = $function:path, $kind:literal, heavy = $heavy:literal, persist = $persist:literal, $output:ty {
      $($(#[$field_doc:meta])* $field:ident: $type:ty,)*
      $(; $($(#[$extra_doc:meta])* $extra:ident: $extra_type:ty,)*)?
    }
  )*) => {$(
    $(#[$doc])*
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct $name {
      pub target: Target,
      $($(#[$field_doc])* pub $field: $type,)*
      $($($(#[$extra_doc])* pub $extra: $extra_type,)*)?
    }

    impl Query for $name {
      type Output = $output;

      const HEAVY: bool = $heavy;
      const PERSIST: bool = $persist;
      const KIND: &'static str = $kind;

      fn identity(&self) -> String {
        [self.target.configuration.id() $(, self.$field.join("."))*].join(" ")
      }

      fn key_digest(&self) -> Digest {
        hash_key(&(
          Self::KIND,
          &self.target.configuration
          $(, &self.$field)*
        ))
      }

      fn evaluate(
        &self,
        backend: &NixCli,
        workspace: &Workspace,
        run: &Run,
      ) -> Result<Self::Output, EvalError> {
        $function(
          backend,
          workspace,
          &self.target,
          $(&self.$field,)*
          $($(&self.$extra,)*)?
          run,
        )
      }
    }
  )*};
}

target_query! {
  /// Every option of a configuration ([`options::option_tree`]).
  OptionTreeQuery = options::option_tree, "option-tree", heavy = true, persist = true, options::OptionTree {
    ;
    /// Skip options excluded by the previous query. This hint does
    /// not affect the cache key.
    excluded: Vec<String>,
  }

  /// The names of a package set ([`packages::package_names`]).
  PackageNamesQuery = packages::package_names, "package-names", heavy = false, persist = true,
  packages::PackageNames {}

  /// One package in detail ([`packages::package_detail`]).
  PackageDetailQuery = packages::package_detail, "package-detail", heavy = false, persist = false,
  packages::PackageDetail {
    /// The package's path inside `pkgs`.
    path: Vec<String>,
  }

  /// The module graph ([`graph::module_graph`]).
  ModuleGraphQuery = graph::module_graph, "module-files", heavy = true, persist = true, graph::ModuleGraph {}

  /// The names a configuration passes its modules
  /// ([`arguments::module_arguments`]).
  ModuleArgumentsQuery = arguments::module_arguments, "module-arguments", heavy = false, persist = true,
  arguments::ModuleArguments {}

  /// Evaluation diagnostics for a rebuild ([`diagnostics::diagnostics`]).
  DiagnosticsQuery = diagnostics::diagnostics, "diagnostics", heavy = true, persist = true,
  diagnostics::Diagnostics {}

  /// The version of one package ([`packages::package_version`]).
  PackageVersionQuery = packages::package_version, "package-version", heavy = false, persist = false,
  Option<String> {
    path: Vec<String>,
  }
}

/// One option in detail ([`options::option_detail`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OptionDetailQuery {
  pub target:        Target,
  pub template_path: Vec<String>,
  pub instance_path: Option<Vec<String>>,
}

impl Query for OptionDetailQuery {
  type Output = options::OptionDetail;

  const HEAVY: bool = false;
  const PERSIST: bool = false;
  const KIND: &'static str = "option-detail";

  fn identity(&self) -> String {
    let path = self.instance_path.as_deref().unwrap_or(&self.template_path);
    format!("{} {}", self.target.configuration.id(), path.join("."))
  }

  fn key_digest(&self) -> Digest {
    hash_key(&(
      Self::KIND,
      &self.target.configuration,
      &self.template_path,
      &self.instance_path,
    ))
  }

  fn evaluate(
    &self,
    backend: &NixCli,
    workspace: &Workspace,
    run: &Run,
  ) -> Result<Self::Output, EvalError> {
    options::option_detail(
      backend,
      workspace,
      &self.target,
      &self.template_path,
      self.instance_path.as_deref(),
      run,
    )
  }
}
