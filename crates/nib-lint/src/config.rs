use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use nib_analysis::config::Config;

use crate::{Category, Rule, rules::RULES};

/// Why a `[lint]` table could not be resolved.
#[derive(Debug, flub::Error)]
pub enum LintConfigError {
  /// A selector names no rule or category and is not `"all"`.
  #[error("unknown rule or category `{selector}`")]
  UnknownSelector {
    /// The selector as written.
    selector: String,
  },
  /// An override path is not a valid glob.
  #[error("invalid glob `{pattern}`")]
  InvalidGlob {
    /// The glob as written.
    pattern: String,
    #[source]
    cause:   globset::Error,
  },
}

#[derive(Clone, Debug)]
struct Override {
  globs:  GlobSet,
  select: Vec<usize>,
  ignore: Vec<usize>,
}

/// Rule selection by file path.
///
/// Start with rule defaults. Apply `select` then `ignore` at the top level
/// and in each matching override, in order. Syntax rules always run.
#[derive(Clone, Debug)]
pub struct LintConfig {
  enabled:      Vec<bool>,
  overrides:    Vec<Override>,
  root:         Option<PathBuf>,
  unsafe_fixes: bool,
}

impl Default for LintConfig {
  fn default() -> Self {
    Self {
      enabled:      RULES
        .iter()
        .map(|rule| rule.meta.enabled_by_default())
        .collect(),
      overrides:    Vec::new(),
      root:         None,
      unsafe_fixes: false,
    }
  }
}

impl LintConfig {
  /// Resolves `[lint]` with override globs relative to `root`.
  /// Paths outside `root` and paths without a root are matched as supplied.
  ///
  /// # Errors
  ///
  /// Returns an error for unknown selectors and invalid globs.
  pub fn new(config: &Config, root: Option<PathBuf>) -> Result<Self, LintConfigError> {
    let lint = &config.lint;
    let mut resolved = Self {
      root,
      unsafe_fixes: lint.unsafe_fixes,
      ..Self::default()
    };
    apply(
      &mut resolved.enabled,
      &resolve_all(&lint.select)?,
      &resolve_all(&lint.ignore)?,
    );
    for entry in &lint.overrides {
      let mut builder = GlobSetBuilder::new();
      for pattern in &entry.paths {
        let glob = Glob::new(pattern).map_err(|cause| {
          LintConfigError::InvalidGlob {
            pattern: pattern.clone(),
            cause,
          }
        })?;
        builder.add(glob);
      }
      let globs = builder.build().map_err(|cause| {
        LintConfigError::InvalidGlob {
          pattern: entry.paths.join(", "),
          cause,
        }
      })?;
      resolved.overrides.push(Override {
        globs,
        select: resolve_all(&entry.select)?,
        ignore: resolve_all(&entry.ignore)?,
      });
    }
    Ok(resolved)
  }

  /// Enables only the selected rules and categories plus syntax checks.
  ///
  /// # Errors
  ///
  /// Returns an error for unknown selectors.
  pub fn only(selectors: &[&str]) -> Result<Self, LintConfigError> {
    let mut enabled = vec![false; RULES.len()];
    for selector in selectors {
      for index in resolve(selector)? {
        enabled[index] = true;
      }
    }
    Ok(Self {
      enabled: force_syntax(enabled),
      ..Self::default()
    })
  }

  /// Sets the base directory for override globs.
  #[must_use]
  pub fn with_root(mut self, root: Option<PathBuf>) -> Self {
    self.root = root;
    self
  }

  /// Returns whether `unsafe-fixes = true` was set.
  #[must_use]
  pub const fn unsafe_fixes(&self) -> bool {
    self.unsafe_fixes
  }

  #[must_use]
  pub(crate) fn enabled_rules(&self, path: &Path) -> Vec<&'static Rule> {
    let enabled = self.enabled_for(path);
    RULES
      .iter()
      .zip(enabled)
      .filter_map(|(rule, enabled)| enabled.then_some(*rule))
      .collect()
  }

  fn enabled_for(&self, path: &Path) -> Vec<bool> {
    let mut enabled = self.enabled.clone();
    if !self.overrides.is_empty() {
      let relative = self
        .root
        .as_deref()
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
      for entry in &self.overrides {
        if entry.globs.is_match(relative) {
          apply(&mut enabled, &entry.select, &entry.ignore);
        }
      }
    }
    force_syntax(enabled)
  }
}

fn apply(enabled: &mut [bool], select: &[usize], ignore: &[usize]) {
  for index in select {
    enabled[*index] = true;
  }
  for index in ignore {
    enabled[*index] = false;
  }
}

fn force_syntax(mut enabled: Vec<bool>) -> Vec<bool> {
  for (enabled, rule) in enabled.iter_mut().zip(RULES) {
    *enabled |= rule.meta.is_syntax();
  }
  enabled
}

fn resolve_all(selectors: &[String]) -> Result<Vec<usize>, LintConfigError> {
  let mut indices = Vec::new();
  for selector in selectors {
    indices.extend(resolve(selector)?);
  }
  Ok(indices)
}

fn resolve(selector: &str) -> Result<Vec<usize>, LintConfigError> {
  let category = Category::from_name(selector);
  let indices = RULES
    .iter()
    .enumerate()
    .filter(|(_, rule)| {
      let meta = &rule.meta;
      selector == "all" || meta.name == selector || Some(meta.category) == category
    })
    .map(|(index, _)| index)
    .collect::<Vec<_>>();
  if indices.is_empty() && selector != "all" && category.is_none() {
    return Err(LintConfigError::UnknownSelector {
      selector: selector.to_owned(),
    });
  }
  Ok(indices)
}
