//! Input snapshots use an absent store so local downloads cannot affect them.
//! `@ROOT@` in `nix-path.txt` expands to the case directory. Refresh local
//! path locks with `cargo xtask record` and snapshots with `NIB_BLESS=1`.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{
  collections::HashMap,
  ffi::OsString,
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
};

use nib_analysis::{config::EvalSection, flake::lock};
use nib_eval::{
  Cache,
  Discovery,
  NixUse,
  discover_inputs_in,
  inputs::{Location, Planned, flake, tack},
  store,
};
use nib_test::{Options, Outcome, Scratch, compare_snapshot};

// This path must stay absent for reproducible discovery results.
const ABSENT_STORE: &str = "/nonexistent/nib-store";

fn fixtures() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inputs")
}

fn environment(pairs: &[(&str, String)]) -> impl Fn(&str) -> Option<OsString> + use<> {
  let map = pairs
    .iter()
    .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
    .collect::<HashMap<_, _>>();
  move |name| map.get(name).cloned()
}

fn normalise(text: &str, root: &Path) -> String {
  let fixtures = fixtures().canonicalize().unwrap_or_else(|_| fixtures());
  text
    .replace(&root.display().to_string(), "<root>")
    .replace(&fixtures.display().to_string(), "<fixtures>")
    .replace(ABSENT_STORE, "<store>")
}

fn describe_location(location: &Location) -> String {
  match location {
    Location::Local(path) => format!("local {}", path.display()),
    Location::Store { root, subdir } if subdir.is_empty() => {
      format!("store {}", root.display())
    },
    Location::Store { root, subdir } => {
      format!("store {} + {subdir}", root.display())
    },
    Location::Derived { pin } => format!("derived by nix ({pin})"),
    Location::Unavailable(reason) => format!("unavailable: {reason:?}"),
  }
}

fn render_plan(output: &mut String, planned: &[Planned]) {
  for input in planned {
    let name = if input.path.is_empty() {
      "self".to_owned()
    } else {
      input.path.join("/")
    };
    let kind = if input.flake { "flake" } else { "not a flake" };
    let _ = writeln!(
      output,
      "  {name}: {} ({kind})",
      describe_location(&input.location)
    );
    for (child, target) in &input.inputs {
      let target = target.as_ref().map_or_else(
        || "missing".to_owned(),
        |path| {
          if path.is_empty() {
            "self".to_owned()
          } else {
            path.join("/")
          }
        },
      );
      let _ = writeln!(output, "    {child} -> {target}");
    }
  }
}

fn render_discovery(output: &mut String, discovery: &Discovery) {
  let _ = writeln!(output, "source: {:?}", discovery.source);
  let _ = writeln!(output, "nix: {:?}", discovery.nix);
  let _ = writeln!(output, "inputs:");
  for (name, path) in &discovery.inputs {
    let _ = writeln!(output, "  {name}: {}", path.display());
  }
  let _ = writeln!(output, "nested:");
  for (dir, inputs) in &discovery.nested {
    let _ = writeln!(output, "  {}:", dir.display());
    for (name, path) in inputs {
      let _ = writeln!(output, "    {name}: {}", path.display());
    }
  }
  let _ = writeln!(output, "lookup path:");
  for entry in &discovery.lookup_path {
    let _ = writeln!(output, "  {}={}", entry.prefix, entry.path.display());
  }
  let _ = writeln!(output, "unresolved:");
  for unresolved in &discovery.unresolved {
    let _ = writeln!(output, "  {}: {:?}", unresolved.name, unresolved.reason);
  }
  let _ = writeln!(output, "warnings:");
  for warning in &discovery.warnings {
    let _ = writeln!(output, "  {warning}");
  }
  for target in ["nixpkgs", "nixpkgs/default.nix", "extra", "sub/flake.nix"] {
    let found = discovery.find_file(target);
    let _ = writeln!(
      output,
      "<{target}>: {}",
      found.map_or_else(|| "not found".to_owned(), |path| path.display().to_string())
    );
  }
}

fn render(dir: &Path) -> Result<String, String> {
  let root = dir.canonicalize().map_err(|error| error.to_string())?;
  let mut output = String::new();
  let lock = root.join("flake.lock");
  let env = |pairs: &[(&str, String)]| environment(pairs);
  if lock.is_file() {
    let text = fs::read_to_string(&lock).map_err(|error| error.to_string())?;
    let parsed = lock::parse(&text)?;
    let _ = writeln!(output, "flake.lock version {}:", parsed.version);
    let (read, _) = flake::read(&root, store::DEFAULT_STORE_DIR, &mut Vec::new());
    render_plan(&mut output, &read.ok_or("missing flake plan")?.planned);
  }
  let mut warnings = Vec::new();
  if let Some(pins) = tack::read(&root, store::DEFAULT_STORE_DIR, &env(&[]), &mut warnings) {
    if !warnings.is_empty() {
      return Err(warnings.join("\n"));
    }
    let _ = writeln!(output, "tack pins:");
    render_plan(&mut output, &pins.planned);
    for pin in pins.fixed {
      let _ = writeln!(
        output,
        "  fixed for nix: {} {} {}",
        pin.name, pin.url, pin.sha256
      );
    }
  }
  // The system flake registry is the fixture's `registry.json`, if any,
  // with `@ROOT@` replaced; there is no user registry.
  let conf_dir = Scratch::new();
  if let Ok(registry) = fs::read_to_string(root.join("registry.json")) {
    conf_dir.write(
      "registry.json",
      &registry.replace("@ROOT@", &root.display().to_string()),
    );
  }
  let mut pairs = vec![
    ("NIB_EVAL", "0".to_owned()),
    ("NIX_STORE_DIR", ABSENT_STORE.to_owned()),
    ("NIX_STATE_DIR", "/nonexistent/nib-state".to_owned()),
    ("NIX_CONF_DIR", conf_dir.path().display().to_string()),
    ("XDG_CONFIG_HOME", "/nonexistent/nib-config".to_owned()),
  ];
  if let Ok(nix_path) = fs::read_to_string(root.join("nix-path.txt")) {
    let nix_path = nix_path
      .trim()
      .replace("@ROOT@", &root.display().to_string());
    pairs.push(("NIX_PATH", nix_path));
  }
  let discovery = discover_inputs_in(&root, &EvalSection::default(), None, &env(&pairs));
  let _ = writeln!(output, "\ndiscovery:");
  render_discovery(&mut output, &discovery);
  Ok(normalise(&output, &root))
}

#[test]
fn fixtures_match_snapshots() {
  let options = Options::from_env();
  let mut cases = fs::read_dir(fixtures()).map_or_else(
    |_| Vec::new(),
    |entries| {
      entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
          path.is_dir()
            && !path
              .file_name()
              .is_some_and(|name| name.to_string_lossy().starts_with('_'))
        })
        .collect::<Vec<_>>()
    },
  );
  cases.sort();
  assert!(cases.len() >= 8, "too few fixtures: {cases:?}");
  let mut failures = Vec::new();
  for dir in &cases {
    let outcome = render(dir).map(|actual| compare_snapshot(dir, &actual, options));
    if let Err(failure) | Ok(Outcome::Failed(failure)) = outcome {
      failures.push(format!("{}: {failure}", dir.display()));
    }
  }
  assert!(failures.is_empty(), "{}", failures.join("\n"));
}

// The recorded paths came from Nix with these exact inputs in its store.
#[test]
fn store_paths_match_nix() {
  let text = fs::read_to_string(fixtures().join("store-paths.txt")).unwrap_or_default();
  let mut count = 0;
  for line in text.lines().filter(|line| !line.is_empty()) {
    let pair = line.split_once(' ');
    assert!(pair.is_some(), "malformed line: {line}");
    let Some((hash, path)) = pair else { continue };
    let digest = store::parse_sha256(hash);
    assert!(digest.is_some(), "{hash}");
    let computed = digest.and_then(|digest| store::source_path("/nix/store", &digest, "source"));
    assert_eq!(computed, Some(PathBuf::from(path)), "{hash}");
    count += 1;
  }
  assert!(count >= 20, "only {count} vectors");
}

// Both command names log to the same file so a cache hit must leave it empty.
fn fake_nix(scratch: &Scratch, nix_path: Option<&str>) -> PathBuf {
  let answer = nix_path.map_or_else(
    || "echo 'error: broken on purpose' >&2; exit 1".to_owned(),
    |nix_path| format!("echo '{{\"nix_path\":[\"{nix_path}\"],\"fixed\":{{}}}}'"),
  );
  let script = format!(
    "#!/bin/sh\necho \"$*\" >> \"${{0%/*}}/calls\"\ncase \"$1\" in\n  --version) echo 'nix (Nix) \
     2.36.0' ;;\n  *) {answer} ;;\nesac\n"
  );
  scratch.programs("bin", &["nix", "nix-instantiate"], &script)
}

fn calls(dir: &Path) -> usize {
  fs::read_to_string(dir.join("calls")).map_or(0, |text| text.lines().count())
}

#[cfg(unix)]
#[test]
fn cache_hits_start_no_process() {
  let scratch = Scratch::new();
  let (dir, bin) = (scratch.path(), scratch.path().join("bin"));
  let workspace = dir.join("workspace");
  assert!(fs::create_dir_all(&workspace).is_ok());
  let lock = fixtures().join("flake-path-cppnix/flake.lock");
  assert!(fs::copy(&lock, workspace.join("flake.lock")).is_ok());
  let channels = fixtures().join("nix-path/channels");
  let entry = format!("nixpkgs={}", channels.join("nixpkgs").display());
  let section = EvalSection {
    binary: fake_nix(&scratch, Some(&entry)).display().to_string(),
    ..EvalSection::default()
  };
  let cache = Cache::new(dir.join("cache"));
  let env = environment(&[("NIX_PATH", "nixpkgs=flake:nixpkgs".to_owned())]);
  let first = discover_inputs_in(&workspace, &section, Some(&cache), &env);
  assert_eq!(first.nix, NixUse::Asked, "{first:?}");
  assert_eq!(calls(&bin), 1);
  assert!(first.warnings.is_empty(), "{:?}", first.warnings);
  // The answer of Nix, not the offline `NIX_PATH`, is the lookup path.
  assert!(
    first
      .unresolved
      .iter()
      .all(|entry| entry.name != "nixpkgs=flake:nixpkgs")
  );
  assert_eq!(
    first.lookup_path.last().map(|entry| entry.path.clone()),
    channels.join("nixpkgs").canonicalize().ok()
  );
  let second = discover_inputs_in(&workspace, &section, Some(&cache), &env);
  assert_eq!(second.nix, NixUse::Cached);
  assert_eq!(calls(&bin), 1);
  assert_eq!(second.lookup_path, first.lookup_path);
  // A changed lock file misses.
  let mut text = fs::read_to_string(workspace.join("flake.lock")).unwrap_or_default();
  text.push('\n');
  assert!(fs::write(workspace.join("flake.lock"), text).is_ok());
  let third = discover_inputs_in(&workspace, &section, Some(&cache), &env);
  assert_eq!(third.nix, NixUse::Asked);
  assert_eq!(calls(&bin), 2);
  // So does another `NIX_PATH`.
  let other = environment(&[("NIX_PATH", "nixpkgs=/elsewhere".to_owned())]);
  let fourth = discover_inputs_in(&workspace, &section, Some(&cache), &other);
  assert_eq!(fourth.nix, NixUse::Asked);
  assert_eq!(calls(&bin), 3);
  // Disabled evaluation starts nothing.
  let disabled = environment(&[("NIB_EVAL", "0".to_owned())]);
  let fifth = discover_inputs_in(&workspace, &section, None, &disabled);
  assert_eq!(fifth.nix, NixUse::Disabled);
  assert_eq!(calls(&bin), 3);
}

#[cfg(unix)]
#[test]
fn failures_fall_back_with_one_warning() {
  let scratch = Scratch::new();
  let channels = fixtures().join("nix-path/channels");
  let env = environment(&[(
    "NIX_PATH",
    format!("nixpkgs={}", channels.join("nixpkgs").display()),
  )]);
  let section = EvalSection {
    binary: fake_nix(&scratch, None).display().to_string(),
    ..EvalSection::default()
  };
  let workspace = fixtures().join("nix-path");
  let failed = discover_inputs_in(&workspace, &section, None, &env);
  assert_eq!(failed.nix, NixUse::Failed);
  assert_eq!(failed.warnings.len(), 1, "{:?}", failed.warnings);
  assert!(
    failed.warnings[0].contains("broken on purpose"),
    "{:?}",
    failed.warnings
  );
  assert_eq!(
    failed.inputs.get("nixpkgs"),
    channels.join("nixpkgs").canonicalize().ok().as_ref()
  );
  let missing = EvalSection {
    binary: "/nonexistent/nib/nix".to_owned(),
    ..EvalSection::default()
  };
  let absent = discover_inputs_in(&workspace, &missing, None, &env);
  assert_eq!(absent.nix, NixUse::Failed);
  assert_eq!(absent.warnings.len(), 1, "{:?}", absent.warnings);
  assert_eq!(absent.inputs, failed.inputs);
}
