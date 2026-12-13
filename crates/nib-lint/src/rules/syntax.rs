use nib_analysis::{
  Parsed,
  PositionEncoding,
  nixon::{self, DiagnosticKind, TextRange},
  syntax::{describe_kind, trim_range},
};

use crate::Context;

macro_rules! syntax_rules {
  ($($static:ident $name:literal $summary:literal;)+) => {
    $(define_rule! {
      $static {
        name: $name,
        summary: $summary,
        category: Syntax,
        default: On(Error),
        check: file(check),
      }
    })+
  };
}

syntax_rules! {
  SYNTAX_ERROR "syntax-error" "Invalid Nix syntax";
  DUPLICATE_ATTRIBUTE "duplicate-attribute" "Duplicate attribute";
  CONFLICTING_ATTRIBUTE
    "conflicting-attribute"
    "Conflicting attribute definitions";
  DUPLICATE_PARAMETER "duplicate-parameter" "Duplicate parameter";
  DYNAMIC_ATTRIBUTE_IN_LET "dynamic-attribute-in-let" "Dynamic `let` binding";
  DYNAMIC_ATTRIBUTE_IN_INHERIT
    "dynamic-attribute-in-inherit"
    "Dynamic name in `inherit`";
  NUMBER_OUT_OF_RANGE "number-out-of-range" "Number out of range";
  PATH_TRAILING_SLASH "path-trailing-slash" "Trailing slash in a path";
  PIPE_OPERATOR_DISABLED
    "pipe-operator-disabled"
    "Disabled pipe operator";
}

fn check(context: &mut Context<'_>) {
  let name = context.rule.name;
  let parsed = context.parsed();
  if name == "syntax-error"
    && let Some(error) = parsed.input_error()
  {
    context.report(TextRange::default(), format!("cannot parse file: {error}"));
  }
  let document = context.document();
  let source = context.text();
  let mut last_line = None;
  for diagnostic in document.diagnostics() {
    if rule_for(diagnostic.kind()) != Some(name) {
      continue;
    }
    let range = trim_range(context.parsed(), diagnostic.range());
    if name == "syntax-error" {
      // Error recovery tends to trip several times over one mistake;
      // the first error on a line is the useful one.
      let line = context
        .line_index()
        .position(source, range.start(), PositionEncoding::Utf8)
        .line;
      if last_line.replace(line) == Some(line) {
        continue;
      }
    }
    let text = &source[range.start().as_usize()..range.end().as_usize()];
    context.report(range, message(*diagnostic, text));
  }
}

// Validation errors can leave the tree intact. Only parse failures
// invalidate fixes throughout the file.
#[must_use]
pub(crate) fn has_syntax_errors(parsed: &Parsed) -> bool {
  parsed.input_error().is_some()
    || parsed
      .document()
      .diagnostics()
      .iter()
      .any(|diagnostic| rule_for(diagnostic.kind()) == Some("syntax-error"))
}

// Unmapped diagnostics fall back to `syntax-error`. The parser leaves
// identifier and URI checks to `undefined-variable` and
// `deprecated-url-literal`.
const fn rule_for(kind: DiagnosticKind) -> Option<&'static str> {
  Some(match kind {
    DiagnosticKind::DuplicateAttribute => "duplicate-attribute",
    DiagnosticKind::ConflictingAttribute => "conflicting-attribute",
    DiagnosticKind::DuplicateParameter => "duplicate-parameter",
    DiagnosticKind::DynamicAttributeInLet => "dynamic-attribute-in-let",
    DiagnosticKind::DynamicAttributeInInherit => "dynamic-attribute-in-inherit",
    DiagnosticKind::IntegerOverflow | DiagnosticKind::FloatOutOfRange => "number-out-of-range",
    DiagnosticKind::TrailingSlashPath => "path-trailing-slash",
    DiagnosticKind::ExperimentalFeatureDisabled => "pipe-operator-disabled",
    DiagnosticKind::UndefinedVariable | DiagnosticKind::UriLiteral => {
      return None;
    },
    _ => "syntax-error",
  })
}

fn message(diagnostic: nixon::Diagnostic, text: &str) -> String {
  let found = describe_kind(diagnostic.found());
  match (diagnostic.kind(), diagnostic.expected()) {
    (DiagnosticKind::UnexpectedToken, Some(expected)) => {
      format!("expected {}, found {found}", describe_kind(expected))
    },
    (DiagnosticKind::UnexpectedEof, Some(expected)) => {
      format!("expected {} at end of file", describe_kind(expected))
    },
    (DiagnosticKind::UnexpectedEof, None) => "unexpected end of file".to_owned(),
    (DiagnosticKind::InvalidToken, _) => {
      if text.starts_with("/*") {
        "unterminated comment".to_owned()
      } else {
        format!(
          "invalid token `{}`",
          text.chars().take(16).collect::<String>()
        )
      }
    },
    (DiagnosticKind::TrailingInput, _) => {
      format!("unexpected {found} after expression")
    },
    (DiagnosticKind::NestingLimit, _) => "expression is nested too deeply".to_owned(),
    (DiagnosticKind::ExperimentalFeatureDisabled, _) => {
      format!("`{text}` requires `pipe-operators`")
    },
    (DiagnosticKind::IntegerOverflow, _) => {
      format!("integer `{text}` does not fit in 64 bits")
    },
    (DiagnosticKind::FloatOutOfRange, _) => {
      format!("float `{text}` is out of range")
    },
    (DiagnosticKind::TrailingSlashPath, _) => {
      format!("path `{text}` ends with a slash")
    },
    (DiagnosticKind::DuplicateParameter, _) => {
      format!("duplicate parameter `{text}`")
    },
    (DiagnosticKind::DuplicateAttribute, _) => {
      format!("duplicate attribute `{text}`")
    },
    (DiagnosticKind::ConflictingAttribute, _) => {
      format!("conflicting definitions of `{text}`")
    },
    (DiagnosticKind::DynamicAttributeInLet, _) => {
      format!("dynamic name `{text}` in `let`")
    },
    (DiagnosticKind::DynamicAttributeInInherit, _) => "`inherit` requires static names".to_owned(),
    (DiagnosticKind::UnexpectedToken, None) => {
      format!("unexpected {found}")
    },
    _ => diagnostic.to_string(),
  }
}
