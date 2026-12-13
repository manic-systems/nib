use std::sync::Arc;

use nib_analysis::{
  Db,
  LineIndex,
  Parsed,
  SourceFile,
  line_index,
  liveness,
  nixon::{Element, SyntaxKind},
  parse,
  scopes,
};

use crate::{
  Context,
  Diagnostic,
  LintConfig,
  RuleMeta,
  rule::RuleCheck,
  rules::{RULES, has_syntax_errors},
  suppress::{Suppressions, line_of},
};

// `SyntaxKind` is a dense `u8` enum ending with `BinaryOperation`.
const KIND_COUNT: usize = SyntaxKind::BinaryOperation as usize + 1;

/// Runs enabled native rules and returns unsuppressed diagnostics in range
/// order.
///
/// Rule names break ties. Syntax errors disable all fixes. Use
/// [`prepare_lints`] to include `ShellCheck`.
#[must_use]
pub fn lint_file(db: &dyn Db, file: SourceFile, config: &LintConfig) -> Vec<Diagnostic> {
  lint_file_with_index(db, file, config, true)
}

/// Runs [`lint_file`] with workspace checks deferred when `indexed` is false.
#[must_use]
pub fn lint_file_with_index(
  db: &dyn Db,
  file: SourceFile,
  config: &LintConfig,
  indexed: bool,
) -> Vec<Diagnostic> {
  prepare_lints(db, file, config, indexed, false).finish(|_| None)
}

/// Native diagnostics and queued scripts detached from the database.
pub struct Pending {
  parsed:      Parsed,
  line_index:  Arc<LineIndex>,
  diagnostics: Vec<Diagnostic>,
  jobs:        Vec<crate::rules::shellcheck::Job>,
}

/// Runs native checks and queues scripts for [`Pending::finish`].
///
/// Set `indexed` when the workspace index is ready. Scripts are queued
/// only when `shellcheck` is true and its rule is enabled.
#[must_use]
pub fn prepare_lints(
  db: &dyn Db,
  file: SourceFile,
  config: &LintConfig,
  indexed: bool,
  shellcheck: bool,
) -> Pending {
  let path = file.path(db);
  let rules = config.enabled_rules(path);
  let parsed = parse(db, file);
  let scopes = scopes(db, file);
  let liveness = liveness(db, file);
  let line_index = line_index(db, file);

  let Some(first) = rules.first() else {
    return Pending {
      parsed,
      line_index,
      diagnostics: Vec::new(),
      jobs: Vec::new(),
    };
  };
  let mut context = Context {
    indexed,
    db,
    file,
    path,
    parsed: &parsed,
    scopes: &scopes,
    liveness: &liveness,
    line_index: &line_index,
    rule: &first.meta,
    diagnostics: Vec::new(),
  };

  let mut dispatch = vec![Vec::new(); KIND_COUNT];
  let mut packages = crate::package::PackageChecks::default();
  for rule in &rules {
    match rule.check {
      RuleCheck::ShellCheck => {
        if shellcheck && !has_syntax_errors(&parsed) {
          packages.shellcheck = Some(Vec::new());
        }
      },
      RuleCheck::Derivation(check) => packages.derivations.push((&rule.meta, check)),
      RuleCheck::Command(names, check) => {
        packages.commands.push(crate::package::CommandRule {
          meta: &rule.meta,
          names,
          check,
        });
      },
      RuleCheck::File(_) => {},
      RuleCheck::Node(kinds, check) => {
        for kind in kinds {
          dispatch[*kind as usize].push((&rule.meta, check));
        }
      },
    }
  }
  let visit_packages = packages.enabled();
  if visit_packages || dispatch.iter().any(|rules| !rules.is_empty()) {
    let root = parsed.root();
    let nodes = std::iter::once(root).chain(root.descendants().filter_map(Element::as_node));
    for node in nodes {
      if visit_packages && node.kind() == SyntaxKind::Apply {
        packages.visit(&mut context, node);
      }
      for (meta, check) in &dispatch[node.kind() as usize] {
        context.rule = meta;
        check(&mut context, node);
      }
    }
  }
  for rule in &rules {
    if let RuleCheck::File(check) = rule.check {
      context.rule = &rule.meta;
      check(&mut context);
    }
  }

  let diagnostics = context.diagnostics;
  Pending {
    parsed,
    line_index,
    diagnostics,
    jobs: packages.shellcheck.unwrap_or_default(),
  }
}

impl Pending {
  /// Merges external findings, applies suppressions and sorts by range and
  /// rule.
  ///
  /// `run` receives each script and returns `ShellCheck` output in `json1`
  /// format or `None` to skip it. Syntax errors disable all fixes.
  #[must_use]
  pub fn finish(self, mut run: impl FnMut(&str) -> Option<Arc<str>>) -> Vec<Diagnostic> {
    let Self {
      parsed,
      line_index,
      mut diagnostics,
      jobs,
    } = self;
    for job in jobs {
      job.check(&mut run, &mut diagnostics);
    }
    let suppressions = Suppressions::collect(&parsed, &line_index);
    let source = parsed.text();
    diagnostics.retain(|diagnostic| {
      let Some(meta) = rule_meta(diagnostic.rule) else {
        return true;
      };
      let line = line_of(&line_index, source, diagnostic.range.start());
      !suppressions.suppresses(diagnostic, meta, line)
    });
    // Parser recovery can guess the wrong tree. Withhold every fix.
    if has_syntax_errors(&parsed) {
      for diagnostic in &mut diagnostics {
        diagnostic.fixes.clear();
      }
    }
    diagnostics.sort_by(|left, right| {
      (left.range.start(), left.range.end(), left.rule).cmp(&(
        right.range.start(),
        right.range.end(),
        right.rule,
      ))
    });
    diagnostics
  }
}

/// Looks up a rule by its exact name.
#[must_use]
pub fn rule_meta(name: &str) -> Option<&'static RuleMeta> {
  RULES
    .iter()
    .map(|rule| &rule.meta)
    .find(|meta| meta.name == name)
}

/// Lists all rules in registry order.
#[must_use]
pub fn rules() -> Vec<&'static RuleMeta> {
  RULES.iter().map(|rule| &rule.meta).collect()
}
