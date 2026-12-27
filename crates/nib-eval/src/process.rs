//! Child processes with filtered environments, timeouts and cancellation.

use std::{
  ffi::OsString,
  io::{BufRead as _, BufReader, Read as _, Write as _},
  path::{Path, PathBuf},
  process::{Child, ChildStdout, Command, Stdio},
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
  },
  thread,
  time::{Duration, Instant},
};

use nib_config::EvalSection;

use crate::EvalError;

/// The time limit when `[eval] timeout-seconds` is unset.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for explicit input fetches and fixed-output builds.
pub const FETCH_TIMEOUT: Duration = Duration::from_mins(30);

/// Default timeout for heavy queries such as option tree evaluation.
pub const HEAVY_TIMEOUT: Duration = Duration::from_secs(120);

/// The memory limit, in MiB, when `[eval] max-memory-mb` is unset.
pub const DEFAULT_MAX_MEMORY_MB: u64 = 2048;

/// Environment variables inherited by child processes.
///
/// Keeps Nix configuration and store selection. Queries supply lookup
/// paths explicitly through `-I` or [`Invocation::env`].
pub const PASSED_ENVIRONMENT: &[&str] = &[
  "HOME",
  "NIX_CONFIG",
  "NIX_CONF_DIR",
  "NIX_REMOTE",
  "NIX_USER_CONF_FILES",
  "PATH",
  "TMPDIR",
  "USER",
  "XDG_CACHE_HOME",
  "XDG_CONFIG_DIRS",
  "XDG_CONFIG_HOME",
  "XDG_DATA_HOME",
  "XDG_STATE_HOME",
];

/// The limits every Nix process runs under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Limits {
  /// The wall-clock time after which the process is killed.
  pub timeout:       Duration,
  /// Requested Boehm heap limit in MiB, or `None` to leave it unset.
  pub max_memory_mb: Option<u64>,
}

impl Default for Limits {
  fn default() -> Self {
    Self {
      timeout:       DEFAULT_TIMEOUT,
      max_memory_mb: Some(DEFAULT_MAX_MEMORY_MB),
    }
  }
}

impl Limits {
  /// Returns the limits of `[eval]`, with defaults for unset keys.
  #[must_use]
  pub fn from_config(section: &EvalSection) -> Self {
    Self {
      timeout:       section
        .timeout_seconds
        .map_or(DEFAULT_TIMEOUT, Duration::from_secs),
      max_memory_mb: Some(section.max_memory_mb.unwrap_or(DEFAULT_MAX_MEMORY_MB)),
    }
  }

  /// Uses [`HEAVY_TIMEOUT`] unless the configuration specifies a timeout.
  #[must_use]
  pub fn heavy(section: &EvalSection) -> Self {
    Self {
      timeout: section
        .timeout_seconds
        .map_or(HEAVY_TIMEOUT, Duration::from_secs),
      ..Self::from_config(section)
    }
  }
}

/// Shared cancellation flag checked before launch and while polling a child.
///
/// Clones refer to the same flag. Cancellation kills a running child and
/// returns [`EvalError::Cancelled`].
#[derive(Clone, Debug, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
  /// Returns a flag that is not set.
  #[must_use]
  pub fn new() -> Self {
    Self::default()
  }

  /// Sets the flag.
  pub fn cancel(&self) {
    self.0.store(true, Ordering::SeqCst);
  }

  /// Returns whether the flag is set.
  #[must_use]
  pub fn is_cancelled(&self) -> bool {
    self.0.load(Ordering::SeqCst)
  }
}

/// Limits and cancellation flag for one process.
#[derive(Clone, Debug, Default)]
pub struct Run {
  pub limits: Limits,
  /// Kills the process when set.
  pub cancel: Cancel,
}

impl Run {
  pub(crate) fn fetch(section: &EvalSection, cancel: &Cancel) -> Result<Self, EvalError> {
    if !crate::enabled() {
      return Err(EvalError::Disabled);
    }
    Ok(Self {
      limits: Limits {
        timeout: FETCH_TIMEOUT,
        ..Limits::from_config(section)
      },
      cancel: cancel.clone(),
    })
  }
}

/// What a finished process printed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Output {
  /// Whether it exited successfully.
  pub success: bool,
  pub status:  String,
  /// Its standard output, decoded lossily.
  pub stdout:  String,
  /// Its standard error, decoded lossily.
  pub stderr:  String,
}

/// A child command with explicit arguments, environment and working directory.
#[derive(Clone, Debug)]
pub struct Invocation {
  pub program: PathBuf,
  /// The name passed as `argv[0]`, when it differs from `program`.
  pub arg0:    Option<&'static str>,
  pub args:    Vec<String>,
  /// Variables set on top of [`PASSED_ENVIRONMENT`], such as a `NIX_PATH`
  /// that a query reads on purpose.
  pub env:     Vec<(&'static str, OsString)>,
  /// The working directory, or `None` for the caller's.
  pub cwd:     Option<PathBuf>,
}

impl Invocation {
  /// Returns the command line for messages, with long arguments elided.
  #[must_use]
  pub fn display(&self) -> String {
    let program = self
      .arg0
      .map_or_else(|| self.program.display().to_string(), ToOwned::to_owned);
    std::iter::once(program)
      .chain(self.args.iter().map(|arg| {
        if arg.chars().count() > 40 {
          format!("{}...", arg.chars().take(37).collect::<String>())
        } else {
          arg.clone()
        }
      }))
      .collect::<Vec<_>>()
      .join(" ")
  }

  /// Returns standard output on successful exit.
  ///
  /// # Errors
  ///
  /// Propagates [`Self::output`] errors. An unsuccessful exit returns
  /// [`EvalError::Failed`] with a summary of standard error.
  ///
  /// # Panics
  ///
  /// Panics if a pipe reader thread cannot start or the deadline overflows.
  pub fn run(&self, run: &Run) -> Result<String, EvalError> {
    let output = self.output(run)?;
    if !output.success {
      return Err(EvalError::Failed {
        command: self.display(),
        status:  output.status,
        stderr:  error_message(&output.stderr),
      });
    }
    Ok(output.stdout)
  }

  /// Captures both streams and exit status, including unsuccessful exits.
  ///
  /// Runs directly with closed stdin and [`PASSED_ENVIRONMENT`] plus
  /// [`Self::env`]. `GC_MAXIMUM_HEAP_SIZE` limits the Boehm heap only.
  ///
  /// # Errors
  ///
  /// Fails on process creation or wait errors, timeout or cancellation.
  ///
  /// # Panics
  ///
  /// Panics if a pipe reader thread cannot start or the deadline overflows.
  pub fn output(&self, run: &Run) -> Result<Output, EvalError> {
    self.output_with_input(run, None)
  }

  pub(crate) fn output_with_input(
    &self,
    run: &Run,
    input: Option<&str>,
  ) -> Result<Output, EvalError> {
    let mut stdout = Vec::new();
    let mut output = self.spawn(run, input, drain_bytes, &mut |mut bytes| {
      stdout.append(&mut bytes);
    })?;
    output.stdout = String::from_utf8_lossy(&stdout).into_owned();
    Ok(output)
  }

  /// Passes each finished line of standard output to `on_line` as it arrives
  /// and leaves [`Output::stdout`] empty.
  ///
  /// The time limit applies to each line.
  ///
  /// # Errors
  ///
  /// Fails as [`Self::output`] does.
  ///
  /// # Panics
  ///
  /// Panics if a pipe reader thread cannot start or the deadline overflows.
  pub fn lines(&self, run: &Run, on_line: &mut dyn FnMut(Vec<u8>)) -> Result<Output, EvalError> {
    self.spawn(run, None, drain_lines, on_line)
  }

  fn spawn(
    &self,
    run: &Run,
    input: Option<&str>,
    read: fn(ChildStdout, &mpsc::Sender<Vec<u8>>),
    on_output: &mut dyn FnMut(Vec<u8>),
  ) -> Result<Output, EvalError> {
    let Run { limits, cancel } = run;
    let mut command = Command::new(&self.program);
    #[cfg(unix)]
    if let Some(arg0) = self.arg0 {
      std::os::unix::process::CommandExt::arg0(&mut command, arg0);
    }
    command
      .args(&self.args)
      .env_clear()
      .envs(passed_environment())
      .envs(self.env.iter().cloned())
      .stdin(if input.is_some() {
        Stdio::piped()
      } else {
        Stdio::null()
      })
      .stdout(Stdio::piped())
      .stderr(Stdio::piped());
    if let Some(cwd) = &self.cwd {
      command.current_dir(cwd);
    }
    if let Some(megabytes) = limits.max_memory_mb {
      command.env("GC_MAXIMUM_HEAP_SIZE", format!("{megabytes}M"));
    }
    let spawn_error = |cause| {
      EvalError::Spawn {
        program: self.program.clone(),
        cause,
      }
    };
    if cancel.is_cancelled() {
      return Err(EvalError::Cancelled {
        command: self.display(),
      });
    }
    let mut child = command.spawn().map_err(spawn_error)?;
    // Never block the timeout loop on a full stdin pipe.
    let writer = child.stdin.take().zip(input).map(|(mut pipe, text)| {
      let bytes = text.as_bytes().to_owned();
      thread::spawn(move || pipe.write_all(&bytes))
    });
    // Drain both pipes concurrently so a full pipe cannot block the child.
    let (sender, chunks) = mpsc::channel();
    let stdout = child
      .stdout
      .take()
      .map(|pipe| thread::spawn(move || read(pipe, &sender)));
    let stderr = child.stderr.take().map(|mut pipe| {
      thread::spawn(move || {
        let mut bytes = Vec::new();
        // A read error leaves what was read; the exit status tells the rest.
        let _ = pipe.read_to_end(&mut bytes);
        bytes
      })
    });
    let status = wait(&mut child, limits.timeout, cancel, &mut || {
      let mut progress = false;
      while let Ok(chunk) = chunks.try_recv() {
        on_output(chunk);
        progress = true;
      }
      progress
    });
    let status = match status {
      Ok(Ended::Exited(status)) => status,
      Ok(Ended::TimedOut) => {
        return Err(EvalError::Timeout {
          command: self.display(),
          limit:   limits.timeout,
        });
      },
      Ok(Ended::Cancelled) => {
        return Err(EvalError::Cancelled {
          command: self.display(),
        });
      },
      Err(cause) => return Err(spawn_error(cause)),
    };
    if let Some(writer) = writer {
      writer
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("stdin writer failed")))
        .map_err(spawn_error)?;
    }
    if let Some(stdout) = stdout {
      let _ = stdout.join();
    }
    chunks.try_iter().for_each(on_output);
    let stderr = stderr
      .and_then(|stderr| stderr.join().ok())
      .unwrap_or_default();
    Ok(Output {
      success: status.success(),
      status:  status.to_string(),
      stdout:  String::new(),
      stderr:  String::from_utf8_lossy(&stderr).into_owned(),
    })
  }
}

fn passed_environment() -> Vec<(&'static str, OsString)> {
  PASSED_ENVIRONMENT
    .iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)))
    .collect()
}

fn drain_bytes(mut pipe: ChildStdout, sender: &mpsc::Sender<Vec<u8>>) {
  let mut bytes = Vec::new();
  let _ = pipe.read_to_end(&mut bytes);
  let _ = sender.send(bytes);
}

// Drops an unfinished last line.
fn drain_lines(pipe: ChildStdout, sender: &mpsc::Sender<Vec<u8>>) {
  let mut lines = BufReader::new(pipe);
  loop {
    let mut line = Vec::new();
    match lines.read_until(b'\n', &mut line) {
      Ok(_) if line.ends_with(b"\n") => {
        if sender.send(line).is_err() {
          return;
        }
      },
      _ => return,
    }
  }
}

enum Ended {
  Exited(std::process::ExitStatus),
  TimedOut,
  Cancelled,
}

// Calls `progress` regularly, which restarts the time limit by returning true.
// A limit too large for the clock never expires.
fn wait(
  child: &mut Child,
  timeout: Duration,
  cancel: &Cancel,
  progress: &mut dyn FnMut() -> bool,
) -> std::io::Result<Ended> {
  let mut deadline = Instant::now().checked_add(timeout);
  // Most queries end within milliseconds, so polling starts fast and backs
  // off for the slow ones; the cap bounds how late a cancellation lands.
  let mut pause = Duration::from_millis(1);
  loop {
    if let Some(status) = child.try_wait()? {
      return Ok(Ended::Exited(status));
    }
    if progress() {
      deadline = Instant::now().checked_add(timeout);
    }
    let now = Instant::now();
    let ended = if cancel.is_cancelled() {
      Some(Ended::Cancelled)
    } else if deadline.is_some_and(|deadline| now >= deadline) {
      Some(Ended::TimedOut)
    } else {
      None
    };
    if let Some(ended) = ended {
      // The child may exit between the check and the kill; either way it
      // is reaped below.
      let _ = child.kill();
      child.wait()?;
      return Ok(ended);
    }
    thread::sleep(deadline.map_or(pause, |deadline| pause.min(deadline - now)));
    pause = (pause * 2).min(Duration::from_millis(20));
  }
}

/// Returns up to 300 characters from the last nonempty `error:` message.
///
/// Falls back to the last nonempty line other than a warning, or an empty
/// string.
#[must_use]
pub fn error_message(stderr: &str) -> String {
  let lines = stderr
    .lines()
    .map(str::trim)
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>();
  let message = lines
    .iter()
    .rev()
    .find_map(|line| {
      line
        .strip_prefix("error:")
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
    })
    .or_else(|| {
      lines
        .iter()
        .rev()
        .find(|line| !line.starts_with("warning:"))
        .copied()
    })
    .unwrap_or_default();
  message.chars().take(300).collect()
}

/// Resolves an executable path or searches `PATH` for a bare name.
///
/// Preserves symlinks because multicall binaries dispatch on their name.
#[must_use]
pub fn resolve(binary: &str) -> Option<PathBuf> {
  let candidate = Path::new(binary);
  if candidate.components().count() > 1 {
    return is_executable(candidate).then(|| candidate.to_owned());
  }
  let path = std::env::var_os("PATH")?;
  std::env::split_paths(&path)
    .map(|dir| dir.join(binary))
    .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
  let Ok(metadata) = path.metadata() else {
    return false;
  };
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
  }
  #[cfg(not(unix))]
  {
    metadata.is_file()
  }
}

#[cfg(all(test, unix))]
mod tests {
  use super::*;

  fn invocation(program: &str, args: &[&str]) -> Invocation {
    Invocation {
      program: resolve(program).unwrap_or_else(|| PathBuf::from(program)),
      arg0:    None,
      args:    args.iter().map(|arg| (*arg).to_owned()).collect(),
      env:     Vec::new(),
      cwd:     None,
    }
  }

  #[test]
  fn times_out() {
    let limits = Limits {
      timeout:       Duration::from_millis(100),
      max_memory_mb: None,
    };
    let started = Instant::now();
    let result = invocation("sleep", &["10"]).run(&Run {
      limits,
      ..Run::default()
    });
    assert!(
      matches!(result, Err(EvalError::Timeout { .. })),
      "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
  }

  #[test]
  fn oversized_timeout_never_expires() {
    let run = Run {
      limits: Limits {
        timeout:       Duration::MAX,
        max_memory_mb: None,
      },
      ..Run::default()
    };
    // Long enough to be polled more than once.
    let result = invocation("sleep", &["0.1"]).run(&run);
    assert!(result.is_ok(), "{result:?}");
  }

  #[test]
  fn cancel_kills_the_child() {
    let run = Run::default();
    let cancel = run.cancel.clone();
    let canceller = thread::spawn(move || {
      thread::sleep(Duration::from_millis(100));
      cancel.cancel();
    });
    let started = Instant::now();
    let result = invocation("sleep", &["10"]).run(&run);
    assert!(
      matches!(result, Err(EvalError::Cancelled { .. })),
      "{result:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(canceller.join().is_ok());
    let again = invocation("true", &[]).run(&run);
    assert!(
      matches!(again, Err(EvalError::Cancelled { .. })),
      "{again:?}"
    );
  }

  #[test]
  fn environment_is_filtered_and_stdin_closed() {
    // `env` prints what the child sees; `cat` ends at once on a closed
    // standard input instead of waiting for a terminal.
    let output = invocation("env", &[]).run(&Run::default());
    let output = output.unwrap_or_default();
    for line in output.lines() {
      let name = line.split('=').next().unwrap_or_default();
      assert!(
        PASSED_ENVIRONMENT.contains(&name) || name == "GC_MAXIMUM_HEAP_SIZE",
        "{line}"
      );
    }
    assert!(output.contains("GC_MAXIMUM_HEAP_SIZE=2048M"));
    let cat = invocation("cat", &[]).run(&Run::default());
    assert_eq!(cat.ok().as_deref(), Some(""));
  }

  #[test]
  fn failure_reports_the_error_line() {
    let stderr = "warning: unknown setting\nerror:\n       … while evaluating\n       error: \
                  undefined variable 'x'\n";
    assert_eq!(error_message(stderr), "undefined variable 'x'");
    assert_eq!(
      error_message("warning: a\nsomething broke\n"),
      "something broke"
    );
    assert_eq!(error_message("warning: only\n"), "");
  }

  #[test]
  fn resolves_names_and_paths() {
    assert!(resolve("sh").is_some());
    assert_eq!(resolve("nib-surely-no-such-binary"), None);
    assert_eq!(resolve("./nib-surely-no-such-binary"), None);
  }
}
