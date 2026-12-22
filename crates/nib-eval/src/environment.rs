//! Build environment inspection from package metadata and local store files.

use std::{
  collections::{HashSet, VecDeque},
  fs,
  io::Read as _,
  path::{Path, PathBuf},
};

use nib_analysis::packages::Environment;

use crate::{Cancel, Context, EvalError, NixCli, Run, store};

pub(crate) const ENVIRONMENT_NIX: &str = include_str!("nix/environment.nix");

#[derive(serde::Deserialize)]
struct Evaluated {
  position:  Option<String>,
  outputs:   Vec<String>,
  variables: Vec<String>,
  strict:    bool,
  initial:   Vec<PathBuf>,
  inputs:    [Vec<PathBuf>; 6],
}

// Same order as environment.nix and stdenv's propagatedDepFilesVars.
// Offsets are relative to the immediate parent package.
const EDGES: [(i8, i8, &str); 6] = [
  (-1, -1, "propagated-build-build-deps"),
  (-1, 0, "propagated-native-build-inputs"),
  (-1, 1, "propagated-build-target-deps"),
  (0, 0, "propagated-host-host-deps"),
  (0, 1, "propagated-build-inputs"),
  (1, 1, "propagated-target-target-deps"),
];

/// Evaluates `package` under `context` and scans its existing build inputs.
///
/// The scan reads propagated dependencies and records hooks without
/// running them. Missing store paths or scan limits can leave a partial
/// result. The scan visits at most 512 input states and records at most
/// 8192 tool names, checking up to 2048 entries per `bin` directory.
///
/// # Errors
///
/// Fails on evaluation or decoding errors, cancellation or a reported
/// source position in a different file.
pub fn inspect(
  backend: &NixCli,
  context: &Context,
  package: &str,
  file: &Path,
  run: &Run,
) -> Result<Environment, EvalError> {
  let value = backend.eval(&format!("({ENVIRONMENT_NIX}) ({package})"), context, run)?;
  let input: Evaluated = serde_json::from_value(value).map_err(|cause| {
    EvalError::Output {
      command: "inspect build inputs".into(),
      cause,
    }
  })?;
  if let Some((path, _)) = input.position.as_deref().and_then(|s| s.rsplit_once(':'))
    && Path::new(path) != file
  {
    return Err(EvalError::Failed {
      command: "inspect build inputs".into(),
      status:  "different package".into(),
      stderr:  path.into(),
    });
  }
  scan(input, &run.cancel)
}

fn scan(input: Evaluated, cancel: &Cancel) -> Result<Environment, EvalError> {
  let store = PathBuf::from(store::store_dir(&|name| std::env::var_os(name)));
  let mut result = Environment {
    outputs: input.outputs,
    variables: input.variables,
    ..Environment::default()
  };
  let mut queue = VecDeque::new();
  for (paths, (h, t, _)) in input.inputs.into_iter().zip(EDGES) {
    queue.extend(paths.into_iter().map(|path| (path, h, t, true)));
  }
  queue.extend(input.initial.into_iter().map(|path| (path, -1, 0, false)));
  let mut seen = HashSet::new();
  let mut bins = HashSet::new();
  while let Some((path, host, target, activate)) = queue.pop_front() {
    if cancel.is_cancelled() {
      return Err(EvalError::Cancelled {
        command: "inspect build inputs".into(),
      });
    }
    if seen.len() >= 512 || queue.len() > 4096 || result.tools.len() >= 8192 {
      result.partial = true;
      break;
    }
    if path.parent() != Some(&store) || !path.exists() {
      result.partial = true;
      continue;
    }
    if !seen.insert((path.clone(), host, target, activate)) {
      continue;
    }
    if (!input.strict || host < 0)
      && bins.insert(path.clone())
      && let Ok(entries) = fs::read_dir(path.join("bin"))
    {
      for (index, entry) in entries.flatten().enumerate() {
        if index >= 2048 || result.tools.len() >= 8192 {
          result.partial = true;
          break;
        }
        let Ok(name) = entry.file_name().into_string() else {
          continue;
        };
        if !name.starts_with('.') && executable(&entry.path()) {
          result.tools.entry(name).or_default().push(entry.path());
        }
      }
    }
    if !activate {
      continue;
    }
    let support = path.join("nix-support");
    let hook = if path.is_file() {
      path.clone()
    } else {
      support.join("setup-hook")
    };
    if hook
      .metadata()
      .is_ok_and(|m| m.is_file() && m.len() <= 512 * 1024)
      && !result.hooks.contains(&hook)
    {
      result.hooks.push(hook);
    }
    let offset = |n: i8| if n <= 0 { n + host } else { target };
    for (h, t, name) in EDGES {
      let (h, t) = (offset(h), offset(t));
      if h < -1 || t > 1 {
        continue;
      }
      let Ok(file) = fs::File::open(support.join(name)) else {
        continue;
      };
      let mut data = String::new();
      if file.take(65537).read_to_string(&mut data).is_err() || data.len() > 65536 {
        result.partial = true;
        continue;
      }
      queue.extend(
        data
          .split_whitespace()
          .map(|s| (PathBuf::from(s), h, t, true)),
      );
    }
  }
  Ok(result)
}

fn executable(path: &Path) -> bool {
  let Ok(meta) = path.metadata() else {
    return false;
  };
  #[cfg(unix)]
  {
    use std::os::unix::fs::PermissionsExt as _;
    if meta.permissions().mode() & 0o111 == 0 {
      return false;
    }
  }
  meta.is_file()
}
