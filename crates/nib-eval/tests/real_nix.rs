//! Installed Nix probes require `NIB_TEST_EVAL=1`. Fallback and fake-binary
//! checks can run without Nix.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use nib_analysis::config::EvalSection;
use nib_eval::{
  Builtin,
  Builtins,
  Cache,
  Cached,
  Implementation,
  Kind,
  Limits,
  NixCli,
  Origin,
  Source,
  resolve_builtins,
};
use nib_test::Scratch;

fn enabled() -> bool {
  std::env::var_os("NIB_TEST_EVAL").is_some_and(|value| value == "1")
}

#[test]
fn queries_the_installed_nix() {
  if !enabled() {
    return;
  }
  let backend = NixCli::new("nix", Limits::default());
  assert!(backend.is_ok(), "{backend:?}");
  let Ok(backend) = backend else { return };
  let implementation = backend.implementation();
  assert!(implementation.is_ok(), "{implementation:?}");
  let Ok(implementation) = implementation else {
    return;
  };
  assert!(
    matches!(implementation.kind, Kind::CppNix | Kind::Lix),
    "{implementation:?}"
  );
  let builtins = backend.builtins();
  assert!(builtins.is_ok(), "{builtins:?}");
  let Ok(builtins) = builtins else { return };
  assert_eq!(builtins.source, Source::DumpAndAttrNames);
  let names = builtins.names();
  for name in ["map", "foldl'", "derivation", "true", "builtins"] {
    assert!(names.iter().any(|known| known == name), "{name}");
  }
  for global in [
    "map",
    "__add",
    "__curPos",
    "true",
    "builtins",
    "import",
    "derivation",
  ] {
    assert!(
      builtins.globals.iter().any(|known| known == global),
      "{global}"
    );
  }
  for unbound in ["add", "__map"] {
    assert!(
      !builtins.globals.iter().any(|known| known == unbound),
      "{unbound}"
    );
  }
  let map = builtins
    .builtins
    .iter()
    .find(|builtin| builtin.name == "map");
  assert_eq!(map.and_then(|map| map.arity), Some(2));
  assert!(map.is_some_and(|map| map.doc.is_some()));
}

#[test]
fn resolves_through_the_cache() {
  if !enabled() {
    return;
  }
  let scratch = Scratch::new();
  let cache = Cache::new(scratch.path());
  let section = EvalSection::default();
  let first = resolve_builtins(&section, Some(&cache));
  assert_eq!(first.warning, None);
  assert!(
    matches!(first.origin, Origin::Detected { cached: false, .. }),
    "{:?}",
    first.origin
  );
  let second = resolve_builtins(&section, Some(&cache));
  assert!(
    matches!(second.origin, Origin::Detected { cached: true, .. }),
    "{:?}",
    second.origin
  );
  assert_eq!(first.builtins, second.builtins);
}

#[test]
fn falls_back_with_a_warning() {
  let missing = EvalSection {
    binary: "nib-surely-no-such-nix".to_owned(),
    ..EvalSection::default()
  };
  let resolution = resolve_builtins(&missing, None);
  assert_eq!(resolution.origin, Origin::Fallback);
  assert_eq!(resolution.builtins, nib_eval::static_builtins());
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
  let script = format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display());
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
  assert!(
    cache
      .store(Cache::BUILTINS, &backend.cache_key(), &cached)
      .is_ok()
  );
  let resolution = resolve_builtins(&section, Some(&cache));
  assert!(!marker.exists(), "the binary was run");
  assert_eq!(resolution.warning, None);
  assert_eq!(resolution.builtins, cached.builtins);
  assert!(
    matches!(
      &resolution.origin,
      Origin::Detected { cached: true, implementation, .. }
        if *implementation == cached.implementation
    ),
    "{:?}",
    resolution.origin
  );
  // Without the entry the same binary is run, fails and falls back.
  let resolution = resolve_builtins(&section, Some(&Cache::new(dir.join("x"))));
  assert!(marker.exists());
  assert_eq!(resolution.origin, Origin::Fallback);
}

#[test]
fn discovers_a_path_flake() {
  if !enabled() {
    return;
  }
  let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("tests/fixtures/inputs/flake-path-cppnix");
  let scratch = Scratch::new();
  let dir = scratch.path().to_owned();
  assert!(scratch.copy_from(&fixture).is_ok());
  let _ = std::fs::remove_file(dir.join("expected.snap"));
  let env = |name: &str| {
    // The suite may run with `NIB_EVAL=0` for the other crates.
    (name != nib_eval::DISABLE_VARIABLE)
      .then(|| std::env::var_os(name))
      .flatten()
  };
  let cache = Cache::new(dir.join("cache"));
  let discovery = nib_eval::discover_inputs_in(&dir, &EvalSection::default(), Some(&cache), &env);
  assert_eq!(discovery.nix, nib_eval::NixUse::Asked, "{discovery:?}");
  assert!(discovery.warnings.is_empty(), "{:?}", discovery.warnings);
  assert_eq!(discovery.source, nib_eval::InputSource::Flake);
  let root = dir.canonicalize().unwrap_or_else(|_| dir.clone());
  assert_eq!(discovery.inputs.get("self"), Some(&root));
  assert_eq!(discovery.inputs.get("sub"), Some(&root.join("sub")));
  assert_eq!(discovery.inputs.get("data"), Some(&root.join("data")));
  assert_eq!(
    discovery
      .nested
      .get(&root.join("sub"))
      .and_then(|inputs| inputs.get("data")),
    Some(&root.join("data"))
  );
  assert_eq!(
    discovery.find_file("sub/flake.nix"),
    Some(root.join("sub/flake.nix"))
  );
  let again = nib_eval::discover_inputs_in(&dir, &EvalSection::default(), Some(&cache), &env);
  assert_eq!(again.nix, nib_eval::NixUse::Cached);
  assert_eq!(again.lookup_path, discovery.lookup_path);
}

#[test]
fn computes_fixed_pin_paths() {
  if !enabled() {
    return;
  }
  let backend = NixCli::new("nix", Limits::default());
  let Ok(backend) = backend else { return };
  let pin = nib_eval::inputs::FixedPin {
    name:   "roamgate".to_owned(),
    url:    "https://example.invalid/roamgate.tar.xz".to_owned(),
    sha256: "sha256-foCdPISPHO5cVWgdcsMEXt39ZypIByXq2rzkNHrEoIU=".to_owned(),
  };
  let answer = backend.lookup(None, &[pin]);
  assert!(answer.is_ok(), "{answer:?}");
  let path = answer
    .ok()
    .and_then(|answer| answer.fixed.get("roamgate").cloned())
    .unwrap_or_default();
  assert!(path.starts_with("/nix/store/"), "{path}");
  assert!(path.ends_with("-roamgate/roamgate"), "{path}");
}

#[test]
fn probes_pipe_operators() {
  if !enabled() {
    return;
  }
  let backend = NixCli::new("nix", Limits::default());
  let Ok(backend) = backend else { return };
  assert!(backend.pipe_operators().is_some());
}
