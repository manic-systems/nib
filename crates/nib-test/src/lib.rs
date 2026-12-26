//! Each case in `tests/fixtures/<group>.txt` runs in its own workspace.
//! See [`fixture`] for the file format. A lint case contains Nix files,
//! an optional project settings file and a snapshot in `expected.snap`.
//!
//! Without settings, the group selects one rule plus syntax checks.
//! [`NON_RULE_GROUPS`] use the defaults. Unknown rule groups stay pending.
//!
//! `NIB_BLESS=1` rewrites snapshots. Invariant violations still fail the
//! case. With `NIB_TEST_EVAL=1`, safe fixes must preserve the JSON result
//! of `nix eval` for files starting with `# nib-test: eval`.

#![allow(
  missing_docs,
  clippy::missing_errors_doc,
  clippy::missing_panics_doc,
  reason = "internal test harness"
)]

pub mod carets;
pub mod evaluated;
pub mod fixture;
pub mod lsp;
pub mod navigation;
pub mod recorded;
pub mod types;

use std::{
  fmt::Write as _,
  fs,
  io,
  path::{Path, PathBuf},
  process::Command,
  sync::Arc,
};

use nib_analysis::{Database, LineIndex, SourceFile, types::Evaluation};
use nib_config::Config;
use nib_eval::error_chain;
use nib_lint::{
  Category,
  Diagnostic,
  FixMode,
  FixpointStatus,
  LintConfig,
  Style,
  fix_is_well_formed,
  fix_to_fixpoint,
  lint_file,
  render_diagnostic,
  rule_meta,
};

/// Groups that are not rule names and run with the rule defaults.
pub const NON_RULE_GROUPS: &[&str] = &["defaults", "suppression", "config"];

/// Directory of language server fixtures.
pub const LSP_FIXTURES: &str = "lsp";

pub const SNAPSHOT: &str = "expected.snap";

/// The first line marking a file for evaluation checks.
pub const EVAL_MARKER: &str = "# nib-test: eval";

/// A case unpacked into its own workspace.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct Case {
  pub group:    String,
  pub name:     String,
  /// The directory the case's files are written to.
  pub dir:      PathBuf,
  /// The fixture file holding the case.
  pub source:   PathBuf,
  /// The case's [`SNAPSHOT`], if it has one.
  pub expected: Option<String>,
}

/// Owns the scratch directory shared by the unpacked cases.
pub struct Fixtures {
  pub dir:   Scratch,
  pub cases: Vec<Case>,
}

impl Case {
  /// Returns `group/name`.
  #[must_use]
  pub fn id(&self) -> String {
    format!("{}/{}", self.group, self.name)
  }
}

/// Snapshot and evaluation settings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Options {
  /// Rewrite snapshots instead of comparing them.
  pub bless: bool,
  /// Check that safe fixes keep `nix eval` results.
  pub eval:  bool,
}

impl Options {
  /// Reads `NIB_BLESS` and `NIB_TEST_EVAL`. Only `1` enables a setting.
  #[must_use]
  pub fn from_env() -> Self {
    let enabled = |name: &str| std::env::var_os(name).is_some_and(|value| value == "1");
    Self {
      bless: enabled("NIB_BLESS"),
      eval:  enabled("NIB_TEST_EVAL"),
    }
  }
}

/// The result of one case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
  /// The snapshot matched and every invariant held.
  Passed,
  /// The snapshot was rewritten and every invariant held.
  Blessed,
  /// The case is waiting for a prerequisite.
  Pending(String),
  Failed(String),
}

/// Outcomes in discovery order.
#[derive(Debug, Default)]
pub struct Summary {
  pub cases: Vec<(Case, Outcome)>,
}

impl Summary {
  #[must_use]
  pub fn failures(&self) -> Vec<String> {
    self
      .cases
      .iter()
      .filter_map(|(case, outcome)| {
        match outcome {
          Outcome::Failed(failure) => Some(format!("{}: {failure}", case.id())),
          _ => None,
        }
      })
      .collect()
  }

  /// Counts the cases with outcomes matching `predicate`.
  #[must_use]
  pub fn count(&self, predicate: impl Fn(&Outcome) -> bool) -> usize {
    self
      .cases
      .iter()
      .filter(|(_, outcome)| predicate(outcome))
      .count()
  }
}

/// Returns the repository's `tests/fixtures` directory.
#[must_use]
pub fn fixtures_root() -> PathBuf {
  // Import targets use normalised paths.
  nib_analysis::resolve::normalise(
    &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures"),
  )
}

/// Returns the checkout named by `NIB_NIXPKGS` for performance measurements.
#[must_use]
pub fn nixpkgs() -> Option<PathBuf> {
  std::env::var_os("NIB_NIXPKGS").map(PathBuf::from)
}

/// Unpacks selected groups into `<group>/<case>/` in a fresh scratch directory.
/// Groups sort by name. Cases retain their order within each fixture.
pub fn discover(root: &Path, groups: impl Fn(&str) -> bool) -> Result<Fixtures, String> {
  let dir = Scratch::new();
  // Match the paths analysis uses for import targets.
  let base = nib_analysis::resolve::normalise(
    &fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_owned()),
  );
  let mut cases = Vec::new();
  for source in files(walkdir::WalkDir::new(root).max_depth(1), fixture::EXTENSION)
    .map_err(|error| format!("{}: {error}", root.display()))?
  {
    let group = source
      .file_stem()
      .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
    if !groups(&group) {
      continue;
    }
    let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", source.display());
    let text = fs::read_to_string(&source).map_err(|error| failed(&error))?;
    for entry in fixture::parse(&text).map_err(|error| failed(&error))? {
      let case_dir = base.join(&group).join(&entry.name);
      entry.write(&case_dir)?;
      cases.push(Case {
        group:    group.clone(),
        expected: entry.file(SNAPSHOT).map(str::to_owned),
        name:     entry.name,
        dir:      case_dir,
        source:   source.clone(),
      });
    }
  }
  Ok(Fixtures { dir, cases })
}

fn files(walk: walkdir::WalkDir, extension: &str) -> io::Result<Vec<PathBuf>> {
  let mut files = Vec::new();
  for entry in walk {
    let entry = entry?;
    if entry.file_type().is_file() && entry.path().extension().is_some_and(|ext| ext == extension) {
      files.push(entry.into_path());
    }
  }
  files.sort();
  Ok(files)
}

/// Excludes the language server and type inference groups.
#[must_use]
pub fn is_lint_group(name: &str) -> bool {
  ![LSP_FIXTURES, types::TYPE_FIXTURES].contains(&name)
}

/// Renders selected cases and compares or blesses their snapshots.
/// Discovery errors appear as a single failed case.
#[must_use]
pub fn run_all(
  root: &Path,
  groups: impl Fn(&str) -> bool,
  options: Options,
  render: impl Fn(&Case) -> Result<Rendered, Skip>,
) -> Summary {
  let fixtures = match discover(root, groups) {
    Ok(fixtures) => fixtures,
    Err(error) => {
      let case = Case {
        group:    String::from("<fixtures>"),
        name:     String::new(),
        dir:      root.to_owned(),
        source:   root.to_owned(),
        expected: None,
      };
      return Summary {
        cases: vec![(case, Outcome::Failed(format!("reading fixtures: {error}")))],
      };
    },
  };
  Summary {
    cases: fixtures
      .cases
      .into_iter()
      .map(|case| {
        let outcome = match render(&case) {
          Ok(rendered) => {
            let outcome = compare_case(&case, &rendered.snapshot, options);
            if rendered.violations.is_empty() {
              outcome
            } else {
              let mut failures = rendered.violations;
              if let Outcome::Failed(failure) = outcome {
                failures.push(failure);
              }
              Outcome::Failed(failures.join("\n"))
            }
          },
          Err(Skip::Pending(reason)) => Outcome::Pending(reason),
          Err(Skip::Broken(reason)) => Outcome::Failed(reason),
        };
        (case, outcome)
      })
      .collect(),
  }
}

/// Compares the snapshot with the embedded file, replacing it when
/// `options.bless` is set.
#[must_use]
pub fn compare_case(case: &Case, snapshot: &str, options: Options) -> Outcome {
  if options.bless {
    if case.expected.as_deref() == Some(snapshot) {
      return Outcome::Blessed;
    }
    return match fixture::update(&case.source, &case.name, SNAPSHOT, snapshot) {
      Ok(()) => Outcome::Blessed,
      Err(error) => Outcome::Failed(format!("blessing: {error}")),
    };
  }
  compare(case.expected.as_deref(), snapshot)
}

/// Compares the snapshot with `dir/expected.snap`, replacing it when
/// `options.bless` is set.
#[must_use]
pub fn compare_snapshot(dir: &Path, snapshot: &str, options: Options) -> Outcome {
  let path = dir.join(SNAPSHOT);
  if options.bless {
    return match fs::write(&path, snapshot) {
      Ok(()) => Outcome::Blessed,
      Err(error) => Outcome::Failed(format!("writing {}: {error}", path.display())),
    };
  }
  compare(fs::read_to_string(&path).ok().as_deref(), snapshot)
}

fn compare(expected: Option<&str>, snapshot: &str) -> Outcome {
  match expected {
    Some(expected) if expected == snapshot => Outcome::Passed,
    Some(expected) => {
      Outcome::Failed(format!(
        "snapshot mismatch; rerun with NIB_BLESS=1\n{}",
        diff(expected, snapshot)
      ))
    },
    None => Outcome::Failed(format!("missing {SNAPSHOT}; rerun with NIB_BLESS=1")),
  }
}

/// Why a case produced no snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Skip {
  /// A prerequisite such as a rule or formatter is missing.
  Pending(String),
  /// The case failed to run.
  Broken(String),
}

/// A snapshot and any invariant violations found while rendering it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Rendered {
  pub snapshot:   String,
  pub violations: Vec<String>,
}

/// Resolves the project settings first, then the group. Unknown groups stay
/// pending.
pub fn case_config(case: &Case) -> Result<LintConfig, Skip> {
  let root = Some(case.dir.clone());
  let file = Config::file(&case.dir).map_err(|error| Skip::Broken(error_chain(&error)))?;
  if let Some(file) = file {
    let config = Config::load(&case.dir).map_err(|error| Skip::Broken(error_chain(&error)))?;
    return LintConfig::new(&config, root)
      .map_err(|error| Skip::Pending(format!("{}: {}", file.display(), error_chain(&error))));
  }
  if rule_meta(&case.group).is_some() {
    let config = LintConfig::only(&[case.group.as_str()])
      .map_err(|error| Skip::Broken(error_chain(&error)))?;
    return Ok(config.with_root(root));
  }
  if NON_RULE_GROUPS.contains(&case.group.as_str()) {
    return Ok(LintConfig::default().with_root(root));
  }
  Err(Skip::Pending(format!(
    "rule `{}` is not registered yet",
    case.group
  )))
}

/// Renders diagnostics, then each fix mode's output if it differs from the
/// preceding text.
pub fn render_case(case: &Case, options: Options) -> Result<Rendered, Skip> {
  let files = lint_case(case)?;
  if files.is_empty() {
    return Err(Skip::Broken("the case has no .nix files".to_owned()));
  }
  let sources = files
    .iter()
    .map(|file| (file.path.clone(), file.text.clone()))
    .collect::<Vec<_>>();
  let mut rendered = Rendered::default();
  for file in files {
    let (output, relative) = (&mut rendered.snapshot, &file.relative);
    let _ = writeln!(output, "-- {relative}");
    if file.diagnostics.is_empty() {
      output.push_str("no diagnostics\n");
    }
    let index = LineIndex::new(&file.text);
    for diagnostic in &file.diagnostics {
      render_diagnostic(
        output,
        relative,
        &file.text,
        &index,
        diagnostic,
        Style::Plain,
      );
    }
    let mut previous = &file.text;
    for (fixed, label) in [
      (&file.fixed_safe, "safe"),
      (&file.fixed_unsafe, "safe and unsafe"),
    ] {
      if fixed != previous {
        let _ = writeln!(output, "\n-- {relative} (fixed, {label})");
        output.push_str(fixed);
        if !fixed.ends_with('\n') {
          output.push('\n');
        }
      }
      previous = fixed;
    }
    output.push('\n');
    rendered.violations.extend(file.violations.iter().cloned());
    if options.eval
      && file.text.starts_with(EVAL_MARKER)
      && let Err(failure) = check_eval(&case.dir, &sources, &file.path, &file.fixed_safe)
    {
      rendered
        .violations
        .push(format!("{relative}: safe fixes {failure}"));
    }
  }
  Ok(rendered)
}

/// Diagnostics and both fix results for one original file.
#[derive(Clone, Debug)]
pub struct CaseFile {
  /// The path relative to the case directory, with `/` separators.
  pub relative:     String,
  pub path:         PathBuf,
  pub text:         String,
  pub diagnostics:  Vec<Diagnostic>,
  /// The text after fixing to a fixpoint with safe fixes only.
  pub fixed_safe:   String,
  /// The text after fixing to a fixpoint with safe and unsafe fixes.
  pub fixed_unsafe: String,
  /// Invalid edits, failure to converge, remaining applicable fixes or
  /// syntax errors in a file that previously parsed without errors.
  pub violations:   Vec<String>,
}

/// Lints the whole workspace. Each file and fix mode starts from the
/// original sources. Edits must stay in bounds and may not overlap.
/// Each mode must converge and leave no applicable fixes.
pub fn lint_case(case: &Case) -> Result<Vec<CaseFile>, Skip> {
  let loaded = Loaded::new(case)?;
  let (db, handles) = loaded.database();
  let files = loaded.sources.iter().zip(handles).enumerate();
  Ok(
    files
      .map(|(index, ((path, text), file))| {
        let relative = relative_path(&case.dir, path);
        let diagnostics = lint_file(&db, file, &loaded.config);
        let mut violations = Vec::new();
        check_edits(&mut violations, &relative, text, &diagnostics);
        let had_syntax = diagnostics.iter().any(is_syntax);
        let mut fixed = |mode| loaded.fixed(index, mode, had_syntax, &relative, &mut violations);
        let (fixed_safe, fixed_unsafe) = (fixed(FixMode::Safe), fixed(FixMode::SafeAndUnsafe));
        CaseFile {
          relative,
          path: path.clone(),
          text: text.clone(),
          diagnostics,
          fixed_safe,
          fixed_unsafe,
          violations,
        }
      })
      .collect(),
  )
}

/// Returns `--only <group>` for a rule-selected case, otherwise no flags.
#[must_use]
pub fn cli_selection(case: &Case) -> Vec<String> {
  case_only(case).map_or_else(Vec::new, |only| {
    let mut flags = vec!["--only".to_owned()];
    flags.extend(only);
    flags
  })
}

/// Returns the group selector, or `None` for configured and default cases.
#[must_use]
pub fn case_only(case: &Case) -> Option<Vec<String>> {
  (Config::file(&case.dir).is_ok_and(|file| file.is_none()) && rule_meta(&case.group).is_some())
    .then(|| vec![case.group.clone()])
}

struct Loaded {
  config:         LintConfig,
  evaluation:     Option<Arc<dyn Evaluation>>,
  pipe_operators: bool,
  sources:        Vec<(PathBuf, String)>,
}

impl Loaded {
  fn new(case: &Case) -> Result<Self, Skip> {
    let config = case_config(case)?;
    let nib = Config::load(&case.dir).map_err(|error| Skip::Broken(error_chain(&error)))?;
    Ok(Self {
      config,
      evaluation: evaluated::evaluation(&case.dir).map_err(Skip::Broken)?,
      pipe_operators: nib_eval::Resolution::fixed(&nib.eval).pipe_operators_enabled(),
      sources: read_sources(&case.dir).map_err(Skip::Broken)?,
    })
  }

  fn database(&self) -> (Database, Vec<SourceFile>) {
    let mut db = Database::new();
    db.set_settings(nib_analysis::default_globals(), self.pipe_operators);
    db.set_evaluation(self.evaluation.clone());
    let files = self
      .sources
      .iter()
      .map(|(path, text)| db.set_file(path.clone(), text.as_str()))
      .collect();
    db.set_workspace(self.sources.iter().map(|(path, _)| path.clone()));
    (db, files)
  }

  fn fixed(
    &self,
    index: usize,
    mode: FixMode,
    had_syntax: bool,
    relative: &str,
    violations: &mut Vec<String>,
  ) -> String {
    let (mut db, handles) = self.database();
    let file = handles[index];
    let outcome = fix_to_fixpoint(&mut db, file, &self.config, mode);
    let mode_name = match mode {
      FixMode::Safe => "safe",
      FixMode::SafeAndUnsafe => "unsafe",
    };
    if outcome.status != FixpointStatus::Converged {
      violations.push(format!(
        "{relative}: {mode_name} fixes did not converge ({:?} after {} rounds)",
        outcome.status, outcome.iterations
      ));
    }
    let after = lint_file(&db, file, &self.config);
    if !had_syntax && let Some(error) = after.iter().find(|diagnostic| is_syntax(diagnostic)) {
      violations.push(format!(
        "{relative}: {mode_name} fixes introduced {}: {}",
        error.rule, error.message
      ));
    }
    for diagnostic in &after {
      if diagnostic.fixes.iter().any(|fix| mode.allows(fix.safety)) {
        violations.push(format!(
          "{relative}: after {mode_name} fixes, {} still offers a fix: {}",
          diagnostic.rule, diagnostic.message
        ));
      }
    }
    outcome.text
  }
}

fn is_syntax(diagnostic: &Diagnostic) -> bool {
  rule_meta(diagnostic.rule).is_some_and(|meta| meta.category == Category::Syntax)
}

fn check_edits(
  violations: &mut Vec<String>,
  relative: &str,
  text: &str,
  diagnostics: &[Diagnostic],
) {
  for diagnostic in diagnostics {
    for fix in &diagnostic.fixes {
      if !fix_is_well_formed(text, fix) {
        violations.push(format!(
          "{relative}: fix `{}` of {} has edits outside the file or overlapping each other",
          fix.title, diagnostic.rule
        ));
      }
    }
  }
}

// Copy sibling sources too so relative imports resolve as in the original
// workspace.
pub(crate) fn check_eval(
  dir: &Path,
  sources: &[(PathBuf, String)],
  path: &Path,
  fixed: &str,
) -> Result<(), String> {
  let original = nix_eval(path)?;
  let scratch = Scratch::new();
  for (source, text) in sources {
    let text = if source == path { fixed } else { text };
    scratch.write(&relative_path(dir, source), text);
  }
  let fixed = nix_eval(&scratch.path().join(relative_path(dir, path)))?;
  if original == fixed {
    Ok(())
  } else {
    Err(format!(
      "changed the evaluation result\n  before: {original}\n  after:  {fixed}"
    ))
  }
}

fn nix_eval(path: &Path) -> Result<String, String> {
  let output = Command::new("nix")
    .args(["eval", "--json", "--file"])
    .arg(path)
    .output()
    .map_err(|error| format!("running nix eval: {error}"))?;
  if output.status.success() {
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
  } else {
    Err(format!(
      "nix eval {} failed: {}",
      path.display(),
      String::from_utf8_lossy(&output.stderr).trim()
    ))
  }
}

fn nix_files(dir: &Path) -> io::Result<Vec<PathBuf>> {
  files(walkdir::WalkDir::new(dir), "nix")
}

fn read_sources(dir: &Path) -> Result<Vec<(PathBuf, String)>, String> {
  nix_files(dir)
    .map_err(|error| format!("reading files: {error}"))?
    .into_iter()
    .map(|path| {
      match fs::read_to_string(&path) {
        Ok(text) => Ok((path, text)),
        Err(error) => Err(format!("{}: {error}", path.display())),
      }
    })
    .collect()
}

fn relative_path(root: &Path, path: &Path) -> String {
  let relative = path.strip_prefix(root).unwrap_or(path);
  relative
    .components()
    .map(|component| component.as_os_str().to_string_lossy())
    .collect::<Vec<_>>()
    .join("/")
}

/// Shows differing lines with three lines of context.
#[must_use]
pub fn diff(expected: &str, actual: &str) -> String {
  similar::TextDiff::from_lines(expected, actual)
    .unified_diff()
    .header("expected", "actual")
    .to_string()
}

/// A temporary workspace removed on drop.
pub struct Scratch(tempfile::TempDir);

/// Copy a fixture tree into an existing or new directory.
pub fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
  fs::create_dir_all(to)?;
  for entry in fs::read_dir(from)? {
    let entry = entry?;
    let target = to.join(entry.file_name());
    if entry.file_type()?.is_dir() {
      copy_tree(&entry.path(), &target)?;
    } else {
      fs::copy(entry.path(), target)?;
    }
  }
  Ok(())
}

impl Scratch {
  #[must_use]
  #[expect(
    clippy::expect_used,
    reason = "fixtures require a writable temporary directory"
  )]
  pub fn new() -> Self {
    Self(tempfile::tempdir().expect("create fixture directory"))
  }

  #[must_use]
  pub fn path(&self) -> &Path {
    self.0.path()
  }

  /// Copies the contents of `from` into this directory.
  pub fn copy_from(&self, from: &Path) -> io::Result<()> {
    copy_tree(from, self.path())
  }

  /// Writes a relative path, creating parent directories, and returns its full
  /// path.
  #[expect(
    clippy::must_use_candidate,
    reason = "callers often write only for the file on disk"
  )]
  pub fn write(&self, name: &str, text: &str) -> PathBuf {
    let path = self.path().join(name);
    if let Some(parent) = path.parent() {
      let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(&path, text);
    path
  }

  /// Installs `script` under each name in `dir` and returns the first path.
  #[expect(
    clippy::must_use_candidate,
    reason = "callers often only need the programs on disk"
  )]
  pub fn programs(&self, dir: &str, names: &[&str], script: &str) -> PathBuf {
    for name in names {
      let path = self.write(&format!("{dir}/{name}"), script);
      #[cfg(unix)]
      {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o755));
      }
    }
    self
      .path()
      .join(dir)
      .join(names.first().copied().unwrap_or_default())
  }
}

impl Default for Scratch {
  fn default() -> Self {
    Self::new()
  }
}
