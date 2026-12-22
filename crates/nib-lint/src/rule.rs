use std::path::Path;

use nib_analysis::{
  Db,
  LineIndex,
  Liveness,
  Parsed,
  ScopeMap,
  SourceFile,
  Type,
  nixon::{Document, Node, SyntaxKind, TextRange},
};

use crate::diagnostic::{Diagnostic, Severity};

/// Rule group selectable by name in `.nib.toml`.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Category {
  /// Parse and validation errors. Always enabled and never suppressed.
  Syntax,
  /// Failures and unintended behaviour.
  Correctness,
  /// Unused code.
  DeadCode,
  /// Opportunities to simplify working code.
  Style,
  /// Deprecated features.
  Deprecated,
}

impl Category {
  /// Every category, in display order.
  pub const ALL: [Self; 5] = [
    Self::Syntax,
    Self::Correctness,
    Self::DeadCode,
    Self::Style,
    Self::Deprecated,
  ];

  /// Returns the kebab-case selector name, such as `dead-code`.
  #[must_use]
  pub const fn name(self) -> &'static str {
    match self {
      Self::Syntax => "syntax",
      Self::Correctness => "correctness",
      Self::DeadCode => "dead-code",
      Self::Style => "style",
      Self::Deprecated => "deprecated",
    }
  }

  /// Looks a category up by its selector name.
  #[must_use]
  pub fn from_name(name: &str) -> Option<Self> {
    Self::ALL
      .into_iter()
      .find(|category| category.name() == name)
  }
}

/// Default selection and diagnostic severity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuleDefault {
  /// Enabled unless ignored.
  On(Severity),
  /// Disabled until selected.
  Off(Severity),
}

/// A rule's static description.
#[derive(Clone, Copy, Debug)]
pub struct RuleMeta {
  /// The kebab-case name used in output, configuration and suppressions.
  pub name:        &'static str,
  /// One-line description of the finding.
  pub summary:     &'static str,
  /// Markdown shown by `nib explain`.
  pub explanation: &'static str,
  pub category:    Category,
  /// Whether the rule runs by default, and its severity.
  pub default:     RuleDefault,
  /// The equivalent check in another tool, such as `"statix W03"`.
  pub origin:      Option<&'static str>,
}

impl RuleMeta {
  /// Returns the severity of the rule's diagnostics.
  #[must_use]
  pub const fn severity(&self) -> Severity {
    match self.default {
      RuleDefault::On(severity) | RuleDefault::Off(severity) => severity,
    }
  }

  /// Returns whether the rule runs without being selected.
  #[must_use]
  pub const fn enabled_by_default(&self) -> bool {
    matches!(self.default, RuleDefault::On(_)) || self.is_syntax()
  }

  /// Whether the rule is an unsuppressible syntax check.
  #[must_use]
  pub const fn is_syntax(&self) -> bool {
    matches!(self.category, Category::Syntax)
  }
}

#[derive(Clone, Copy)]
pub(crate) enum RuleCheck {
  // Collect scripts now so external analysis can release the database.
  ShellCheck,
  Derivation(crate::package::DerivationCheck),
  Command(&'static [&'static str], crate::package::CommandCheck),
  // The engine shares one preorder walk across node checks.
  Node(
    &'static [SyntaxKind],
    for<'a> fn(&mut Context<'a>, Node<'a, 'a>),
  ),
  // File checks run after the walk.
  File(fn(&mut Context<'_>)),
}

pub(crate) struct Rule {
  pub meta:  RuleMeta,
  pub check: RuleCheck,
}

// Borrow analyses for their own lifetime so rules can keep references
// across calls to `report`.
pub(crate) struct Context<'a> {
  pub(crate) indexed:     bool,
  pub(crate) db:          &'a dyn Db,
  pub(crate) file:        SourceFile,
  pub(crate) path:        &'a Path,
  pub(crate) parsed:      &'a Parsed,
  pub(crate) scopes:      &'a ScopeMap,
  pub(crate) liveness:    &'a Liveness,
  pub(crate) line_index:  &'a LineIndex,
  pub(crate) rule:        &'static RuleMeta,
  pub(crate) diagnostics: Vec<Diagnostic>,
}

impl<'a> Context<'a> {
  #[must_use]
  pub(crate) fn db(&self) -> &'a dyn Db {
    self.db
  }

  #[must_use]
  pub(crate) const fn file(&self) -> SourceFile {
    self.file
  }

  #[must_use]
  pub(crate) const fn path(&self) -> &'a Path {
    self.path
  }

  #[must_use]
  pub(crate) const fn parsed(&self) -> &'a Parsed {
    self.parsed
  }

  #[must_use]
  pub(crate) fn document(&self) -> &'a Document<'a> {
    self.parsed.document()
  }

  #[must_use]
  pub(crate) fn root(&self) -> Node<'a, 'a> {
    self.parsed.root()
  }

  #[must_use]
  pub(crate) fn text(&self) -> &'a str {
    self.parsed.text()
  }

  #[must_use]
  pub(crate) const fn scopes(&self) -> &'a ScopeMap {
    self.scopes
  }

  #[must_use]
  pub(crate) const fn liveness(&self) -> &'a Liveness {
    self.liveness
  }

  // Inference treats enclosing arguments as unknown. Query only relevant
  // nodes to keep inference lazy.
  #[must_use]
  pub(crate) fn type_of(&self, node: Node<'_, '_>) -> Type {
    nib_analysis::type_of(self.db, self.file, node.id())
  }

  #[must_use]
  pub(crate) const fn line_index(&self) -> &'a LineIndex {
    self.line_index
  }

  // Callers trim the range before reporting.
  pub(crate) fn report(&mut self, range: TextRange, message: impl Into<String>) -> &mut Diagnostic {
    let index = self.diagnostics.len();
    self.diagnostics.push(Diagnostic {
      rule: self.rule.name,
      severity: self.rule.severity(),
      range,
      message: message.into(),
      notes: Vec::new(),
      fixes: Vec::new(),
      tags: Vec::new(),
    });
    &mut self.diagnostics[index]
  }
}
