use std::fmt;

use nib_analysis::nixon::TextRange;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Severity {
  Error,
  Warning,
  Hint,
}

impl Severity {
  /// Returns the lowercase name used in output, such as `warning`.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Error => "error",
      Self::Warning => "warning",
      Self::Hint => "hint",
    }
  }
}

impl fmt::Display for Severity {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(self.as_str())
  }
}

/// Editor hints corresponding to LSP diagnostic tags.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Tag {
  /// Unused code, typically dimmed.
  Unnecessary,
  /// Deprecated code, typically struck through.
  Deprecated,
}

/// Additional context attached to a diagnostic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Note {
  pub range:   Option<TextRange>,
  pub message: String,
}

/// Whether a fix can be applied without review.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum FixSafety {
  /// The fix keeps the evaluation result.
  Safe,
  /// The fix may change behaviour, for example by forcing evaluation.
  Unsafe,
}

impl FixSafety {
  /// Returns the lowercase name used in output.
  #[must_use]
  pub const fn as_str(self) -> &'static str {
    match self {
      Self::Safe => "safe",
      Self::Unsafe => "unsafe",
    }
  }
}

/// Replaces `range` of the original text with `replacement`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TextEdit {
  /// Original byte range, empty for an insertion.
  pub range:       TextRange,
  pub replacement: String,
}

impl TextEdit {
  #[must_use]
  pub fn replace(range: TextRange, replacement: impl Into<String>) -> Self {
    Self {
      range,
      replacement: replacement.into(),
    }
  }

  #[must_use]
  pub const fn delete(range: TextRange) -> Self {
    Self {
      range,
      replacement: String::new(),
    }
  }

  #[must_use]
  pub fn insert(offset: nib_analysis::nixon::TextSize, text: impl Into<String>) -> Self {
    Self {
      range:       TextRange::new(offset, offset),
      replacement: text.into(),
    }
  }

  /// Whether the edits overlap or start at the same byte.
  ///
  /// Adjacent edits are compatible. A shared start makes the order
  /// ambiguous even when one edit is an insertion.
  #[must_use]
  pub fn overlaps(&self, other: &Self) -> bool {
    let (left, right) = (self.range, other.range);
    (left.start() < right.end() && right.start() < left.end()) || left.start() == right.start()
  }
}

/// A set of edits that resolves a diagnostic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fix {
  /// A short imperative description, such as ``Remove `a` ``.
  pub title:  String,
  /// Whether the fix may be applied without review.
  pub safety: FixSafety,
  /// Non-overlapping edits against the original text.
  pub edits:  Vec<TextEdit>,
}

impl Fix {
  #[must_use]
  pub fn safe(title: impl Into<String>, edits: Vec<TextEdit>) -> Self {
    Self {
      title: title.into(),
      safety: FixSafety::Safe,
      edits,
    }
  }

  #[must_use]
  pub fn unsafe_(title: impl Into<String>, edits: Vec<TextEdit>) -> Self {
    Self {
      title: title.into(),
      safety: FixSafety::Unsafe,
      edits,
    }
  }
}

/// A problem found by a rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Diagnostic {
  pub rule:     &'static str,
  pub severity: Severity,
  /// Source range excluding surrounding trivia.
  pub range:    TextRange,
  /// A one-line description.
  pub message:  String,
  /// Additional context.
  pub notes:    Vec<Note>,
  /// Alternatives in preference order. [`crate::apply_fixes`] considers
  /// only the first allowed by the fix mode.
  pub fixes:    Vec<Fix>,
  /// Presentation hints.
  pub tags:     Vec<Tag>,
}

impl Diagnostic {
  pub fn note_at(&mut self, range: TextRange, message: impl Into<String>) -> &mut Self {
    self.notes.push(Note {
      range:   Some(range),
      message: message.into(),
    });
    self
  }

  pub fn note(&mut self, message: impl Into<String>) -> &mut Self {
    self.notes.push(Note {
      range:   None,
      message: message.into(),
    });
    self
  }

  pub fn fix(&mut self, fix: Fix) -> &mut Self {
    self.fixes.push(fix);
    self
  }

  pub fn maybe_fix(&mut self, fix: Option<Fix>) -> &mut Self {
    self.fixes.extend(fix);
    self
  }

  pub fn tag(&mut self, tag: Tag) -> &mut Self {
    if !self.tags.contains(&tag) {
      self.tags.push(tag);
    }
    self
  }
}
