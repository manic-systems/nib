//! Live Nix integration tests against whichever `nix` is on `PATH`.
//!
//! Run with `cargo test -p nib-eval --test nix -- --include-ignored`.
//! Each test isolates Nix in an undiverted scratch store, so it runs without
//! a daemon or kernel namespaces (including inside a Nix build sandbox).

#![cfg(unix)]
#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{error::Error, fs, path::Path};

use nib_config::{Contexts, EvalSection};
use nib_eval::{
  Cache,
  Context,
  EvalError,
  HashOutcome,
  InputSource,
  Kind,
  Limits,
  NixCli,
  NixUse,
  Origin,
  Run,
  Source,
  discover_inputs_in,
  inputs::FixedPin,
  query::{
    ModuleGraphQuery,
    OptionTreeQuery,
    PackageNamesQuery,
    diagnostics::{Toplevel, diagnostics},
    graph::ModuleGraph,
    options::{OptionInfo, OptionTree, Status, TypeShape, is_placeholder, option_detail},
    packages::package_detail,
  },
  resolve_builtins,
  session::Query as _,
  target::{Configuration, Target, configurations},
  workspace::Workspace,
};
use nib_test::Scratch;

type TestResult = Result<(), Box<dyn Error>>;

/// Wraps `nix`, `nix-instantiate` and `nix-build` on `PATH` so they use an
/// undiverted scratch store under `scratch`, needing no daemon or namespaces.
fn sandboxed_nix(scratch: &Scratch) -> Result<(String, NixCli), Box<dyn Error>> {
  let real = NixCli::new("nix", Limits::default())?;
  let real_bin = real.canonical();
  let real_dir = real_bin.parent().unwrap_or_else(|| Path::new(""));
  let store = scratch.path().join("nix-store");
  let root = store.display();
  let script = format!(
    r#"#!/bin/sh
export NIX_CONF_DIR='{root}'
export NIX_REMOTE='local?store={root}/store&state={root}/state&log={root}/log'
export NIX_CONFIG='sandbox = false
experimental-features = nix-command flakes'
cmd='{dir}/'"${{0##*/}}"
[ -x "$cmd" ] || cmd='{bin}'
exec "$cmd" "$@"
"#,
    dir = real_dir.display(),
    bin = real_bin.display(),
  );
  let shim = scratch.programs("bin", &["nix", "nix-instantiate", "nix-build"], &script);
  let binary = shim.display().to_string();
  let backend = NixCli::new(&binary, Limits::default())?;
  Ok((binary, backend))
}

fn target_named(
  backend: &NixCli,
  workspace: &Workspace,
  name: &str,
) -> Result<Target, Box<dyn Error>> {
  let found = configurations(
    backend,
    workspace,
    &[name.to_owned()],
    None,
    None,
    &Run::default(),
  )?;
  let configuration = found
    .chosen
    .first()
    .cloned()
    .ok_or_else(|| format!("missing configuration {name}"))?;
  Ok(Target::new(workspace, configuration))
}

fn find<'a>(tree: &'a OptionTree, path: &[&str]) -> Option<&'a OptionInfo> {
  tree.options.iter().find(|option| {
    option.path.len() == path.len()
      && option
        .path
        .iter()
        .zip(path)
        .all(|(own, wanted)| own == wanted || is_placeholder(own))
  })
}

#[test]
#[ignore = "requires Nix"]
fn builtins_and_probes() -> TestResult {
  let scratch = Scratch::new();
  let (binary, backend) = sandboxed_nix(&scratch)?;

  assert!(matches!(
    backend.implementation()?.kind,
    Kind::CppNix | Kind::Lix
  ));
  let builtins = backend.builtins()?;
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
  let map = builtins.builtins.iter().find(|b| b.name == "map");
  assert_eq!(map.and_then(|b| b.arity), Some(2));
  assert!(map.is_some_and(|b| b.doc.is_some()));

  // Cache miss then hit.
  let cache = Cache::new(scratch.path().join("cache"));
  let section = EvalSection {
    binary,
    ..EvalSection::default()
  };
  let first = resolve_builtins(&section, Some(&cache));
  assert_eq!(first.warning, None);
  assert!(matches!(first.origin, Origin::Detected {
    cached: false,
    ..
  }));
  let second = resolve_builtins(&section, Some(&cache));
  assert!(matches!(second.origin, Origin::Detected {
    cached: true,
    ..
  }));
  assert_eq!(first.builtins, second.builtins);

  // Pipe operator probe and offline fixed-pin path calculation.
  assert!(backend.pipe_operators().is_some());
  let pin = FixedPin {
    name:   "roamgate".to_owned(),
    url:    "https://example.invalid/roamgate.tar.xz".to_owned(),
    sha256: "sha256-foCdPISPHO5cVWgdcsMEXt39ZypIByXq2rzkNHrEoIU=".to_owned(),
  };
  let answer = backend.lookup(None, &[pin])?;
  let fixed = answer
    .fixed
    .get("roamgate")
    .map(String::as_str)
    .unwrap_or_default();
  assert!(
    fixed.starts_with("/nix/store/") && fixed.ends_with("-roamgate/roamgate"),
    "{fixed}"
  );

  // Path flake input discovery + cache hit.
  let flake_dir = scratch.path().join("flake");
  nib_test::copy_tree(
    &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/inputs/flake-path-cppnix"),
    &flake_dir,
  )?;
  let _ = fs::remove_file(flake_dir.join("expected.snap"));
  let env = |name: &str| {
    (name != nib_eval::DISABLE_VARIABLE)
      .then(|| std::env::var_os(name))
      .flatten()
  };
  let discovery = discover_inputs_in(&flake_dir, &section, Some(&cache), &env);
  assert_eq!(discovery.nix, NixUse::Asked, "{discovery:?}");
  assert!(discovery.warnings.is_empty(), "{:?}", discovery.warnings);
  assert_eq!(discovery.source, InputSource::Flake);
  let root = flake_dir.canonicalize()?;
  assert_eq!(discovery.inputs.get("self"), Some(&root));
  assert_eq!(discovery.inputs.get("sub"), Some(&root.join("sub")));
  assert_eq!(discovery.inputs.get("data"), Some(&root.join("data")));
  assert_eq!(
    discovery
      .nested
      .get(&root.join("sub"))
      .and_then(|m| m.get("data")),
    Some(&root.join("data"))
  );
  assert_eq!(
    discovery.find_file("sub/flake.nix"),
    Some(root.join("sub/flake.nix"))
  );
  let again = discover_inputs_in(&flake_dir, &section, Some(&cache), &env);
  assert_eq!(again.nix, NixUse::Cached);
  assert_eq!(again.lookup_path, discovery.lookup_path);
  Ok(())
}

#[test]
#[ignore = "requires Nix"]
fn queries_eval_fixture() -> TestResult {
  let scratch = Scratch::new();
  let (_, backend) = sandboxed_nix(&scratch)?;
  let dir = scratch.path().join("workspace");
  nib_test::copy_tree(
    &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/eval"),
    &dir,
  )?;
  let dir = dir.canonicalize()?;
  let (_, flake) = nib_eval::inputs::flake::read(&dir, "/nix/store", &mut Vec::new());
  let workspace = Workspace::open(
    Contexts::outside_project(Some(dir.clone()), &[]),
    &EvalSection::default(),
    &[],
    flake.as_ref(),
  );
  let run = Run::default();

  // Configurations.
  let found = configurations(&backend, &workspace, &[], Some("machine"), None, &run)?;
  assert_eq!(
    found.chosen.first().map(Configuration::id).as_deref(),
    Some("nixosConfigurations.machine")
  );
  let listed = configurations(
    &backend,
    &workspace,
    &[
      "machine".to_owned(),
      "unbuildable".to_owned(),
      "user@machine".to_owned(),
    ],
    None,
    None,
    &run,
  )?;
  let ids = listed
    .chosen
    .iter()
    .map(Configuration::id)
    .collect::<Vec<_>>();
  assert_eq!(ids, [
    "nixosConfigurations.machine",
    "nixosConfigurations.unbuildable",
    "homeConfigurations.user@machine",
  ]);
  let machine = target_named(&backend, &workspace, "machine")?;
  let unbuildable = target_named(&backend, &workspace, "unbuildable")?;
  let home = target_named(&backend, &workspace, "user@machine")?;

  // Option tree.
  let tree = OptionTreeQuery::from(machine.clone()).evaluate(&backend, &workspace, &run)?;
  assert!(tree.excluded.is_empty(), "{:?}", tree.excluded);
  assert!(find(&tree, &["services", "web", "fragile"]).is_some_and(|o| !o.incomplete));
  let port = find(&tree, &["services", "web", "port"]).ok_or("missing port")?;
  assert_eq!(port.shape, TypeShape::Int);
  assert_eq!(port.description.as_deref(), Some("The port."));
  assert_eq!(
    port.declarations.first().map(|d| d.file.clone()),
    Some(dir.join("system.nix"))
  );
  assert_eq!(
    find(&tree, &["services", "web", "mode"]).map(|o| &o.shape),
    Some(&TypeShape::Enum {
      values: vec!["quiet".into(), "loud".into()],
    })
  );
  assert!(find(&tree, &["services", "web", "secret"]).is_some());
  assert_eq!(
    find(&tree, &["services", "web", "users"]).map(|o| &o.shape),
    Some(&TypeShape::AttrsOf {
      element: Box::new(TypeShape::Submodule {
        freeform:       false,
        class:          None,
        shorthand_only: false,
      }),
    })
  );
  assert_eq!(
    find(&tree, &["services", "web", "users", "alice", "groups"])
      .map(|o| o.path.join("."))
      .as_deref(),
    Some("services.web.users.<name>.groups")
  );
  assert!(
    find(&tree, &[
      "services", "web", "users", "<name>", "_module", "args"
    ])
    .is_none()
  );
  assert_eq!(
    find(&tree, &["services", "web", "oldPort"]).map(|o| &o.status),
    Some(&Status::Renamed {
      to: "services.web.port".to_owned(),
    })
  );
  assert_eq!(
    find(&tree, &["services", "web", "gone"]).map(|o| &o.status),
    Some(&Status::Removed {
      message: "Set services.web.port instead.".to_owned(),
    })
  );

  // Option detail.
  let path = |text: &str| text.split('.').map(str::to_owned).collect::<Vec<_>>();
  let port_path = path("services.web.port");
  let detail = option_detail(
    &backend,
    &workspace,
    &machine,
    &port_path,
    Some(&port_path),
    &run,
  )?;
  assert_eq!(detail.default.as_deref(), Some("80"));
  assert_eq!(detail.example.as_deref(), Some("8080"));
  assert_eq!(detail.value, Some(Ok("80".to_owned())));
  assert!(
    detail
      .definitions
      .iter()
      .flatten()
      .any(|d| d.file == dir.join("configuration.nix"))
  );
  let secret = option_detail(
    &backend,
    &workspace,
    &machine,
    &path("services.web.secret"),
    None,
    &run,
  )?;
  assert!(secret.default.is_none());
  let shell_template = path("services.web.users.<name>.shell");
  let shell_instance = path("services.web.users.alice.shell");
  let shell = option_detail(
    &backend,
    &workspace,
    &machine,
    &shell_template,
    Some(&shell_instance),
    &run,
  )?;
  assert_eq!(shell.value, Some(Ok("\"sh\"".to_owned())));
  let fragile_path = path("services.web.fragile");
  let fragile = option_detail(
    &backend,
    &workspace,
    &machine,
    &fragile_path,
    Some(&fragile_path),
    &run,
  )?;
  assert!(fragile.default.is_none());
  assert_eq!(fragile.example.as_deref(), Some("\"sturdy\""));
  assert_eq!(fragile.value, None);
  assert_eq!(fragile.definitions, Ok(Vec::new()));
  let failing = option_detail(
    &backend,
    &workspace,
    &unbuildable,
    &port_path,
    Some(&port_path),
    &run,
  )?;
  assert_eq!(failing.default.as_deref(), Some("80"));
  assert_eq!(failing.example.as_deref(), Some("8080"));
  assert!(matches!(&failing.value, Some(Err(f)) if f.message.contains("missing")));
  assert!(failing.definitions.is_err());

  // Packages & aliases.
  let names = PackageNamesQuery::from(machine.clone()).evaluate(&backend, &workspace, &run)?;
  let alias_of = |wanted: &str| {
    names
      .names
      .iter()
      .find(|n| n.name == wanted)
      .map(|n| n.alias)
  };
  assert_eq!(alias_of("hello"), Some(Some(false)));
  assert_eq!(alias_of("overriddenAlias"), Some(Some(false)));
  assert_eq!(alias_of("oldHello"), Some(Some(true)));
  let hello = package_detail(&backend, &workspace, &machine, &path("hello"), &run)?;
  let info = hello.value.as_ref().ok().ok_or("missing hello info")?;
  assert_eq!(info.version.as_deref(), Some("1.0"));
  assert_eq!(
    info.position.as_ref().map(|p| p.file.clone()),
    Some(dir.join("system.nix"))
  );
  let removed = package_detail(&backend, &workspace, &machine, &path("removedPkg"), &run)?;
  assert!(matches!(&removed.value, Err(f) if f.message == "removedPkg has been removed"));

  // Module graph.
  let graph = ModuleGraphQuery::from(machine.clone()).evaluate(&backend, &workspace, &run)?;
  assert!(matches!(graph, ModuleGraph::Available { .. }));
  assert!(graph.has_file(&dir.join("configuration.nix")));
  assert!(!graph.has_file(&dir.join("broken.nix")));

  // Diagnostics.
  let checks = diagnostics(&backend, &workspace, &machine, &run)?;
  assert_eq!(
    checks
      .assertions
      .iter()
      .map(|c| c.message.as_str())
      .collect::<Vec<_>>(),
    ["services.web.port must be below 100"]
  );
  assert_eq!(
    checks.assertions.first().and_then(|c| c.file.clone()),
    Some(dir.join("system.nix"))
  );
  assert!(
    checks
      .warnings
      .iter()
      .any(|c| c.message == "the stand-in module system warns")
  );
  assert_eq!(checks.toplevel, Toplevel::Skipped);

  let broken_checks = diagnostics(&backend, &workspace, &unbuildable, &run)?;
  assert!(matches!(
    &broken_checks.toplevel,
    Toplevel::Failed { failure }
      if failure.message.contains("'missing'")
        && failure
          .position
          .iter()
          .chain(failure.trace.iter().filter_map(|f| f.position.as_ref()))
          .any(|p| p.file == dir.join("broken.nix"))
  ));

  let home_checks = diagnostics(&backend, &workspace, &home, &run)?;
  assert!(matches!(
    &home_checks.toplevel,
    Toplevel::Evaluated { drv_path } if drv_path.ends_with("-toplevel.drv")
  ));
  Ok(())
}

#[test]
#[ignore = "requires Nix"]
fn evaluation_errors_are_structured() -> TestResult {
  let scratch = Scratch::new();
  let (_, backend) = sandboxed_nix(&scratch)?;

  let result = backend.eval(
    "let f = x: x.missing; in { a = f { }; }",
    &Context::default(),
    &Run::default(),
  );
  assert!(matches!(
    result,
    Err(EvalError::Evaluation(ref failure))
      if failure.message == "attribute 'missing' missing" && failure.position.is_none()
  ));
  assert_eq!(
    backend.eval("{ a = [ 1 \"x\" ]; }", &Context::default(), &Run::default())?,
    serde_json::json!({ "a": [1, "x"] })
  );
  Ok(())
}

#[test]
#[ignore = "requires Nix"]
fn fills_in_a_fixed_output_hash() -> TestResult {
  let scratch = Scratch::new();
  let (_, backend) = sandboxed_nix(&scratch)?;
  let file = scratch.write("source.txt", "nib\n");
  let expression = format!(
    r#"derivation {{
  name = "source";
  system = "builtin";
  builder = "builtin:fetchurl";
  url = "file://${{{}}}";
  outputHashMode = "flat";
  outputHashAlgo = "sha256";
  outputHash = "";
}}"#,
    file.display()
  );
  let outcome = backend.fixed_output_hash(&expression, &Context::default(), &Run::default())?;
  // `printf 'nib\n' | sha256sum`, in SRI form.
  assert!(matches!(
    outcome,
    HashOutcome::Mismatch { ref got, .. }
      if got == "sha256-6Pm9uuLZeesK1ukQQYdU+HkU1EGKnBTbHcqsuDe4wLY="
  ));
  Ok(())
}
