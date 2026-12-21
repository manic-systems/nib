//! Nix evaluation and workspace input discovery.
//!
//! Queries run in separate processes under [limits](Limits). Evaluation
//! reads the workspace directly. Import from derivation is opt-in and
//! can trigger builds. [Sessions](session) serve cached answers while
//! a worker refreshes them.

mod backend;
pub mod builtins;
mod cache;
pub mod environment;
mod error;
pub mod eval;
pub mod failure;
pub mod fingerprint;
pub mod hash;
mod implementation;
pub mod inputs;
pub mod key;
pub mod process;
pub mod query;
pub mod session;
pub mod shellcheck;
pub mod snapshot;
pub use nib_analysis::store;
pub mod target;
#[cfg(test)] mod testing;
pub mod workspace;

use std::{
  path::PathBuf,
  sync::{Mutex, MutexGuard, PoisonError},
};

pub use backend::NixCli;
pub use builtins::{Builtin, Builtins, Source};
use cache::Cached;
pub use cache::{Cache, Digest, hash_key};
pub use error::EvalError;
pub use eval::Context;
pub use failure::{EvalFailure, Frame, Position};
pub use hash::HashOutcome;
pub use implementation::{Implementation, Kind};
pub use inputs::{
  Discovery,
  InputSource,
  LookupEntry,
  NixUse,
  Reason,
  TackPins,
  Unresolved,
  discover_inputs,
  discover_inputs_in,
  fetch_input,
};
use nib_analysis::config::EvalSection;
pub use process::{Cancel, Limits, Run};

/// Set this variable to `0` to make [`enabled`] return `false`.
pub const DISABLE_VARIABLE: &str = "NIB_EVAL";

const BUILTINS: &str = "builtins";

/// Whether `section` enables evaluation and `NIB_EVAL` permits it.
#[must_use]
pub fn enabled(section: &EvalSection) -> bool {
  enabled_in(section, &|name| std::env::var_os(name))
}

/// [`enabled`] with the environment read from `env`.
#[must_use]
pub fn enabled_in(section: &EvalSection, env: key::Environment<'_>) -> bool {
  section.enable && env(DISABLE_VARIABLE).is_none_or(|value| value != "0")
}

/// Where a [`Resolution`] came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Origin {
  /// Builtins queried from a Nix binary or read from its cache.
  Detected {
    binary:         PathBuf,
    /// Its implementation.
    implementation: Implementation,
    /// Whether the answer came from the cache.
    cached:         bool,
  },
  /// Static builtins selected without querying Nix.
  Disabled,
  /// The query failed. See [`Resolution::warning`].
  Fallback,
}

/// The builtins to analyse with, and how they were found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Resolution {
  pub builtins:       Builtins,
  /// Where they came from.
  pub origin:         Origin,
  /// Warning to show once when a failed query forced the static fallback.
  pub warning:        Option<String>,
  /// Explicit pipe setting or probe result, if known.
  pub pipe_operators: Option<bool>,
}

impl Resolution {
  /// Uses static builtins and the configured pipe setting without running Nix.
  #[must_use]
  pub fn fixed(section: &EvalSection) -> Self {
    Self {
      builtins:       static_builtins(),
      origin:         Origin::Disabled,
      warning:        None,
      pipe_operators: section.pipe_operators,
    }
  }

  /// Accepts pipe operators unless explicitly disabled or rejected by Nix.
  ///
  /// An inconclusive probe should not cause a false syntax error.
  #[must_use]
  pub fn pipe_operators_enabled(&self) -> bool {
    self.pipe_operators.unwrap_or(true)
  }
}

/// Returns nib's static builtins and globals, those of CppNix 2.36 with the
/// `flakes` feature.
#[must_use]
pub fn static_builtins() -> Builtins {
  Builtins {
    builtins: nib_analysis::default_builtins()
      .into_iter()
      .map(|name| {
        Builtin {
          name,
          ..Builtin::default()
        }
      })
      .collect(),
    globals:  nib_analysis::default_globals(),
    source:   Source::Static,
  }
}

/// Resolves builtins and globals, falling back to [`static_builtins`].
///
/// Disabled evaluation and cache hits start no process. A failed query
/// sets [`Resolution::warning`].
#[must_use]
pub fn resolve_builtins(section: &EvalSection, cache: Option<&Cache>) -> Resolution {
  if !enabled(section) {
    return Resolution::fixed(section);
  }
  match query(section, cache) {
    Ok((builtins, origin, probed)) => {
      Resolution {
        builtins,
        origin,
        warning: None,
        pipe_operators: section.pipe_operators.or(probed),
      }
    },
    Err(error) => {
      Resolution {
        builtins:       static_builtins(),
        origin:         Origin::Fallback,
        warning:        Some(format!(
          "cannot read builtins from `{}`. Using Nix 2.36 defaults. {}",
          section.binary,
          error_chain(&error)
        )),
        pipe_operators: section.pipe_operators,
      }
    },
  }
}

fn query(
  section: &EvalSection,
  cache: Option<&Cache>,
) -> Result<(Builtins, Origin, Option<bool>), EvalError> {
  let backend = NixCli::new(&section.binary, Limits::from_config(section))?;
  let key = hash_key(&backend.cache_key());
  let (cached, hit) = Cache::or_compute(cache, None, BUILTINS, &key, || {
    Ok::<_, EvalError>(Cached {
      builtins:       backend.builtins()?,
      implementation: backend.implementation()?.clone(),
      pipe_operators: backend.pipe_operators(),
    })
  })?;
  let origin = Origin::Detected {
    binary:         backend.canonical().to_owned(),
    implementation: cached.implementation,
    cached:         hit,
  };
  Ok((cached.builtins, origin, cached.pipe_operators))
}

// The guarded state is consistent between statements, even after a panic.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns `error` with its sources, joined by `: `.
#[must_use]
pub fn error_chain(error: &dyn std::error::Error) -> String {
  let mut message = error.to_string();
  let mut source = error.source();
  while let Some(cause) = source {
    message.push_str(": ");
    message.push_str(&cause.to_string());
    source = cause.source();
  }
  message
}

#[cfg(test)]
mod tests {
  use nib_test::Scratch;

  use super::*;

  #[test]
  fn falls_back_with_a_warning() {
    let missing = EvalSection {
      binary: "nib-surely-no-such-nix".to_owned(),
      ..EvalSection::default()
    };
    let resolution = resolve_builtins(&missing, None);
    assert_eq!(resolution.origin, Origin::Fallback);
    assert_eq!(resolution.builtins, static_builtins());
    assert!(
      resolution
        .warning
        .is_some_and(|warning| warning.contains("nib-surely-no-such-nix"))
    );
    let disabled = EvalSection {
      enable: false,
      ..EvalSection::default()
    };
    let resolution = resolve_builtins(&disabled, None);
    assert_eq!(resolution.origin, Origin::Disabled);
    assert_eq!(resolution.warning, None);
  }

  // Any invocation leaves a marker and fails, exposing even a version probe.
  #[cfg(unix)]
  #[test]
  fn cache_hit_runs_nothing() {
    let scratch = Scratch::new();
    let dir = scratch.path();
    let marker = dir.join("ran");
    let script = format!(
      r"#!/bin/sh
touch '{}'
exit 1
",
      marker.display()
    );
    let binary = scratch.programs("bin", &["nix"], &script);
    let section = EvalSection {
      binary: binary.display().to_string(),
      ..EvalSection::default()
    };
    let backend = NixCli::new(&section.binary, Limits::default());
    assert!(backend.is_ok(), "{backend:?}");
    let Ok(backend) = backend else { return };
    let cached = Cached {
      implementation: Implementation {
        kind:   Kind::Lix,
        banner: "nix (Lix, like Nix) 9.9".to_owned(),
      },
      builtins:       Builtins {
        builtins: vec![Builtin {
          name: "fromCache".to_owned(),
          ..Builtin::default()
        }],
        globals:  vec!["fromCache".to_owned()],
        source:   Source::AttrNames,
      },
      pipe_operators: Some(false),
    };
    let cache = Cache::new(dir.join("cache"));
    let key = hash_key(&backend.cache_key());
    assert!(cache.store(None, BUILTINS, &key, &cached).is_ok());
    let resolution = resolve_builtins(&section, Some(&cache));
    assert!(!marker.exists(), "the binary was run");
    assert_eq!(resolution.warning, None);
    assert_eq!(resolution.builtins, cached.builtins);
    assert!(matches!(
      &resolution.origin,
      Origin::Detected { cached: true, implementation, .. }
        if *implementation == cached.implementation
    ));
    let resolution = resolve_builtins(&section, Some(&Cache::new(dir.join("x"))));
    assert!(marker.exists());
    assert_eq!(resolution.origin, Origin::Fallback);
  }
}
