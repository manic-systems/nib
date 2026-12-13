//! Standalone Bash linting without executing the script.

use std::{
  collections::VecDeque,
  path::PathBuf,
  sync::{Arc, Mutex},
  time::Duration,
};

use crate::{
  Cancel,
  Limits,
  Run,
  lock,
  process::{Invocation, resolve},
};

/// The executable selected for this lint pass.
pub struct ShellCheck(PathBuf);

struct Entry {
  binary: PathBuf,
  input:  String,
  json:   Arc<str>,
}

// Serialise misses across editor workers. Entries include the entire
// generated environment, so changing an output or a hook invalidates them.
static CACHE: Mutex<VecDeque<Entry>> = Mutex::new(VecDeque::new());

impl ShellCheck {
  /// Resolves `NIB_SHELLCHECK` when set, otherwise searches `PATH` then
  /// the packaged fallback. Returns `None` if resolution fails.
  #[must_use]
  pub fn discover() -> Option<Self> {
    if let Ok(binary) = std::env::var("NIB_SHELLCHECK") {
      return resolve(&binary).map(Self);
    }
    resolve("shellcheck")
      .or_else(|| option_env!("NIB_SHELLCHECK_FALLBACK").and_then(resolve))
      .map(Self)
  }

  /// Checks Bash input with a two-second timeout and no user configuration.
  ///
  /// Returns nonempty `json1` output even when findings cause a nonzero
  /// exit. Returns `None` for stale or cancelled requests, process errors
  /// or empty output. Small results are cached by executable path and input.
  ///
  /// # Panics
  ///
  /// Panics if a pipe thread cannot start.
  #[must_use]
  pub fn check(
    &self,
    input: &str,
    cancel: &Cancel,
    current: impl Fn() -> bool,
  ) -> Option<Arc<str>> {
    if cancel.is_cancelled() || !current() {
      return None;
    }
    let mut cache = lock(&CACHE);
    if cancel.is_cancelled() || !current() {
      return None;
    }
    if let Some(entry) = cache
      .iter()
      .find(|e| e.binary == self.0 && e.input == input)
    {
      return Some(Arc::clone(&entry.json));
    }
    let output = Invocation {
      program: self.0.clone(),
      arg0:    None,
      args:    ["--norc", "--shell=bash", "--format=json1", "-"]
        .map(String::from)
        .into(),
      env:     Vec::new(),
      cwd:     None,
    }
    .output_with_input(
      &Run {
        cancel: cancel.clone(),
        limits: Limits {
          timeout:       Duration::from_secs(2),
          max_memory_mb: None,
        },
      },
      Some(input),
    )
    .ok()?;
    if output.stdout.is_empty() {
      return None;
    }
    let json: Arc<str> = output.stdout.into();
    if input.len() + json.len() <= 32 * 1024 {
      cache.truncate(127);
      cache.push_front(Entry {
        binary: self.0.clone(),
        input:  input.to_owned(),
        json:   Arc::clone(&json),
      });
    }
    drop(cache);
    Some(json)
  }
}
