//! Maintenance commands for the nib workspace.

mod functions;
mod metadata;
mod programs;
mod record;
mod schema;

use std::{
  fs,
  num::NonZeroUsize,
  path::{Path, PathBuf},
  process::Command,
};

use pound::{Parse, ValueEnum};
use serde_json::{Value, json};
use walkdir::WalkDir;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Maintenance tasks for nib
#[derive(Parse)]
#[pound(name = "xtask")]
struct Cli {
  /// Write generated tables or recordings to this directory.
  #[pound(long)]
  output:  Option<PathBuf>,
  #[pound(subcommand)]
  command: Task,
}

#[derive(Parse)]
enum Task {
  /// Refresh offline tables from the locally available pinned release.
  Generate {
    /// Run a single generator.
    #[pound(long)]
    only:        Option<Generator>,
    /// Use this checkout for metadata and helper signatures.
    #[pound(long)]
    nixpkgs:     Option<PathBuf>,
    /// Also refresh module arguments from this flake-parts checkout.
    #[pound(long)]
    flake_parts: Option<PathBuf>,
    /// Override the unpacked NixOS release containing programs.sqlite.
    #[pound(long)]
    release:     Option<PathBuf>,
  },

  /// Regenerate nib.schema.json from the configuration types.
  Schema {
    /// Fail if a generated file is out of date instead of writing it.
    #[pound(long)]
    check: bool,
    /// Repository root holding the generated files.
    #[pound(long)]
    root:  Option<PathBuf>,
  },

  /// Record a Nix or Lix binary's responses in the named fixture set.
  Record { bin: PathBuf, case: String },

  /// Sample sorted by-name packages and print diagnostics as JSON.
  Corpus {
    nixpkgs: PathBuf,
    #[pound(long)]
    binary:  Option<PathBuf>,
    #[pound(long, default = "50")]
    stride:  NonZeroUsize,
    #[pound(long)]
    only:    Option<String>,
  },
}

#[derive(Clone, Copy, Eq, PartialEq, ValueEnum)]
enum Generator {
  Metadata,
  PackageFunctions,
  Programs,
}

fn crates() -> &'static Path {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .parent()
    .unwrap_or_else(|| unreachable!())
}

fn main() -> Result {
  let cli = Cli::parse();

  let output = |default: &str| -> Result<PathBuf> {
    let path = cli.output.clone().unwrap_or_else(|| crates().join(default));
    fs::create_dir_all(&path)?;
    Ok(path)
  };

  match cli.command {
    Task::Generate {
      only,
      nixpkgs,
      flake_parts,
      release,
    } => {
      let selected = |target| only.is_none_or(|g| g == target);
      let release = release.or_else(pinned_release);
      let source = nixpkgs.as_deref().or(release.as_deref());

      let scratch = nib_test::Scratch::new();
      let analysis = scratch.path().join("analysis");
      let shell = scratch.path().join("shell");
      fs::create_dir_all(&analysis)?;
      fs::create_dir_all(&shell)?;

      if selected(Generator::Metadata) {
        metadata::run(source.ok_or("provide --nixpkgs or --release")?, &analysis)?;
      }

      if selected(Generator::PackageFunctions) {
        functions::run(
          source.ok_or("provide --nixpkgs or --release")?,
          flake_parts.as_deref(),
          &analysis,
        )?;
      }

      if selected(Generator::Programs) {
        programs::run(
          release
            .as_deref()
            .ok_or("provide --release with programs.sqlite")?,
          &shell,
        )?;
      }

      // Publish only after every requested generator succeeds.
      nib_test::copy_tree(&analysis, &output("nib-analysis/src/data")?)?;
      nib_test::copy_tree(&shell, &output("nib-lsp/src/data")?)?;
      Ok(())
    },

    Task::Schema { check, root } => {
      let root = match root {
        Some(root) => root,
        None => crates().parent().ok_or("no repository root")?.to_owned(),
      };
      schema::run(&root, check)
    },

    Task::Record { bin, case } => record::run(&bin, &case, &output("nib-eval/tests/fixtures")?),

    Task::Corpus {
      nixpkgs,
      binary,
      stride,
      only,
    } => corpus(&nixpkgs, binary, stride, only.as_deref()),
  }
}

fn pinned_release() -> Option<PathBuf> {
  let offline = |name: &str| {
    if name == nib_eval::DISABLE_VARIABLE {
      Some("0".into())
    } else {
      std::env::var_os(name)
    }
  };

  let mut inputs = nib_eval::discover_inputs_in(
    crates().parent()?,
    &nib_config::EvalSection::default(),
    None,
    &offline,
  );
  (inputs.source == nib_eval::InputSource::Flake).then(|| inputs.inputs.remove("nixpkgs"))?
}

fn stdout(cmd: &mut Command) -> Result<String> {
  let out = cmd.output().map_err(|e| format!("{cmd:?}: {e}"))?;
  if !out.status.success() {
    return Err(String::from_utf8_lossy(&out.stderr).into_owned().into());
  }

  Ok(String::from_utf8(out.stdout)?)
}

fn corpus(
  root: &Path,
  binary: Option<PathBuf>,
  stride: NonZeroUsize,
  only: Option<&str>,
) -> Result {
  let mut paths = Vec::new();
  for entry in WalkDir::new(root.canonicalize()?.join("pkgs/by-name"))
    .min_depth(3)
    .max_depth(3)
  {
    let entry = entry?;
    if entry.file_name() == "package.nix" {
      paths.push(entry.into_path());
    }
  }

  if paths.is_empty() {
    return Err("no by-name packages found".into());
  }

  paths.sort_unstable();
  let paths = paths.into_iter().step_by(stride.get()).collect::<Vec<_>>();
  let binary = binary.unwrap_or(std::env::current_exe()?.with_file_name("nib"));

  let mut diagnostics = Vec::new();
  for batch in paths.chunks(128) {
    let mut cmd = Command::new(&binary);
    cmd
      .env("NIB_USER_CONFIG", "")
      .env("NIB_EVAL", "0")
      .args(["check", "--format=json"]);
    if let Some(only) = only {
      cmd.arg(format!("--only={only}"));
    }

    let result = cmd
      .args(batch)
      .output()
      .map_err(|e| format!("{}: {e}", binary.display()))?;
    if !matches!(result.status.code(), Some(0 | 1)) {
      return Err(String::from_utf8_lossy(&result.stderr).into_owned().into());
    }

    diagnostics.extend(serde_json::from_slice::<Vec<Value>>(&result.stdout)?);
  }

  println!("{}", json!({"files":paths.len(),"diagnostics":diagnostics}));
  Ok(())
}
