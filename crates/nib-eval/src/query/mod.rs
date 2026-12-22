//! Configuration queries returning typed JSON data.
//!
//! Each Nix function receives the normalised target, a bounded value
//! printer and JSON arguments. Strict evaluation forces the entire result.

pub mod arguments;
pub mod diagnostics;
pub mod graph;
pub mod instances;
pub mod options;
pub mod packages;
pub mod values;

use std::sync::LazyLock;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use crate::{
  EvalError,
  EvalFailure,
  NixCli,
  Run,
  cache::{Digest, hash_key},
  eval::json_literal,
  session::Query,
  target::{Instance, Target},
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
    instances::INSTANCES_NIX,
    options::OPTIONS_NIX,
    options::OPTION_NIX,
    packages::PACKAGES_NIX,
    packages::PACKAGE_NIX,
    packages::VERSIONS_NIX,
    values::VALUE_NIX,
    crate::bindings::CONTEXT_NIX,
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
    "({query}) {{ target = {}; render = ({RENDER_NIX}).full; args = {}; }}",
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
  decode(value)
}

pub(crate) fn decode<T: DeserializeOwned>(value: Value) -> Result<T, EvalError> {
  serde_json::from_value(value).map_err(|cause| {
    EvalError::Output {
      command: "the answer to a query".to_owned(),
      cause,
    }
  })
}

/// How many times a [`Script`] is evaluated again after an error.
pub const MAX_RETRIES: usize = 16;

/// A query that one script answers, so that several about the same target can
/// share a process.
pub trait Script: Query + Clone {
  /// The function of the target, printer and arguments.
  const SOURCE: &'static str;

  fn args(&self) -> Value {
    Value::Null
  }

  /// # Errors
  ///
  /// Fails if the JSON value does not match the expected answer schema.
  fn decode(&self, value: Value) -> Result<Self::Output, EvalError> {
    decode(value)
  }

  /// Changes the arguments to avoid `failure`, returning whether it can.
  fn recover(&mut self, _failure: &EvalFailure) -> bool {
    false
  }

  /// Returns a Nix function of `{ target }` that applies this query to the
  /// sub-target selected by `target`.
  #[must_use]
  fn function(&self, target: &str) -> String {
    format!(
      "{{ target }}: ({}) {{ target = {target}; render = ({RENDER_NIX}).full; args = {}; }}",
      Self::SOURCE,
      json_literal(&self.args())
    )
  }
}

fn evaluate<Q: Script>(
  query: &Q,
  target: &Target,
  backend: &NixCli,
  workspace: &Workspace,
  run_with: &Run,
) -> Result<Q::Output, EvalError> {
  let mut query = query.clone();
  let mut retries = 0;
  loop {
    let result = run(
      backend,
      workspace,
      target,
      Q::SOURCE,
      &query.args(),
      run_with,
    );
    match result {
      Ok(value) => return query.decode(value),
      Err(EvalError::Evaluation(failure)) if retries < MAX_RETRIES && query.recover(&failure) => {
        retries += 1;
      },
      Err(error) => return Err(error),
    }
  }
}

// Excludes the innermost failing item not yet excluded; if an already-excluded
// item's enclosing parent still fails, the parent is excluded next.
pub(crate) fn exclude(excluded: &mut Vec<String>, failure: &EvalFailure, context: &str) -> bool {
  let culprit = failure
    .trace
    .iter()
    .filter_map(|frame| frame.message.strip_prefix(context))
    .find(|name| !excluded.iter().any(|known| known == name));
  let found = culprit.is_some();
  excluded.extend(culprit.map(str::to_owned));
  found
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
  /// `[eval] configurations`.
  pub configured: Vec<String>,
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
      &self.configured,
      self.host.as_deref(),
      self.user.as_deref(),
      run,
    )
  }
}

macro_rules! target_query {
  ($(
    $(#[$doc:meta])*
    $name:ident = $function:path, $kind:literal, heavy = $heavy:literal, persist = $persist:literal, interactive = $interactive:literal, $output:ty {
      $($(#[$field_doc:meta])* $field:ident: $type:ty,)*
    }
  )*) => {$(
    $(#[$doc])*
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct $name {
      pub target: Target,
      $($(#[$field_doc])* pub $field: $type,)*
    }

    impl Query for $name {
      type Output = $output;

      const HEAVY: bool = $heavy;
      const PERSIST: bool = $persist;
      const INTERACTIVE: bool = $interactive;
      const KIND: &'static str = $kind;

      fn identity(&self) -> String {
        [self.target.id() $(, self.$field.join("."))*].join(" ")
      }

      fn key_digest(&self) -> Digest {
        hash_key(&(
          Self::KIND,
          self.target.key()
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
          run,
        )
      }
    }
  )*};
}

// Extra fields guide evaluation but do not participate in cache identity.
macro_rules! script_query {
  ($(
    $(#[$doc:meta])*
    $name:ident = $kind:literal, $output:ty {
      $($(#[$extra_doc:meta])* $extra:ident: $extra_type:ty,)*
    }
  )*) => {$(
    $(#[$doc])*
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct $name {
      pub target: Target,
      $($(#[$extra_doc])* pub $extra: $extra_type,)*
    }

    impl From<Target> for $name {
      fn from(target: Target) -> Self {
        Self { target, $($extra: <$extra_type>::default(),)* }
      }
    }

    impl Query for $name {
      type Output = $output;

      const HEAVY: bool = true;
      const PERSIST: bool = true;
      const KIND: &'static str = $kind;

      fn identity(&self) -> String {
        self.target.id()
      }

      fn key_digest(&self) -> Digest {
        hash_key(&(Self::KIND, self.target.key()))
      }

      fn evaluate(
        &self,
        backend: &NixCli,
        workspace: &Workspace,
        run: &Run,
      ) -> Result<Self::Output, EvalError> {
        evaluate(self, &self.target, backend, workspace, run)
      }
    }
  )*};
}

script_query! {
  /// Every option of a configuration.
  OptionTreeQuery = "option-tree", options::OptionTree {
    /// Leave out options that failed before. This hint does not affect the
    /// cache key.
    excluded: Vec<String>,
    /// Leave out the messages of removed options.
    without_removed: bool,
  }

  /// The names of a package set.
  PackageNamesQuery = "package-names", packages::PackageNames {}

  /// The module graph.
  ModuleGraphQuery = "module-files", graph::ModuleGraph {}

  /// The names a configuration passes its modules.
  ModuleArgumentsQuery = "module-arguments", nib_analysis::types::ModuleArguments {}

  /// The configurations of other module systems inside this one.
  InstancesQuery = "instances", Vec<Instance> {
    /// Leave out options that failed before.
    excluded: Vec<String>,
  }
}

target_query! {
  /// One package in detail ([`packages::package_detail`]).
  PackageDetailQuery = packages::package_detail, "package-detail", heavy = false, persist = false, interactive = true,
  packages::PackageDetail {
    /// The package's path inside `pkgs`.
    path: Vec<String>,
  }

  /// Evaluation diagnostics for a rebuild ([`diagnostics::diagnostics`]).
  DiagnosticsQuery = diagnostics::diagnostics, "diagnostics", heavy = true, persist = true, interactive = false,
  diagnostics::Diagnostics {}

  /// The version of one package ([`packages::package_version`]).
  PackageVersionQuery = packages::package_version, "package-version", heavy = false, persist = false, interactive = false,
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
  const INTERACTIVE: bool = true;
  const KIND: &'static str = "option-detail";

  fn identity(&self) -> String {
    let path = self.instance_path.as_deref().unwrap_or(&self.template_path);
    format!("{} {}", self.target.id(), path.join("."))
  }

  fn key_digest(&self) -> Digest {
    hash_key(&(
      Self::KIND,
      self.target.key(),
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
