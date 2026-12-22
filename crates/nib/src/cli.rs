use std::path::PathBuf;

use pound::{Parse, ValueEnum};

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum Format {
  /// Show source excerpts and a summary, with colour on terminals.
  Human,
  /// Print diagnostics as a JSON array.
  Json,
  /// Print one `path:line:col: severity: message [rule]` per diagnostic.
  Errfmt,
  /// Emit GitHub Actions workflow commands.
  Github,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub(crate) enum RulesFormat {
  /// Show an aligned table.
  Human,
  /// Print rules as a JSON array.
  Json,
}

#[derive(Parse)]
#[expect(
  clippy::struct_excessive_bools,
  reason = "independent command-line flags"
)]
pub(crate) struct CheckArgs {
  /// Lint files or directories, defaulting to the current directory.
  /// Directory scans respect .gitignore.
  pub paths:          Vec<PathBuf>,
  /// Apply fixes in place.
  #[pound(long)]
  pub fix:            bool,
  /// Allow --fix to change evaluation results.
  #[pound(long)]
  pub unsafe_fixes:   bool,
  /// Choose the diagnostic format.
  #[pound(long, default = Format::Human)]
  pub format:         Format,
  /// Use this file instead of the project's settings. Keep user defaults.
  #[pound(long)]
  pub config:         Option<PathBuf>,
  /// Enable additional rules or categories, separated by commas.
  #[pound(long, delimiter = ',')]
  pub select:         Vec<String>,
  /// Disable rules or categories, separated by commas.
  #[pound(long, delimiter = ',')]
  pub ignore:         Vec<String>,
  /// Run only these rules or categories plus syntax checks.
  /// Skip config files, --select and --ignore.
  #[pound(long, delimiter = ',')]
  pub only:           Vec<String>,
  /// Read Nix from stdin. With --fix, write the fixed source to stdout
  /// and diagnostics to stderr.
  #[pound(long)]
  pub stdin:          bool,
  /// Use this path for stdin diagnostics and per-file overrides.
  #[pound(long)]
  pub stdin_filename: Option<String>,
  /// Evaluate the workspace to check option and package names.
  #[pound(long)]
  pub eval:           bool,
}

/// A Nix linter and language server.
#[derive(Parse)]
#[pound(name = "nib", version)]
pub(crate) enum Cli {
  /// Lint or fix Nix files.
  Check {
    #[pound(flatten)]
    args: CheckArgs,
  },
  /// Show the documentation for a rule.
  Explain {
    /// The rule to explain.
    rule: String,
  },
  /// List every rule.
  Rules {
    /// Choose the rule list format.
    #[pound(long, default = RulesFormat::Human)]
    format: RulesFormat,
  },
  /// Run the language server over stdio.
  Lsp,
}

impl Cli {
  #[must_use]
  pub(crate) fn from_args() -> Self {
    Self::parse()
  }
}
