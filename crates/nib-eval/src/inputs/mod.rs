//! Workspace inputs and lookup paths without fetching.
//!
//! Named inputs come from the flake lock, tack pins or the lookup path,
//! in that order. Tack pins remain available alongside a flake lock.
//! When enabled, Nix supplies the effective lookup path and fixed pin paths.

pub mod flake;
pub mod nix_path;
pub mod registry;
pub mod tack;

use std::{
  collections::BTreeMap,
  ffi::OsString,
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
};

pub use nib_analysis::LookupEntry;
use nib_analysis::{Inputs, TackProject, flake::lock, resolve::normalise};
use nib_config::EvalSection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
  Cache,
  Cancel,
  EvalError,
  Limits,
  NixCli,
  Run,
  error_chain,
  eval::json_literal,
  key::{Environment, fnv1a},
  store,
};

/// Where the named inputs came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputSource {
  /// The workspace's `flake.lock`.
  Flake,
  /// The workspace's tack pins.
  Tack,
  /// The prefixed entries of the lookup path.
  NixPath,
  /// Nothing applied.
  None,
}

/// Why an input or lookup path entry has no path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reason {
  /// A locked tree is missing from the store.
  NotFetched {
    /// The store path it would have.
    store_path: PathBuf,
  },
  /// A local path that does not exist.
  Missing { path: PathBuf },
  /// The input is a single file, not a source tree.
  File,
  /// The lock entry has nothing that fixes its contents.
  Unlocked,
  /// A tack pin has no entry in `pins.lock.json`.
  NoLockEntry,
  /// A remote entry or flake reference could not be resolved offline.
  Remote { entry: String },
  /// A relative lookup path entry, which Nix reads against its working
  /// directory.
  Relative { entry: String },
  /// The path is a derivation output that only Nix can compute, and Nix was
  /// not asked or failed.
  NeedsNix,
  /// A top-level tack pin follows a nested input that discovery cannot resolve.
  Nested {
    /// What it follows: the pin, then the inputs below it, joined by `/`.
    target: String,
  },
  /// The lock file is inconsistent.
  Invalid { message: String },
}

impl std::fmt::Display for Reason {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::NotFetched { .. } => formatter.write_str("not in the store"),
      Self::Missing { path } => {
        write!(formatter, "{} does not exist", path.display())
      },
      Self::File => formatter.write_str("a file, not a directory"),
      Self::Unlocked => formatter.write_str("not locked"),
      Self::NoLockEntry => formatter.write_str("not in the lock file"),
      Self::Remote { .. } => formatter.write_str("remote, never fetched"),
      Self::Relative { .. } => formatter.write_str("a relative path"),
      Self::NeedsNix => formatter.write_str("its path needs Nix"),
      Self::Nested { target } => {
        write!(formatter, "follows `{target}`, an input of another pin")
      },
      Self::Invalid { message } => formatter.write_str(message),
    }
  }
}

/// An input or lookup path entry without a path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Unresolved {
  /// The input path joined by `/` (`self`, `nixpkgs`, `nix/nixpkgs`), or
  /// the lookup path entry.
  pub name:   String,
  /// Why it has no path.
  pub reason: Reason,
}

/// How discovery obtained the lookup path and fixed pin paths.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NixUse {
  /// Evaluation was disabled. Discovery used offline sources.
  Disabled,
  /// Nix was run.
  Asked,
  /// A cache hit avoided running Nix.
  Cached,
  /// Nix was missing or failed. See [`Discovery::warnings`].
  Failed,
}

/// The inputs of a workspace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Discovery {
  /// Present when the workspace contains a flake.nix.
  pub flake:       Option<flake::Snapshot>,
  /// Where the named inputs came from.
  pub source:      InputSource,
  /// Existing input directories by name, including the flake root as `self`.
  pub inputs:      BTreeMap<String, PathBuf>,
  /// Inputs of each source directory after resolving `follows`.
  pub nested:      BTreeMap<PathBuf, BTreeMap<String, PathBuf>>,
  /// Tack pins, even when the flake lock supplies the named inputs.
  pub tack:        Option<TackPins>,
  /// Named inputs except `self`, then unshadowed tack pins, then resolved
  /// entries from the effective `nix-path`.
  pub lookup_path: Vec<LookupEntry>,
  /// Inputs and entries without a path, in source order.
  pub unresolved:  Vec<Unresolved>,
  /// Messages for the user, shown once.
  pub warnings:    Vec<String>,
  /// How Nix took part.
  pub nix:         NixUse,
}

/// The pins of a tack project.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TackPins {
  /// The tack directory, holding `pins.toml` and the resolver
  /// (`default.nix`).
  pub dir:  PathBuf,
  /// Existing directories exported by the tack resolver, keyed by pin name.
  pub pins: BTreeMap<String, PathBuf>,
}

impl Discovery {
  /// Resolves `<target>`, such as `nixpkgs/lib`, against
  /// [`Discovery::lookup_path`] as Nix's `findFile` does.
  #[must_use]
  pub fn find_file(&self, target: &str) -> Option<PathBuf> {
    nib_analysis::find_file(&self.lookup_path, target, Path::exists)
  }

  /// Builds analysis inputs using the caller's spelling of `root`.
  ///
  /// Flake arguments are indexed by source directory. Tack pins and
  /// lookup entries remain separate from the root flake's arguments.
  #[must_use]
  pub fn analysis_inputs(&self, root: &Path) -> Inputs {
    let mut flakes = BTreeMap::new();
    if self.source == InputSource::Flake {
      let own = self
        .inputs
        .iter()
        .filter(|(name, _)| name.as_str() != "self")
        .map(|(name, path)| (name.clone(), path.clone()))
        .collect::<BTreeMap<_, _>>();
      if let Some(canonical) = self.inputs.get("self") {
        flakes.insert(canonical.clone(), own.clone());
      }
      flakes.insert(root.to_owned(), own);
    }
    for (dir, inputs) in &self.nested {
      flakes.entry(dir.clone()).or_insert_with(|| inputs.clone());
    }
    let tack = self
      .tack
      .iter()
      .map(|tack| {
        (root.to_owned(), TackProject {
          dir:  tack_dir(root, &tack.dir),
          pins: tack.pins.clone(),
        })
      })
      .collect();
    Inputs {
      lookup_path: self.lookup_path.clone(),
      flakes,
      tack,
    }
  }
}

// Analysis compares paths using the caller's spelling of the workspace root.
fn tack_dir(root: &Path, dir: &Path) -> PathBuf {
  root
    .canonicalize()
    .ok()
    .and_then(|canonical| dir.strip_prefix(canonical).ok())
    .map_or_else(|| dir.to_owned(), |relative| root.join(relative))
}

/// Source location from a lock or pin file, before checking local availability.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Location {
  /// A directory outside the store, used live.
  Local(PathBuf),
  /// A store path computed from a hash, and a subdirectory of it.
  Store {
    root:   PathBuf,
    /// The subdirectory, possibly empty.
    subdir: String,
  },
  /// The output of a tack fixed pin, which Nix computes.
  Derived { pin: String },
  /// No location.
  Unavailable(Reason),
}

impl Location {
  /// Returns the location of `relative` inside this one, normalising `.`
  /// and `..` lexically, as Nix's canonical paths do.
  #[must_use]
  pub fn join(self, relative: &str) -> Self {
    match self {
      Self::Local(path) => Self::Local(normalise(&path.join(relative))),
      Self::Store { root, subdir } => {
        let joined = normalise(&Path::new("/").join(&subdir).join(relative));
        let subdir = joined
          .strip_prefix("/")
          .unwrap_or(&joined)
          .display()
          .to_string();
        Self::Store { root, subdir }
      },
      other => other,
    }
  }
}

fn hashed(store_dir: &str, hash: &str, name: &str) -> Location {
  let Some(digest) = store::parse_sha256(hash) else {
    return Location::Unavailable(Reason::Invalid {
      message: format!("unsupported hash `{hash}`"),
    });
  };
  let Some(root) = store::source_path(store_dir, &digest, name) else {
    return Location::Unavailable(Reason::Invalid {
      message: format!("invalid store path for `{name}`"),
    });
  };
  Location::Store {
    root,
    subdir: String::new(),
  }
}

/// One input found in a lock or pin file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Planned {
  /// Shortest path from the workspace root, empty for the flake itself.
  pub path:     Vec<String>,
  /// Where its source lies.
  pub location: Location,
  /// Whether it is a flake.
  pub flake:    bool,
  /// Its own inputs, each the [`Planned::path`] of the input it resolves
  /// to, or `None` when the lock file has no such input.
  pub inputs:   BTreeMap<String, Option<Vec<String>>>,
}

/// A tack fixed pin unpacked from a tarball, whose path Nix computes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct FixedPin {
  /// The pin name, also the derivation name.
  pub name:   String,
  /// The locked URL.
  pub url:    String,
  /// The locked hash of the download.
  pub sha256: String,
}

/// What Nix answered, as cached.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct LookupAnswer {
  /// The effective lookup path, as `prefix=path` or bare entries.
  pub nix_path: Vec<String>,
  /// The paths of fixed tarball pins, by pin.
  pub fixed:    BTreeMap<String, String>,
}

/// Builds a query for the lookup path and fixed tarball output paths.
///
/// Reading `builtins.nixPath` and derivation output paths in the dummy
/// store requires no fetch or build.
#[must_use]
pub fn lookup_expression(fixed: &[FixedPin]) -> String {
  let pins = fixed
    .iter()
    .map(|pin| (pin.name.clone(), pin))
    .collect::<BTreeMap<_, _>>();
  let mut expression = format!("let pins = {}", json_literal(&pins));
  let _ = write!(
    expression,
    "; in {{ nix_path = map (entry: (if entry.prefix == \"\" then \"\" else entry.prefix + \"=\") \
     + entry.path) builtins.nixPath; fixed = builtins.mapAttrs (name: pin: let raw = derivation \
     {{ inherit name; inherit (pin) url; builder = \"builtin:fetchurl\"; system = \"builtin\"; \
     outputHash = pin.sha256; outputHashAlgo = \"sha256\"; outputHashMode = \"flat\"; }}; \
     unpacked = derivation {{ inherit name; builder = \"builtin:unpack-channel\"; system = \
     \"builtin\"; src = raw; channelName = name; }}; in builtins.unsafeDiscardStringContext \
     unpacked.outPath + \"/\" + name) pins; }}"
  );
  expression
}

/// Fetches one locked input into the store and returns its path.
///
/// Accepts nested paths such as `home-manager/nixpkgs`. May access the
/// network and uses [`crate::process::FETCH_TIMEOUT`].
///
/// # Errors
///
/// Fails if `section.enable` is false, the lock is unreadable or invalid,
/// the locked input is missing, or the fetch fails, times out or is cancelled.
pub fn fetch_input(
  section: &EvalSection,
  flake_dir: &Path,
  input: &str,
  cancel: &Cancel,
) -> Result<PathBuf, EvalError> {
  let run = Run::fetch(section, cancel)?;
  let path = flake_dir.join("flake.lock");
  let lock_error = |message: String| {
    EvalError::Lock {
      path: path.clone(),
      message,
    }
  };
  let text = fs::read_to_string(&path).map_err(|error| lock_error(error.to_string()))?;
  let lock = lock::parse(&text).map_err(lock_error)?;
  let locked = lock
    .fetch_attributes(input)
    .ok_or_else(|| lock_error(format!("no locked input `{input}`")))?;
  NixCli::new(&section.binary, run.limits)?.fetch_tree(&locked, &run)
}

fn process_environment(name: &str) -> Option<OsString> {
  std::env::var_os(name)
}

/// Discovers local inputs and lookup entries for `root`.
///
/// Uses the optional cache when querying Nix. Falls back to offline
/// discovery on failure. See [`Discovery::unresolved`] and
/// [`Discovery::warnings`].
#[must_use]
pub fn discover_inputs(root: &Path, section: &EvalSection, cache: Option<&Cache>) -> Discovery {
  discover_inputs_in(root, section, cache, &process_environment)
}

/// Runs [`discover_inputs`] with an explicit environment for discovery.
///
/// Passes its `NIX_PATH` to the lookup probe.
#[must_use]
pub fn discover_inputs_in(
  root: &Path,
  section: &EvalSection,
  cache: Option<&Cache>,
  env: Environment<'_>,
) -> Discovery {
  let root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
  let store_dir = store::store_dir(env);
  let mut warnings = Vec::new();
  let (plan, flake) = flake::read(&root, &store_dir, &mut warnings);
  let reads = plan
    .into_iter()
    .chain(tack::read(&root, &store_dir, env, &mut warnings))
    .collect::<Vec<_>>();
  let fixed = reads
    .iter()
    .flat_map(|read| read.fixed.iter().cloned())
    .collect::<Vec<_>>();
  let content = if reads.is_empty() {
    String::from("none")
  } else {
    reads
      .iter()
      .map(|read| read.content.as_str())
      .collect::<Vec<_>>()
      .join(" ")
  };
  let (answer, nix) = if crate::enabled_in(section, env) {
    let nix_path = env("NIX_PATH");
    match ask(section, cache, &root, nix_path.as_ref(), &fixed, &content) {
      Ok((answer, cached)) => {
        (
          Some(answer),
          if cached {
            NixUse::Cached
          } else {
            NixUse::Asked
          },
        )
      },
      Err(error) => {
        warnings.push(format!(
          "cannot read the lookup path from `{}`. Using NIX_PATH. {}",
          section.binary,
          error_chain(&error)
        ));
        (None, NixUse::Failed)
      },
    }
  } else {
    (None, NixUse::Disabled)
  };
  let entries = answer.as_ref().map_or_else(
    || nix_path::offline_entries(env),
    |answer| answer.nix_path.clone(),
  );
  let fixed_paths = answer.map(|answer| answer.fixed);
  let mut discovery = Discovery {
    flake,
    source: InputSource::None,
    inputs: BTreeMap::new(),
    nested: BTreeMap::new(),
    tack: None,
    lookup_path: Vec::new(),
    unresolved: Vec::new(),
    warnings,
    nix,
  };
  for read in reads {
    let resolved = resolve_planned(&read.planned, fixed_paths.as_ref());
    discovery.unresolved.extend(resolved.unresolved);
    for (dir, inputs) in resolved.nested {
      discovery.nested.entry(dir).or_insert(inputs);
    }
    if read.source == InputSource::Tack {
      discovery.tack = Some(TackPins {
        dir:  read.dir,
        pins: resolved.inputs.clone(),
      });
    }
    if discovery.source == InputSource::None {
      discovery.source = read.source;
      discovery.inputs = resolved.inputs;
    }
  }
  let registries = registry::Registries::read(env, &store_dir);
  let mut nix_entries = Vec::new();
  for entry in entries.iter().filter(|entry| !entry.is_empty()) {
    match nix_path::resolve(entry, &registries) {
      Ok(resolved) => nix_entries.push(resolved),
      Err(reason) => {
        discovery.unresolved.push(Unresolved {
          name: entry.clone(),
          reason,
        });
      },
    }
  }
  if discovery.source == InputSource::None {
    for entry in nix_entries.iter().filter(|entry| !entry.prefix.is_empty()) {
      if entry.path.is_dir() && !discovery.inputs.contains_key(&entry.prefix) {
        discovery
          .inputs
          .insert(entry.prefix.clone(), entry.path.clone());
      }
    }
    if !discovery.inputs.is_empty() {
      discovery.source = InputSource::NixPath;
    }
  }
  // Inside a flake or tack project `<nixpkgs>` conventionally means its
  // own nixpkgs, so its named inputs come before the configured lookup path.
  // Inputs read from the lookup path are in it already.
  let named = if discovery.source == InputSource::NixPath {
    Vec::new()
  } else {
    let pins = discovery
      .tack
      .iter()
      .flat_map(|tack| &tack.pins)
      .filter(|(name, _)| !discovery.inputs.contains_key(*name));
    discovery
      .inputs
      .iter()
      .filter(|(name, _)| name.as_str() != "self")
      .chain(pins)
      .map(|(name, path)| {
        LookupEntry {
          prefix: name.clone(),
          path:   path.clone(),
        }
      })
      .collect()
  };
  discovery.lookup_path = named.into_iter().chain(nix_entries).collect();
  discovery
}

/// Inputs and cache dependencies read from one workspace source.
pub struct Read {
  pub source:  InputSource,
  /// The directory holding its files.
  pub dir:     PathBuf,
  pub planned: Vec<Planned>,
  /// The fixed pins whose paths Nix computes.
  pub fixed:   Vec<FixedPin>,
  /// Content fingerprint included in the lookup key.
  pub content: String,
}

/// Lists flake and tack file names that trigger rediscovery.
pub fn watched_files() -> impl Iterator<Item = &'static str> {
  flake::FILES.iter().chain(tack::FILES).copied()
}

/// The planned inputs of one source, checked on disk.
#[derive(Default)]
struct Resolved {
  inputs:     BTreeMap<String, PathBuf>,
  nested:     BTreeMap<PathBuf, BTreeMap<String, PathBuf>>,
  unresolved: Vec<Unresolved>,
}

fn resolve_planned(planned: &[Planned], fixed: Option<&BTreeMap<String, String>>) -> Resolved {
  let mut out = Resolved::default();
  let resolved = planned
    .iter()
    .map(|input| (input.path.clone(), check(&input.location, fixed)))
    .collect::<BTreeMap<_, _>>();
  for input in planned {
    let name = if input.path.is_empty() {
      "self".to_owned()
    } else {
      input.path.join("/")
    };
    match resolved.get(&input.path) {
      Some(Ok(dir)) => {
        if input.path.len() <= 1 {
          out.inputs.insert(name, dir.clone());
        }
        if input.path.is_empty() {
          continue;
        }
        let own = input
          .inputs
          .iter()
          .filter_map(|(child, target)| {
            let target = resolved.get(target.as_ref()?)?.as_ref().ok()?;
            Some((child.clone(), target.clone()))
          })
          .collect::<BTreeMap<_, _>>();
        if !own.is_empty() {
          out.nested.entry(dir.clone()).or_insert(own);
        }
      },
      Some(Err(reason)) => {
        out.unresolved.push(Unresolved {
          name,
          reason: reason.clone(),
        });
      },
      None => {},
    }
  }
  out
}

fn check(location: &Location, fixed: Option<&BTreeMap<String, String>>) -> Result<PathBuf, Reason> {
  let directory = |path: PathBuf| {
    if path.is_dir() {
      Ok(path)
    } else if path.exists() {
      Err(Reason::File)
    } else {
      Err(Reason::Missing { path })
    }
  };
  match location {
    Location::Local(path) => {
      directory(path.clone())?;
      path
        .canonicalize()
        .map_err(|_| Reason::Missing { path: path.clone() })
    },
    Location::Store { root, subdir } => {
      if !root.exists() {
        return Err(Reason::NotFetched {
          store_path: root.clone(),
        });
      }
      directory(within(root, subdir))
    },
    Location::Derived { pin } => {
      let path = fixed
        .and_then(|fixed| fixed.get(pin))
        .ok_or(Reason::NeedsNix)?;
      let path = PathBuf::from(path);
      match path.parent() {
        Some(output) if !output.exists() => {
          Err(Reason::NotFetched {
            store_path: output.to_owned(),
          })
        },
        _ => directory(path),
      }
    },
    Location::Unavailable(reason) => Err(reason.clone()),
  }
}

/// Combines the backend key, `NIX_PATH` and source fingerprints for a lookup.
#[must_use]
pub fn lookup_key(backend_key: &str, nix_path: Option<&OsString>, content: &str) -> String {
  let nix_path = nix_path.map_or_else(
    || "unset".to_owned(),
    |value| format!("{:016x}", fnv1a(value.as_encoded_bytes())),
  );
  format!("{backend_key}\nNIX_PATH {nix_path}\nsource {content}")
}

fn ask(
  section: &EvalSection,
  cache: Option<&Cache>,
  root: &Path,
  nix_path: Option<&OsString>,
  fixed: &[FixedPin],
  content: &str,
) -> Result<(LookupAnswer, bool), EvalError> {
  let backend = NixCli::new(&section.binary, Limits::from_config(section))?;
  let key = crate::hash_key(&lookup_key(&backend.cache_key(), nix_path, content));
  Cache::or_compute(cache, Some(root), "lookup", &key, || {
    backend.lookup(nix_path.map(OsString::as_os_str), fixed)
  })
}

pub(crate) fn within(root: &Path, subdir: &str) -> PathBuf {
  if subdir.is_empty() {
    root.to_owned()
  } else {
    root.join(subdir)
  }
}

fn text(value: &Value, key: &str) -> Option<String> {
  value.get(key).and_then(Value::as_str).map(str::to_owned)
}
