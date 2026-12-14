//! Set `NIB_MEASURE` to a workspace to print query times and result sizes.
//! Use `NIB_MEASURE_NIX` to select a binary or a memory-reporting wrapper.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]

use std::{
  path::PathBuf,
  time::{Duration, Instant},
};

use nib_analysis::config::EvalSection;
use nib_eval::{
  Limits,
  NixCli,
  Run,
  discover_inputs,
  query::{
    diagnostics::diagnostics,
    graph::{ModuleGraph, module_graph},
    options::option_tree,
    packages::package_names,
  },
  target::{Target, configurations, host_name},
  workspace::Workspace,
};

#[test]
fn measure_a_real_configuration() {
  let Some(root) = std::env::var_os("NIB_MEASURE").map(PathBuf::from) else {
    return;
  };
  let binary = std::env::var("NIB_MEASURE_NIX").unwrap_or_else(|_| "nix".to_owned());
  let section = EvalSection::default();
  let limits = Limits {
    timeout: Duration::from_secs(120),
    ..Limits::from_config(&section)
  };
  let backend = NixCli::new(&binary, limits);
  assert!(backend.is_ok(), "{backend:?}");
  let backend = backend.unwrap_or_else(|_| unreachable!());
  let discovery = discover_inputs(&root, &section, None);
  let workspace = Workspace::open(
    &root,
    &section,
    &discovery.lookup_path,
    discovery.flake.as_ref(),
  );
  let run = Run {
    limits,
    ..Run::default()
  };
  let time = |label: &str, started: Instant, size: String| {
    println!("{label}: {:.2?} ({size})", started.elapsed());
  };

  let started = Instant::now();
  let found = configurations(
    &backend,
    &workspace,
    None,
    host_name().as_deref(),
    None,
    &run,
  );
  assert!(found.is_ok(), "{found:?}");
  let found = found.unwrap_or_else(|_| unreachable!());
  time(
    "configurations",
    started,
    format!("{} found", found.all.len()),
  );
  let Some(configuration) = found.chosen().cloned() else {
    return;
  };
  println!("target: {}", configuration.id());
  let target = Target::new(&workspace, configuration);

  let started = Instant::now();
  let tree = option_tree(&backend, &workspace, &target, &[], &run);
  assert!(tree.is_ok(), "{tree:?}");
  let tree = tree.unwrap_or_else(|_| unreachable!());
  let truncated = tree.options.iter().filter(|o| o.truncated).count();
  let bytes = serde_json::to_string(&tree).map_or(0, |json| json.len());
  time(
    "option tree",
    started,
    format!(
      "{} options, {truncated} truncated, excluded {:?}, {} KiB",
      tree.options.len(),
      tree.excluded,
      bytes / 1024
    ),
  );

  let started = Instant::now();
  let names = package_names(&backend, &workspace, &target, &run);
  assert!(names.is_ok(), "{names:?}");
  let names = names.unwrap_or_else(|_| unreachable!());
  let aliases = names.names.iter().filter(|n| n.alias == Some(true)).count();
  time(
    "package names",
    started,
    format!("{} names, {aliases} aliases", names.names.len()),
  );

  let started = Instant::now();
  let graph = module_graph(&backend, &workspace, &target, &run);
  assert!(graph.is_ok(), "{graph:?}");
  let size = match graph.unwrap_or(ModuleGraph::Unavailable) {
    ModuleGraph::Available { files, .. } => {
      format!("{} module files", files.len())
    },
    ModuleGraph::Unavailable => "unavailable".to_owned(),
  };
  time("module graph", started, size);

  let started = Instant::now();
  let checks = diagnostics(&backend, &workspace, &target, &run);
  assert!(checks.is_ok(), "{checks:?}");
  let checks = checks.unwrap_or_else(|_| unreachable!());
  time(
    "diagnostics",
    started,
    format!(
      "{} failed assertions, {} warnings, checks error {:?}, toplevel {:?}",
      checks.assertions.len(),
      checks.warnings.len(),
      checks.checks.as_ref().map(|failure| &failure.message),
      checks.toplevel
    ),
  );
}
