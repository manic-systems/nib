//! Nix diagnostics and source fixes.
//!
//! [`lint_file`] runs native rules. [`prepare_lints`] also supports
//! `ShellCheck`. Apply fixes once with [`apply_fixes`] or repeat with
//! [`fix_to_fixpoint`].

pub mod bash;
pub mod build;
mod config;
mod diagnostic;
pub mod edit;
mod engine;
mod fix;
pub mod hooks;
mod package;
pub mod render;
mod rule;
mod rules;
mod shell;
mod suppress;
pub mod wrapper;

pub use config::{LintConfig, LintConfigError};
pub use diagnostic::{Diagnostic, Fix, FixSafety, Note, Severity, Tag, TextEdit};
pub use engine::{Pending, lint_file, lint_file_with_index, prepare_lints, rule_meta, rules};
pub use fix::{
  FixMode,
  FixpointOutcome,
  FixpointStatus,
  MAX_FIX_ITERATIONS,
  apply_fixes,
  fix_is_well_formed,
  fix_to_fixpoint,
};
pub use render::{Style, render_diagnostic};
pub use rule::{Category, RuleDefault, RuleMeta};
pub(crate) use rule::{Context, Rule, RuleCheck};
pub use rules::{edit_distance, final_attrs_fix};
