use std::{
  env,
  fs,
  io::{self, IsTerminal, Read},
  path::{Path, PathBuf},
  process::ExitCode,
  sync::Arc,
};

use nib_analysis::{
  Database,
  Inputs,
  line_index,
  resolve::normalise,
  types::Evaluation,
  workspace,
};
use nib_config::{self as config, Config, EvalSection};
use nib_eval::Builtins;
use nib_lint::{FixMode, FixpointStatus, LintConfig, Style, fix_to_fixpoint, prepare_lints};

use crate::{
  cli::{CheckArgs, Format},
  error::CliError,
  format::{self, FileReport},
  write,
};

struct Input {
  display: String,
  path:    PathBuf,
  text:    Arc<str>,
}

pub(crate) fn run(args: &CheckArgs) -> Result<ExitCode, CliError> {
  let cwd = env::current_dir().map_err(CliError::CurrentDir)?;
  let (lint, eval, root) = lint_config(args, &cwd)?;
  let resolution = nib_eval::resolve_builtins(&eval, nib_eval::Cache::user().as_ref());
  if let Some(warning) = &resolution.warning {
    eprintln!("nib: warning: {warning}");
  }
  let discovery = discover_inputs(&root, &eval);
  let (evaluation, mut failed) = if args.eval {
    match evaluate(&root, &eval, &discovery) {
      Evaluated::Complete(evaluation) => (Some(evaluation), false),
      Evaluated::Partial(evaluation) => (Some(evaluation), true),
      Evaluated::Failed => (None, true),
    }
  } else {
    (None, false)
  };
  let setup = Setup {
    builtins: &resolution.builtins,
    names: discovery.analysis_inputs(&root),
    pipe_operators: resolution.pipe_operators_enabled(),
    evaluation,
  };
  let mode = if args.unsafe_fixes || lint.unsafe_fixes() {
    FixMode::SafeAndUnsafe
  } else {
    FixMode::Safe
  };

  let (mut inputs, discover_failed) = if args.stdin {
    let mut text = String::new();
    io::stdin()
      .read_to_string(&mut text)
      .map_err(CliError::Stdin)?;
    let name = args.stdin_filename.as_deref().unwrap_or("<stdin>");
    let input = Input {
      display: name.to_owned(),
      path:    cwd.join(name),
      text:    text.into(),
    };
    (vec![input], false)
  } else {
    discover(&args.paths, &cwd)
  };
  failed |= discover_failed;

  let shellcheck = nib_eval::shellcheck::ShellCheck::discover();
  if shellcheck.is_none()
    && args
      .only
      .iter()
      .chain(&args.select)
      .any(|name| name == "shellcheck")
  {
    eprintln!("nib: warning: ShellCheck unavailable, skipping Bash diagnostics");
  }
  let mut reports = analyse(&inputs, &lint, &setup, shellcheck.as_ref());
  if args.fix {
    let (fixed_files, applied) = fix(&mut inputs, &reports, &lint, &setup, mode, args.stdin);
    failed |= fixed_files.is_none();
    eprintln!("{}", match (applied, fixed_files) {
      (0, _) => String::from("No fixes applied."),
      (count, Some(files)) => {
        format!(
          "Applied {count} fix{} in {files} file{}.",
          if count == 1 { "" } else { "es" },
          if files == 1 { "" } else { "s" }
        )
      },
      (count, None) => format!("Applied {count} fixes. Some files failed."),
    });
    if args.stdin {
      let text = inputs.first().map(|input| input.text.to_string());
      write(&mut io::stdout(), &text.unwrap_or_default())?;
    }
    if applied > 0 {
      reports = analyse(&inputs, &lint, &setup, shellcheck.as_ref());
    }
  }

  // With `--stdin --fix` stdout carries the fixed text.
  let to_stderr = args.stdin && args.fix;
  let colour = if to_stderr {
    io::stderr().is_terminal()
  } else {
    io::stdout().is_terminal()
  } && env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
  let style = if colour { Style::Ansi } else { Style::Plain };
  let output = match args.format {
    Format::Human => format::human(&reports, style),
    Format::Json => format::json(&reports)?,
    Format::Errfmt => format::errfmt(&reports),
    Format::Github => format::github(&reports),
  };
  if to_stderr {
    write(&mut io::stderr(), &output)?;
  } else {
    write(&mut io::stdout(), &output)?;
  }
  if args.format == Format::Human {
    eprint!("{}", format::summary(&reports));
  }

  let [errors, warnings, _] = format::counts(&reports);
  Ok(if failed {
    ExitCode::from(2)
  } else if errors + warnings > 0 {
    ExitCode::from(1)
  } else {
    ExitCode::SUCCESS
  })
}

// `--only` bypasses all config layers, including [eval], and uses the current
// directory as root.
fn lint_config(
  args: &CheckArgs,
  cwd: &Path,
) -> Result<(LintConfig, EvalSection, PathBuf), CliError> {
  if !args.only.is_empty() {
    let selectors = args.only.iter().map(String::as_str).collect::<Vec<_>>();
    let lint = LintConfig::only(&selectors)?.with_root(Some(cwd.to_owned()));
    return Ok((lint, EvalSection::default(), cwd.to_owned()));
  }
  let user = config::user_files();
  let (root, mut config) = if let Some(path) = &args.config {
    // `--config` replaces only the project layer.
    let root =
      Config::root_of(&normalise(&cwd.join(path))).map_or_else(|| cwd.to_owned(), Path::to_owned);
    let mut layers = config::Layers::user(&user)?;
    layers.add_required_file(path, config::Layer::Project)?;
    (root, layers.finish()?)
  } else {
    let (root, config) = Config::discover(cwd, &user)?;
    (root.unwrap_or_else(|| cwd.to_owned()), config)
  };
  config.lint.select.extend(args.select.iter().cloned());
  config.lint.ignore.extend(args.ignore.iter().cloned());
  let lint = LintConfig::new(&config, Some(root.clone()))?;
  Ok((lint, config.eval, root))
}

struct Setup<'a> {
  builtins:       &'a Builtins,
  names:          Inputs,
  pipe_operators: bool,
  evaluation:     Option<Arc<dyn Evaluation>>,
}

fn discover_inputs(root: &Path, eval: &EvalSection) -> nib_eval::Discovery {
  let discovery = nib_eval::discover_inputs(root, eval, nib_eval::Cache::user().as_ref());
  for warning in &discovery.warnings {
    eprintln!("nib: warning: {warning}");
  }
  discovery
}

enum Evaluated {
  Complete(Arc<dyn Evaluation>),
  Partial(Arc<dyn Evaluation>),
  Failed,
}

/// Evaluates the configuration `--eval` asks for. Returns
/// [`Evaluated::Partial`] when part of it failed, with whatever could still be
/// answered.
fn evaluate(root: &Path, eval: &EvalSection, discovery: &nib_eval::Discovery) -> Evaluated {
  if !nib_eval::enabled() {
    eprintln!("nib: `--eval` disabled by `NIB_EVAL=0`");
    return Evaluated::Failed;
  }
  let cancel = nib_eval::Cancel::new();
  let opened = nib_eval::snapshot::open(root, eval, Some(discovery), nib_eval::Cache::user())
    .and_then(|(session, _events)| {
      let target = nib_eval::snapshot::target(&session, eval, &cancel)?;
      Ok((session, target))
    });
  let (session, target) = match opened {
    Ok((session, Some(target))) => (session, target),
    Ok((_, None)) => {
      eprintln!(
        "nib: no configuration in {}. Set `[eval] configuration`",
        root.display()
      );
      return Evaluated::Failed;
    },
    Err(error) => {
      eprintln!(
        "nib: evaluating {}: {}",
        root.display(),
        nib_eval::error_chain(&error)
      );
      return Evaluated::Failed;
    },
  };
  eprintln!("nib: evaluating {}", target.configuration.id());
  let (answers, errors) = nib_eval::snapshot::run(&session, &target);
  for error in &errors {
    eprintln!("nib: evaluating {error}");
  }
  let entry = nib_eval::snapshot::entry_file(session.workspace(), &target);
  let root = &session.workspace().root;
  let snapshot =
    nib_eval::snapshot::EvalSnapshot::new(target.configuration.id(), false, answers, root, &entry);
  let evaluation: Arc<dyn Evaluation> = Arc::new(nib_eval::snapshot::WorkspaceEvaluation {
    root:    root.clone(),
    targets: vec![Arc::new(snapshot)],
  });
  if errors.is_empty() {
    Evaluated::Complete(evaluation)
  } else {
    Evaluated::Partial(evaluation)
  }
}

/// Reports unreadable paths and returns the remaining inputs with a failure
/// flag.
fn discover(paths: &[PathBuf], cwd: &Path) -> (Vec<Input>, bool) {
  let default = [PathBuf::from(".")];
  let paths = if paths.is_empty() {
    &default[..]
  } else {
    paths
  };
  let mut failed = false;
  let mut found: Vec<(String, PathBuf)> = Vec::new();
  for root in paths {
    if root.is_file() {
      found.push((display(root), cwd.join(root)));
      continue;
    }
    if !root.exists() {
      eprintln!("nib: {}: no such file or directory", root.display());
      failed = true;
      continue;
    }
    for entry in workspace::nix_files(root) {
      match entry {
        Ok(path) => found.push((display(&path), cwd.join(&path))),
        Err(error) => {
          eprintln!("nib: {error}");
          failed = true;
        },
      }
    }
  }
  // Keep diagnostics stable across walk orders and overlapping roots.
  found.sort();
  found.dedup_by(|left, right| left.1 == right.1);
  let mut inputs = Vec::new();
  for (display, path) in found {
    match fs::read_to_string(&path) {
      Ok(text) => {
        inputs.push(Input {
          display,
          path,
          text: text.into(),
        });
      },
      Err(error) => {
        eprintln!("nib: {display}: {error}");
        failed = true;
      },
    }
  }
  (inputs, failed)
}

fn display(path: &Path) -> String {
  path
    .strip_prefix(".")
    .unwrap_or(path)
    .to_string_lossy()
    .into_owned()
}

fn database(inputs: &[Input], setup: &Setup<'_>) -> (Database, Vec<nib_analysis::SourceFile>) {
  let mut db = Database::new();
  db.set_settings(setup.builtins.globals.clone(), setup.pipe_operators);
  db.set_builtins(setup.builtins.names(), setup.builtins.impure_names());
  db.set_inputs(setup.names.clone());
  db.set_evaluation(setup.evaluation.clone());
  // Use the same paths as import resolution, keeping the original paths for I/O.
  let files: Vec<_> = inputs
    .iter()
    .map(|input| db.set_file(normalise(&input.path), Arc::clone(&input.text)))
    .collect();
  // Restrict reverse import searches to the files being checked.
  db.set_workspace(files.iter().map(|file| file.path(&db).clone()));
  (db, files)
}

fn analyse(
  inputs: &[Input],
  lint: &LintConfig,
  setup: &Setup<'_>,
  shellcheck: Option<&nib_eval::shellcheck::ShellCheck>,
) -> Vec<FileReport> {
  let cancel = nib_eval::Cancel::new();
  let (db, files) = database(inputs, setup);
  inputs
    .iter()
    .zip(files)
    .map(|(input, file)| {
      FileReport {
        display:     input.display.clone(),
        text:        Arc::clone(&input.text),
        index:       line_index(&db, file),
        diagnostics: prepare_lints(&db, file, lint, true, shellcheck.is_some())
          .finish(|input| shellcheck?.check(input, &cancel, || true)),
      }
    })
    .collect()
}

/// Returns the file and fix counts. A failed write makes the file count `None`.
fn fix(
  inputs: &mut [Input],
  reports: &[FileReport],
  lint: &LintConfig,
  setup: &Setup<'_>,
  mode: FixMode,
  stdin: bool,
) -> (Option<usize>, usize) {
  // Restore each file before fixing the next so every fix sees the original
  // workspace.
  let (mut db, files) = database(inputs, setup);
  let mut results = Vec::new();
  for (index, report) in reports.iter().enumerate() {
    let fixable = report
      .diagnostics
      .iter()
      .any(|diagnostic| diagnostic.fixes.iter().any(|fix| mode.allows(fix.safety)));
    if !fixable {
      continue;
    }
    let outcome = fix_to_fixpoint(&mut db, files[index], lint, mode);
    db.set_file(
      files[index].path(&db).clone(),
      Arc::clone(&inputs[index].text),
    );
    if outcome.status != FixpointStatus::Converged {
      eprintln!(
        "nib: {}: partial fixes kept ({:?} after {} rounds)",
        inputs[index].display, outcome.status, outcome.iterations
      );
    }
    results.push((index, outcome));
  }
  let (mut files, mut applied, mut complete) = (0, 0, true);
  for (index, outcome) in results {
    if *inputs[index].text == *outcome.text {
      continue;
    }
    if !stdin && let Err(error) = fs::write(&inputs[index].path, &outcome.text) {
      eprintln!("nib: writing {}: {error}", inputs[index].display);
      complete = false;
      continue;
    }
    inputs[index].text = outcome.text.into();
    files += 1;
    applied += outcome.applied;
  }
  (complete.then_some(files), applied)
}
