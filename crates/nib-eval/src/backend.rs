use std::{
  ffi::{OsStr, OsString},
  path::{Path, PathBuf},
  sync::OnceLock,
};

use crate::{
  EvalError,
  EvalFailure,
  HashOutcome,
  Implementation,
  Kind,
  builtins::{self, Builtins, Source},
  eval::{self, Context},
  hash,
  inputs::{self, FixedPin, LookupAnswer},
  key,
  process::{self, Invocation, Limits, Run},
};

/// Runs queries in separate processes using the configured Nix binary.
#[derive(Clone, Debug)]
pub struct NixCli {
  // Run as found, so a multi-call binary sees the name it was called by.
  binary:         PathBuf,
  // Identifies the binary in the cache key: a profile switch that points
  // the same `PATH` entry at another Nix changes it.
  canonical:      PathBuf,
  limits:         Limits,
  // Detected with `--version` on first use, or seeded from the cache.
  implementation: OnceLock<Implementation>,
}

impl NixCli {
  /// Finds `binary`, without running it.
  ///
  /// # Errors
  ///
  /// Returns [`EvalError::NotFound`] when `binary` does not resolve to an
  /// executable.
  pub fn new(binary: &str, limits: Limits) -> Result<Self, EvalError> {
    let resolved = process::resolve(binary).ok_or_else(|| {
      EvalError::NotFound {
        binary: binary.to_owned(),
      }
    })?;
    let canonical = resolved.canonicalize().unwrap_or_else(|_| resolved.clone());
    Ok(Self {
      binary: resolved,
      canonical,
      limits,
      implementation: OnceLock::new(),
    })
  }

  /// Uses `implementation`, such as one read from the cache, instead of
  /// running `--version`.
  #[must_use]
  pub fn with_implementation(self, implementation: Implementation) -> Self {
    Self {
      implementation: OnceLock::from(implementation),
      ..self
    }
  }

  /// Returns the canonical binary path, falling back to the path found.
  #[must_use]
  pub fn canonical(&self) -> &Path {
    &self.canonical
  }

  // Classic commands work without the `nix-command` feature.
  fn instantiate(
    &self,
    args: Vec<String>,
    env: Vec<(&'static str, OsString)>,
  ) -> Result<Invocation, EvalError> {
    self.multicall("nix-instantiate", args, env)
  }

  // Nix dispatches on argv[0]. Fall back to setting it when the link is
  // missing.
  pub(crate) fn multicall(
    &self,
    name: &'static str,
    args: Vec<String>,
    env: Vec<(&'static str, OsString)>,
  ) -> Result<Invocation, EvalError> {
    let sibling = [&self.binary, &self.canonical]
      .into_iter()
      .map(|binary| binary.with_file_name(name))
      .find(|sibling| sibling.is_file());
    if let Some(sibling) = sibling {
      return Ok(Invocation {
        program: sibling,
        arg0: None,
        args,
        env,
        cwd: None,
      });
    }
    if cfg!(unix) {
      Ok(Invocation {
        program: self.binary.clone(),
        arg0: Some(name),
        args,
        env,
        cwd: None,
      })
    } else {
      Err(EvalError::NoInstantiate {
        binary: self.binary.clone(),
      })
    }
  }

  fn direct(&self, args: Vec<String>) -> Invocation {
    Invocation {
      program: self.binary.clone(),
      arg0: None,
      args,
      env: Vec::new(),
      cwd: None,
    }
  }

  fn probe(&self) -> Run {
    Run {
      limits: self.limits,
      ..Run::default()
    }
  }

  // Builtin and path probes need neither the daemon nor a writable store.
  fn eval_json(
    &self,
    expression: &str,
    features: &[String],
    env: Vec<(&'static str, OsString)>,
  ) -> Result<(String, String), EvalError> {
    let mut args = vec!["--store".to_owned(), "dummy://".to_owned()];
    if !features.is_empty() {
      args.push("--extra-experimental-features".to_owned());
      args.push(features.join(" "));
    }
    args.extend(["--eval", "--strict", "--json", "--expr", expression].map(str::to_owned));
    let invocation = self.instantiate(args, env)?;
    let output = invocation.run(&self.probe())?;
    Ok((invocation.display(), output))
  }

  // Skip iets here. It forwards unknown commands to another implementation.
  fn dump(&self, kind: Kind) -> Option<Vec<builtins::Builtin>> {
    if !matches!(kind, Kind::CppNix | Kind::Lix) {
      return None;
    }
    let invocation = self.direct(vec!["__dump-language".to_owned()]);
    // The dump is an undocumented command: when it fails or changes shape,
    // the names from `attrNames` are still right.
    let output = invocation.run(&self.probe()).ok()?;
    builtins::parse_dump(&output).ok()
  }

  /// Identifies the binary and its configuration without starting a process.
  ///
  /// See [`crate::key`] for limitations. Workspace queries and input lookups
  /// must also account for their own inputs.
  pub fn cache_key(&self) -> String {
    key::cache_key(&self.canonical, &|name| std::env::var_os(name))
  }

  /// Detects the implementation once from `--version` unless supplied.
  ///
  /// # Errors
  ///
  /// Fails if the command fails or its first line is blank.
  pub fn implementation(&self) -> Result<&Implementation, EvalError> {
    if let Some(implementation) = self.implementation.get() {
      return Ok(implementation);
    }
    let version = self.direct(vec!["--version".to_owned()]);
    let output = version.run(&self.probe())?;
    let implementation = Implementation::parse(&output).ok_or_else(|| {
      EvalError::NoVersion {
        command: version.display(),
      }
    })?;
    Ok(self.implementation.get_or_init(|| implementation))
  }

  /// Probes builtin attributes and globals, adding documentation when
  /// available.
  ///
  /// # Errors
  ///
  /// Fails if version detection fails or either name probe fails or
  /// returns malformed JSON data.
  pub fn builtins(&self) -> Result<Builtins, EvalError> {
    let documented = self.dump(self.implementation()?.kind);
    let source = if documented.is_some() {
      Source::DumpAndAttrNames
    } else {
      Source::AttrNames
    };
    let documented = documented.unwrap_or_default();
    // The features the dump enabled are enabled here too, so the names and
    // globals describe the same language.
    let features = Builtins::experimental_features(&documented);
    let (command, output) = self.eval_json("builtins.attrNames builtins", &features, Vec::new())?;
    let names =
      builtins::parse_attr_names(&output).map_err(|cause| EvalError::Output { command, cause })?;
    let all = builtins::merge(documented, names);
    let names = all
      .iter()
      .map(|builtin| builtin.name.clone())
      .collect::<Vec<_>>();
    let probe = builtins::globals_probe(&builtins::globals_candidates(&names));
    let (command, output) = self.eval_json(&probe, &features, Vec::new())?;
    let globals = builtins::parse_globals_probe(&output)
      .map_err(|cause| EvalError::Output { command, cause })?;
    Ok(Builtins {
      builtins: all,
      globals,
      source,
    })
  }

  /// Returns whether the parser accepts pipe operators under the user's
  /// configuration, or `None` when the probe is inconclusive.
  pub fn pipe_operators(&self) -> Option<bool> {
    // Passing a feature flag would mask the user's setting.
    let args = [
      "--store",
      "dummy://",
      "--eval",
      "--expr",
      builtins::PIPE_PROBE,
    ]
    .map(str::to_owned)
    .to_vec();
    let invocation = self.instantiate(args, Vec::new()).ok()?;
    builtins::parse_pipe_probe(&invocation.run(&self.probe()))
  }

  /// Reads the effective lookup path and computes fixed pin paths offline.
  ///
  /// Cache keys must include `nix_path` and the pins as well as
  /// [`Self::cache_key`]. Pass `None` to unset `NIX_PATH`.
  ///
  /// # Errors
  ///
  /// Fails if the probe fails or its output cannot be decoded.
  pub fn lookup(
    &self,
    nix_path: Option<&OsStr>,
    fixed: &[FixedPin],
  ) -> Result<LookupAnswer, EvalError> {
    // The child sees exactly this `NIX_PATH`, so the answer matches the key.
    let env = nix_path.map_or_else(Vec::new, |value| vec![("NIX_PATH", value.to_owned())]);
    let (command, output) = self.eval_json(&inputs::lookup_expression(fixed), &[], env)?;
    serde_json::from_str::<LookupAnswer>(&output)
      .map_err(|cause| EvalError::Output { command, cause })
  }

  /// Fetches one locked tree into the store and returns its path.
  ///
  /// `builtins.fetchTree` may access the network. It takes the locked
  /// attributes directly, without evaluating the flake or its other inputs.
  ///
  /// # Errors
  ///
  /// Fails on process or fetch errors, timeout, cancellation or invalid output.
  pub fn fetch_tree(
    &self,
    locked: &serde_json::Map<String, serde_json::Value>,
    run: &Run,
  ) -> Result<PathBuf, EvalError> {
    let expression = format!(
      "(builtins.fetchTree {}).outPath",
      eval::json_literal(locked)
    );
    let args = [
      "--read-write-mode",
      "--extra-experimental-features",
      "flakes",
      "--eval",
      "--json",
      "--expr",
      &expression,
    ]
    .map(str::to_owned)
    .to_vec();
    let invocation = self.instantiate(args, Vec::new())?;
    let output = invocation.run(run)?;
    serde_json::from_str::<String>(&output)
      .map(PathBuf::from)
      .map_err(|cause| {
        EvalError::Output {
          command: invocation.display(),
          cause,
        }
      })
  }

  /// Evaluates `expression` strictly to JSON under [`crate::eval`] rules.
  ///
  /// # Errors
  ///
  /// Returns [`EvalError::Evaluation`] for a reported Nix error. Also fails
  /// on detection or process errors, timeout, cancellation or invalid JSON.
  pub fn eval(
    &self,
    expression: &str,
    context: &Context,
    run: &Run,
  ) -> Result<serde_json::Value, EvalError> {
    let kind = self.implementation()?.kind;
    let args = eval::arguments(kind, expression, context);
    let mut invocation = if kind == Kind::Iets {
      self.direct(args)
    } else {
      self.instantiate(args, Vec::new())?
    };
    invocation.cwd.clone_from(&context.dir);
    let output = invocation.output(run)?;
    eval::read_output(&invocation.display(), &output)
  }

  /// Evaluates `functions` in order, applying each to `{ target }` (evaluated
  /// from the expression `target`) and invoking `answer` as each JSON line
  /// arrives.
  ///
  /// Stops at the first function that fails. CppNix and Lix evaluate `target`
  /// once across all functions.
  ///
  /// # Errors
  ///
  /// Fails as [`Self::eval`] does when the next function after the last
  /// delivered answer errors.
  pub fn eval_each(
    &self,
    target: &str,
    functions: &[String],
    context: &Context,
    run: &Run,
    answer: &mut dyn FnMut(serde_json::Value),
  ) -> Result<(), EvalError> {
    let kind = self.implementation()?.kind;
    if kind == Kind::Iets {
      for function in functions {
        answer(self.eval(
          &format!("({function}) {{ target = {target}; }}"),
          context,
          run,
        )?);
      }
      return Ok(());
    }
    let args = eval::batch_arguments(kind, target, functions, context);
    let mut invocation = self.instantiate(args, Vec::new())?;
    invocation.cwd.clone_from(&context.dir);
    let mut invalid = None;
    let mut answers = 0;
    let output = invocation.lines(run, &mut |line| {
      if invalid.is_some() {
        return;
      }
      match serde_json::from_str(&String::from_utf8_lossy(&line)) {
        Ok(value) => {
          answers += 1;
          answer(value);
        },
        Err(cause) => invalid = Some(cause),
      }
    })?;
    let command = invocation.display();
    if let Some(cause) = invalid {
      return Err(EvalError::Output { command, cause });
    }
    if !output.success || answers < functions.len() {
      return Err(eval::failed(&command, &output));
    }
    Ok(())
  }

  /// Evaluates every one of `functions` as [`Self::eval_each`] does, answering
  /// each that fails with its failure.
  ///
  /// # Errors
  ///
  /// Fails on detection or process errors, timeout, cancellation or invalid
  /// JSON.
  pub fn eval_all(
    &self,
    target: &str,
    functions: &[String],
    context: &Context,
    run: &Run,
  ) -> Result<Vec<Result<serde_json::Value, EvalFailure>>, EvalError> {
    let mut answers = Vec::with_capacity(functions.len());
    while answers.len() < functions.len() {
      let end = functions.len().min(answers.len() + eval::BATCH_SIZE);
      let rest = &functions[answers.len()..end];
      let result = self.eval_each(target, rest, context, run, &mut |value| {
        answers.push(Ok(value));
      });
      match result {
        Ok(()) => {},
        Err(EvalError::Evaluation(failure)) if answers.len() < end => answers.push(Err(failure)),
        Err(error) => return Err(error),
      }
    }
    Ok(answers)
  }

  /// Builds a fixed-output derivation and reads any hash mismatch.
  ///
  /// The build may fetch sources.
  ///
  /// # Errors
  ///
  /// Fails on detection, evaluation or process errors, including timeout
  /// and cancellation, or a build failure without a recognised mismatch.
  pub fn fixed_output_hash(
    &self,
    expression: &str,
    context: &Context,
    run: &Run,
  ) -> Result<HashOutcome, EvalError> {
    let kind = self.implementation()?.kind;
    let args = hash::arguments(kind, expression, context);
    let mut invocation = self.multicall("nix-build", args, Vec::new())?;
    invocation.cwd.clone_from(&context.dir);
    let output = invocation.output(run)?;
    hash::read_output(&invocation.display(), &output)
  }
}
