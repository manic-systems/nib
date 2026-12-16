//! Set `NIB_TEST_EVAL=1` to query a scratch flake with the installed Nix.
//! `NIB_TEST_NIXPKGS` selects the local checkout. `NIB_TEST_LIX` names a Lix
//! `bin` directory and `NIB_TEST_IETS` an iets executable for read-only
//! queries. The fixed-output build uses a scratch store.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{
  fs,
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use nib_analysis::config::EvalSection;
use nib_eval::{
  Context,
  EvalError,
  HashOutcome,
  Limits,
  NixCli,
  Run,
  query::{
    diagnostics::{Toplevel, diagnostics},
    graph::{ModuleGraph, module_graph},
    options::{Status, TypeShape, option_detail, option_tree},
    packages::{package_detail, package_names},
  },
  target::{Target, configurations},
  workspace::Workspace,
};
use nib_test::Scratch;

fn enabled() -> bool {
  std::env::var_os("NIB_TEST_EVAL").is_some_and(|value| value == "1")
}

fn nixpkgs() -> Option<PathBuf> {
  std::env::var_os("NIB_TEST_NIXPKGS")
    .map(PathBuf::from)
    .or_else(|| {
      std::env::var_os("HOME").map(|home| PathBuf::from(home).join("git/github.com/nixos/nixpkgs"))
    })
    .filter(|path| path.join("lib/modules.nix").is_file())
}

fn workspace(nixpkgs: &Path) -> Scratch {
  let scratch = Scratch::new();
  let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/eval/workspace");
  assert!(scratch.copy_from(&fixture).is_ok());
  let lock = fs::read_to_string(scratch.path().join("flake.lock.in")).unwrap_or_default();
  scratch.write(
    "flake.lock",
    &lock.replace("@nixpkgs@", &nixpkgs.display().to_string()),
  );
  scratch
}

#[expect(clippy::panic, reason = "a requested test backend must be installed")]
fn backends() -> Vec<(String, NixCli)> {
  let limits = Limits {
    timeout:       Duration::from_secs(60),
    max_memory_mb: Some(4096),
  };
  let mut binaries = vec![("nix", PathBuf::from("nix"))];
  if let Some(lix) = std::env::var_os("NIB_TEST_LIX") {
    binaries.push(("lix", PathBuf::from(lix).join("nix")));
  }
  if let Some(binary) = std::env::var_os("NIB_TEST_IETS") {
    binaries.push(("iets", PathBuf::from(binary)));
  }
  binaries
    .into_iter()
    .map(|(name, binary)| {
      let backend = NixCli::new(&binary.display().to_string(), limits)
        .unwrap_or_else(|error| panic!("{name}: {error}"));
      (name.to_owned(), backend)
    })
    .collect()
}

fn target_named(backend: &NixCli, workspace: &Workspace, name: &str) -> Target {
  let found = configurations(backend, workspace, Some(name), None, None, &Run::default());
  assert!(found.is_ok(), "{found:?}");
  let found = found.unwrap_or_else(|_| unreachable!());
  let configuration = found.chosen().cloned();
  assert!(configuration.is_some());
  Target::new(workspace, configuration.unwrap_or_else(|| unreachable!()))
}

#[test]
fn queries_the_fixture_flake() {
  if !enabled() {
    return;
  }
  let Some(nixpkgs) = nixpkgs() else {
    assert!(
      std::env::var_os("NIB_TEST_NIXPKGS").is_none(),
      "invalid NIB_TEST_NIXPKGS"
    );
    eprintln!("skipped: no nixpkgs checkout; set NIB_TEST_NIXPKGS");
    return;
  };
  for (name, backend) in backends() {
    let started = Instant::now();
    let scratch = workspace(&nixpkgs);
    let dir = scratch.path();
    let (_, flake) = nib_eval::inputs::flake::read(dir, "/nix/store", &mut Vec::new());
    let workspace = Workspace::open(dir, &EvalSection::default(), &[], flake.as_ref());
    let run = Run::default();

    // Configurations: listed without evaluating any, chosen in order.
    let found = configurations(&backend, &workspace, None, Some("machine"), None, &run);
    assert!(found.is_ok(), "{name}: {found:?}");
    let found = found.unwrap_or_else(|_| unreachable!());
    let ids = found
      .all
      .iter()
      .map(nib_eval::target::Configuration::id)
      .collect::<Vec<_>>();
    assert_eq!(ids, [
      "nixosConfigurations.broken",
      "nixosConfigurations.machine",
      "homeConfigurations.user@machine",
    ]);
    assert_eq!(
      found
        .chosen()
        .map(nib_eval::target::Configuration::id)
        .as_deref(),
      Some("nixosConfigurations.machine")
    );
    let machine = target_named(&backend, &workspace, "machine");

    // The option tree.
    let tree = option_tree(&backend, &workspace, &machine, &[], &run);
    assert!(tree.is_ok(), "{name}: {tree:?}");
    let tree = tree.unwrap_or_else(|_| unreachable!());
    assert_eq!(tree.excluded, ["fixture.fragile"]);
    assert!(
      tree
        .find(&["fixture", "fragile"])
        .is_some_and(|o| o.incomplete)
    );
    let greeting = tree.find(&["fixture", "greeting"]);
    assert!(greeting.is_some());
    let greeting = greeting.unwrap_or_else(|| unreachable!());
    assert_eq!(greeting.shape, TypeShape::String);
    assert_eq!(greeting.default.as_deref(), Some("\"hello\""));
    assert_eq!(greeting.example.as_deref(), Some("\"hi\""));
    assert_eq!(greeting.description.as_deref(), Some("What to say."));
    assert_eq!(
      greeting.declarations.first().map(|d| d.file.clone()),
      Some(dir.join("modules/options.nix"))
    );
    assert_eq!(greeting.declarations.first().and_then(|d| d.line), Some(7));
    let mode = tree.find(&["fixture", "mode"]).map(|o| o.shape.clone());
    assert_eq!(
      mode,
      Some(TypeShape::Enum {
        values: vec!["quiet".into(), "loud".into()],
      })
    );
    let secret = tree.find(&["fixture", "secret"]);
    assert!(secret.is_some_and(|o| o.default.is_none()));
    let users = tree.find(&["fixture", "users"]).map(|o| o.shape.clone());
    assert_eq!(
      users,
      Some(TypeShape::AttrsOf {
        element: Box::new(TypeShape::Submodule { freeform: None }),
      })
    );
    let groups = tree.find(&["fixture", "users", "alice", "groups"]);
    assert_eq!(
      groups.map(|o| o.path.join(".")).as_deref(),
      Some("fixture.users.<name>.groups")
    );
    assert!(
      tree
        .find(&["fixture", "users", "<name>", "_module", "args"])
        .is_none()
    );
    let old = tree.find(&["fixture", "oldGreeting"]);
    assert_eq!(
      old.map(|o| o.status.clone()),
      Some(Status::Renamed {
        to: "fixture.greeting".to_owned(),
      })
    );
    let gone = tree.find(&["fixture", "gone"]).map(|o| o.status.clone());
    assert_eq!(
      gone,
      Some(Status::Removed {
        message: "Set fixture.greeting instead.".to_owned(),
      })
    );

    // One option in detail.
    let path = |text: &str| text.split('.').map(str::to_owned).collect::<Vec<_>>();
    let detail = option_detail(&backend, &workspace, &machine, &path("fixture.count"), &run);
    assert!(detail.is_ok(), "{name}: {detail:?}");
    let detail = detail.unwrap_or_else(|_| unreachable!());
    assert_eq!(detail.value, Ok(Some("5".to_owned())));
    let files = detail
      .definitions
      .iter()
      .flatten()
      .map(|d| d.file.clone())
      .collect::<Vec<_>>();
    assert!(files.contains(&dir.join("hosts/machine.nix")), "{files:?}");
    let shell = option_detail(
      &backend,
      &workspace,
      &machine,
      &path("fixture.users.alice.shell"),
      &run,
    );
    assert_eq!(
      shell.ok().map(|d| d.value),
      Some(Ok(Some("\"sh\"".to_owned())))
    );
    let broken = target_named(&backend, &workspace, "broken");
    let failing = option_detail(
      &backend,
      &workspace,
      &broken,
      &path("fixture.greeting"),
      &run,
    );
    assert!(failing.is_ok(), "{name}: {failing:?}");
    let failing = failing.unwrap_or_else(|_| unreachable!());
    assert!(
      matches!(&failing.value, Err(failure) if failure.message.contains("missing")),
      "{failing:?}"
    );
    assert!(failing.definitions.is_err(), "{failing:?}");

    // Packages: the overlay counts, aliases are marked.
    let names = package_names(&backend, &workspace, &machine, &run);
    assert!(names.is_ok(), "{name}: {names:?}");
    let names = names.unwrap_or_else(|_| unreachable!());
    let alias_of = |wanted: &str| {
      names
        .names
        .iter()
        .find(|n| n.name == wanted)
        .map(|n| n.alias)
    };
    assert_eq!(alias_of("nib-fixture-hello"), Some(Some(false)));
    assert_eq!(alias_of("hello"), Some(Some(false)));
    assert!(names.names.iter().any(|n| n.alias == Some(true)));
    let hello = package_detail(&backend, &workspace, &machine, &path("hello"), &run);
    assert!(hello.is_ok(), "{name}: {hello:?}");
    let hello = hello.unwrap_or_else(|_| unreachable!());
    let info = hello.value.as_ref().ok();
    assert!(info.is_some_and(|i| i.version.is_some()), "{hello:?}");
    assert!(
      info
        .and_then(|i| i.position.as_ref())
        .is_some_and(|p| p.file.starts_with(&nixpkgs))
    );
    let removed = package_detail(
      &backend,
      &workspace,
      &machine,
      &path("nib-fixture-removed"),
      &run,
    );
    assert!(
      matches!(&removed, Ok(detail) if matches!(&detail.value, Err(failure) if failure.message == "nib-fixture-removed has been removed")),
      "{removed:?}"
    );

    // The module graph.
    let graph = module_graph(&backend, &workspace, &machine, &run);
    assert!(graph.is_ok(), "{name}: {graph:?}");
    let graph = graph.unwrap_or_else(|_| unreachable!());
    assert!(matches!(graph, ModuleGraph::Available { .. }));
    assert_eq!(
      graph.membership(&dir.join("modules/options.nix")),
      Some(true)
    );
    assert_eq!(graph.membership(&dir.join("hosts/machine.nix")), Some(true));
    assert_eq!(graph.membership(&dir.join("hosts/broken.nix")), Some(false));

    // Diagnostics: a failed assertion and a warning; a broken toplevel.
    let checks = diagnostics(&backend, &workspace, &machine, &run);
    assert!(checks.is_ok(), "{name}: {checks:?}");
    let checks = checks.unwrap_or_else(|_| unreachable!());
    assert_eq!(
      checks
        .assertions
        .iter()
        .map(|c| c.message.as_str())
        .collect::<Vec<_>>(),
      ["fixture.count must be below 3"]
    );
    assert_eq!(
      checks.assertions.first().and_then(|c| c.file.clone()),
      Some(dir.join("modules/options.nix"))
    );
    let warnings = checks
      .warnings
      .iter()
      .map(|c| c.message.clone())
      .collect::<Vec<_>>();
    assert!(
      warnings.contains(&"fixture.mode is loud".to_owned()),
      "{warnings:?}"
    );
    assert!(
      checks.warnings.iter().any(|c| {
        c.message.contains("has been renamed")
          && c.mentioned.contains(&dir.join("hosts/machine.nix"))
      }),
      "{warnings:?}"
    );
    assert_eq!(checks.toplevel, Toplevel::Skipped);
    let broken_checks = diagnostics(&backend, &workspace, &broken, &run);
    assert!(broken_checks.is_ok(), "{name}: {broken_checks:?}");
    let broken_checks = broken_checks.unwrap_or_else(|_| unreachable!());
    match &broken_checks.toplevel {
      Toplevel::Failed { failure } => {
        assert!(failure.message.contains("'missing'"), "{failure:?}");
        let position = failure
          .position
          .iter()
          .chain(failure.trace.iter().filter_map(|f| f.position.as_ref()))
          .any(|p| p.file == dir.join("hosts/broken.nix"));
        assert!(position, "{failure:?}");
      },
      other => panic!("{name}: {other:?}"),
    }
    let home = target_named(&backend, &workspace, "user@machine");
    let home_checks = diagnostics(&backend, &workspace, &home, &run);
    assert!(
      matches!(&home_checks, Ok(d) if matches!(d.toplevel, Toplevel::Evaluated { .. })),
      "{home_checks:?}"
    );

    eprintln!("{name} query suite completed in {:?}", started.elapsed());
  }
}

#[test]
fn evaluation_errors_are_structured() {
  if !enabled() {
    return;
  }
  for (name, backend) in backends() {
    let result = backend.eval(
      "let f = x: x.missing; in { a = f { }; }",
      &Context::default(),
      &Run::default(),
    );
    match result {
      Err(EvalError::Evaluation(failure)) => {
        assert_eq!(failure.message, "attribute 'missing' missing", "{name}");
        // Every frame is in the expression itself, `«string»`, which is
        // nib's own code and dropped.
        assert_eq!(failure.position, None, "{name}: {failure:?}");
      },
      other => panic!("{name}: {other:?}"),
    }
    let ok = backend.eval("{ a = [ 1 \"x\" ]; }", &Context::default(), &Run::default());
    assert_eq!(
      ok.ok(),
      Some(serde_json::json!({ "a": [1, "x"] })),
      "{name}"
    );
  }
}

#[test]
fn fills_in_a_fixed_output_hash() {
  if !enabled() {
    return;
  }
  for (name, backend) in backends() {
    if name == "iets" {
      continue;
    }
    let scratch = Scratch::new();
    let file = scratch.write("source.txt", "nib\n");
    let expression = format!(
      "derivation {{ name = \"source\"; system = \"builtin\"; builder = \
       \"builtin:fetchurl\"; url = \"file://${{{}}}\"; outputHashMode = \"flat\"; \
       outputHashAlgo = \"sha256\"; outputHash = \"\"; }}",
      file.display()
    );
    let store = scratch.path().join("store");
    let root = store.display();
    let real_dir = backend
      .canonical()
      .parent()
      .unwrap_or_else(|| Path::new(""))
      .display();
    let script = format!(
      r#"#!/bin/sh
export NIX_CONF_DIR='{root}'
export NIX_REMOTE='local?store={root}/store&state={root}/state&log={root}/log'
export NIX_CONFIG='sandbox = false'
exec '{real_dir}/'"${{0##*/}}" "$@"
"#
    );
    let shim = scratch.programs("bin", &["nix", "nix-build"], &script);
    let isolated = NixCli::new(&shim.display().to_string(), Limits::default());
    assert!(isolated.is_ok(), "{name}: {isolated:?}");
    let isolated = isolated.unwrap_or_else(|_| unreachable!());
    let outcome = isolated.fixed_output_hash(&expression, &Context::default(), &Run::default());
    // `printf 'nib\n' | sha256sum`, in SRI form.
    assert_eq!(
      outcome.as_ref().ok().and_then(|outcome| {
        match outcome {
          HashOutcome::Mismatch { got, .. } => Some(got.as_str()),
          HashOutcome::Matched => None,
        }
      }),
      Some(EXPECTED_HASH),
      "{name}: {outcome:?}"
    );
  }
}

const EXPECTED_HASH: &str = "sha256-6Pm9uuLZeesK1ukQQYdU+HkU1EGKnBTbHcqsuDe4wLY=";
