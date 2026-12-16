//! Builtin metadata and global names from the configured Nix.
//!
//! The language dump supplies documentation but can omit attributes.
//! An attribute listing fills gaps. A separate probe determines which
//! names work without the `builtins.` prefix.

use std::{collections::BTreeMap, fmt::Write as _};

use nib_analysis::syntax::is_identifier;
use serde::{Deserialize, Serialize};

use crate::EvalError;

/// An expression that parses only when pipe operators are enabled: the
/// CppNix feature `pipe-operators` or the Lix feature `pipe-operator`.
pub const PIPE_PROBE: &str = "1 |> (x: x)";

const PIPE_DISABLED: &[&str] = &[
  "experimental Nix feature 'pipe-operators' is disabled",
  "Pipe operator is disabled",
];

/// Interprets [`PIPE_PROBE`] under the user's feature settings.
///
/// Only a result of `1` or a known disabled-feature error is conclusive.
/// Returns `None` for other output and process failures.
#[must_use]
pub fn parse_pipe_probe(outcome: &Result<String, EvalError>) -> Option<bool> {
  match outcome {
    Ok(stdout) => (stdout.trim() == "1").then_some(true),
    Err(EvalError::Failed { stderr, .. }) => {
      PIPE_DISABLED
        .iter()
        .any(|message| stderr.contains(message))
        .then_some(false)
    },
    Err(_) => None,
  }
}

/// One attribute of `builtins`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Builtin {
  /// The attribute name, such as `foldl'`.
  pub name:                 String,
  /// The number of arguments of a primop.
  pub arity:                Option<u32>,
  /// The argument names of a primop, as documented.
  pub args:                 Vec<String>,
  /// The documentation, in Markdown.
  pub doc:                  Option<String>,
  /// Whether it is a constant rather than a primop, when documented.
  pub constant:             Option<bool>,
  /// The type of a constant, such as `set` or `string`.
  pub value_type:           Option<String>,
  /// Whether the constant is only available outside pure evaluation.
  pub impure_only:          bool,
  /// The experimental feature that must be enabled for it to exist.
  pub experimental_feature: Option<String>,
}

/// Where the builtin names came from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
  /// `__dump-language` and `builtins.attrNames builtins`.
  DumpAndAttrNames,
  /// `builtins.attrNames builtins` alone.
  AttrNames,
  /// nib's static list, without asking Nix.
  Static,
}

/// Everything known about the builtins of one implementation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Builtins {
  /// Every attribute of `builtins`, sorted by name.
  pub builtins: Vec<Builtin>,
  /// Every name bound in the global scope, such as `map`, `__add` and
  /// `builtins`, sorted.
  pub globals:  Vec<String>,
  /// Where the names came from.
  pub source:   Source,
}

impl Builtins {
  /// Returns the attribute names of `builtins`, sorted.
  #[must_use]
  pub fn names(&self) -> Vec<String> {
    self
      .builtins
      .iter()
      .map(|builtin| builtin.name.clone())
      .collect()
  }

  /// Attributes the running evaluator removes in pure mode.
  #[must_use]
  pub fn impure_names(&self) -> Vec<String> {
    self
      .builtins
      .iter()
      .filter(|b| b.impure_only)
      .map(|b| b.name.clone())
      .collect()
  }

  /// Returns the experimental features gating any builtin, sorted.
  #[must_use]
  pub fn experimental_features(builtins: &[Builtin]) -> Vec<String> {
    let mut features = builtins
      .iter()
      .filter_map(|builtin| builtin.experimental_feature.clone())
      .collect::<Vec<_>>();
    features.sort();
    features.dedup();
    features
  }
}

#[derive(Deserialize)]
struct DumpEntry {
  args:                 Option<Vec<String>>,
  arity:                Option<u32>,
  doc:                  Option<String>,
  #[serde(rename = "experimental-feature")]
  experimental_feature: Option<String>,
  #[serde(rename = "type")]
  value_type:           Option<String>,
  #[serde(rename = "impure-only", default)]
  impure_only:          bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Dump {
  // Lix keeps primops and constants separate and supplies `arity`.
  Split {
    builtins:  BTreeMap<String, DumpEntry>,
    constants: BTreeMap<String, DumpEntry>,
  },
  // CppNix identifies constants by `type` in a single object.
  Flat(BTreeMap<String, DumpEntry>),
}

/// Parses the output of `nix __dump-language`, sorted by name.
///
/// # Errors
///
/// Returns an error when the output is not one of the known layouts.
pub fn parse_dump(text: &str) -> Result<Vec<Builtin>, serde_json::Error> {
  let entries = match serde_json::from_str::<Dump>(text)? {
    Dump::Split {
      mut builtins,
      constants,
    } => {
      builtins.extend(constants);
      builtins
    },
    Dump::Flat(entries) => entries,
  };
  Ok(
    entries
      .into_iter()
      .map(|(name, entry)| {
        let constant = entry.value_type.is_some() || entry.args.is_none();
        let args = entry.args.unwrap_or_default();
        let arity = if constant {
          None
        } else {
          entry.arity.or_else(|| u32::try_from(args.len()).ok())
        };
        Builtin {
          name,
          arity,
          args,
          doc: entry.doc.filter(|doc| !doc.is_empty()),
          constant: Some(constant),
          value_type: entry.value_type,
          impure_only: entry.impure_only,
          experimental_feature: entry.experimental_feature,
        }
      })
      .collect(),
  )
}

/// Parses the JSON output of `builtins.attrNames builtins`.
///
/// # Errors
///
/// Returns an error when the output is not a list of strings.
pub fn parse_attr_names(text: &str) -> Result<Vec<String>, serde_json::Error> {
  serde_json::from_str(text)
}

/// Merges documented and observed attributes in name order.
///
/// Keeps dump-only names because the dump can enable extra features.
#[must_use]
pub fn merge(documented: Vec<Builtin>, names: Vec<String>) -> Vec<Builtin> {
  let mut all = documented
    .into_iter()
    .map(|builtin| (builtin.name.clone(), builtin))
    .collect::<BTreeMap<_, _>>();
  for name in names {
    all.entry(name.clone()).or_insert_with(|| {
      Builtin {
        name,
        ..Builtin::default()
      }
    });
  }
  all.into_values().collect()
}

/// Lists each builtin name and its `__`-prefixed global candidate.
#[must_use]
pub fn globals_candidates(names: &[String]) -> Vec<String> {
  names
    .iter()
    .filter(|name| is_identifier(name))
    .flat_map(|name| [name.clone(), format!("__{name}")])
    .collect()
}

/// Builds a probe returning each bound candidate's name or `null` if unbound.
///
/// A `with` supplies a marker for unbound names without shadowing globals.
/// This avoids unbound-variable errors before evaluation. A throwing value
/// must be bound because the marker never throws. A list avoids the special
/// JSON coercion of sets containing `__toString` or `outPath`.
#[must_use]
pub fn globals_probe(candidates: &[String]) -> String {
  let mut expression = String::from("with {");
  for name in candidates {
    let _ = write!(expression, " {name} = {{ __nibAbsent = null; }};");
  }
  expression.push_str(" }; [");
  for name in candidates {
    let _ = write!(
      expression,
      " (if (builtins.tryEval ({name} ? __nibAbsent)).value then null else \"{name}\")"
    );
  }
  expression.push_str(" ]");
  expression
}

/// Globals resolved by the Nix parser before [`globals_probe`] can see them.
pub use nib_analysis::PARSER_GLOBALS;

/// Parses the result of [`globals_probe`] into the bound names, plus
/// [`PARSER_GLOBALS`], sorted.
///
/// # Errors
///
/// Returns an error when the output is not a list of strings and `null`s.
pub fn parse_globals_probe(text: &str) -> Result<Vec<String>, serde_json::Error> {
  let mut bound = serde_json::from_str::<Vec<Option<String>>>(text)?
    .into_iter()
    .flatten()
    .chain(PARSER_GLOBALS.iter().map(|name| (*name).to_owned()))
    .collect::<Vec<_>>();
  bound.sort();
  bound.dedup();
  Ok(bound)
}

#[cfg(test)]
mod tests {
  use std::{fs, path::Path, time::Duration};

  use super::*;
  use crate::process::error_message;

  #[test]
  fn recorded_builtins_parse() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for case in ["cppnix-2.36", "lix-2.95"] {
      let dir = root.join(case);
      let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap_or_default();
      let documented = parse_dump(&read("dump-language.json"));
      assert!(documented.is_ok(), "{case}: {documented:?}");
      let documented = documented.unwrap_or_default();
      let names = parse_attr_names(&read("attr-names.json"));
      assert!(names.is_ok(), "{case}: {names:?}");
      let names = names.unwrap_or_default();
      let merged = merge(documented, names.clone());
      assert!(merged.len() >= names.len(), "{case}");
      assert!(
        merged
          .iter()
          .any(|b| b.name == "map" && b.arity == Some(2) && b.doc.is_some()),
        "{case}"
      );
      let globals = parse_globals_probe(&read("globals-probe.json"));
      assert!(globals.is_ok(), "{case}: {globals:?}");
      let globals = globals.unwrap_or_default();
      for expected in ["map", "__add", "builtins", "import", "derivation"] {
        assert!(globals.iter().any(|g| g == expected), "{case}: {expected}");
      }
    }
  }

  #[test]
  fn pipe_probe_outcomes() {
    let failed = |stderr: &str| {
      Err(EvalError::Failed {
        command: "nix-instantiate".to_owned(),
        status:  "exit status: 1".to_owned(),
        stderr:  error_message(stderr),
      })
    };
    assert_eq!(parse_pipe_probe(&Ok("1\n".to_owned())), Some(true));
    assert_eq!(
      parse_pipe_probe(&failed(
        "error: experimental Nix feature 'pipe-operators' is disabled\n"
      )),
      Some(false)
    );
    assert_eq!(
      parse_pipe_probe(&failed(
        r"warning: unknown experimental feature 'pipe-operators'
error: Pipe operator is disabled
"
      )),
      Some(false)
    );
    assert_eq!(
      parse_pipe_probe(&failed("error: syntax error, unexpected end of file\n")),
      None
    );
    assert_eq!(
      parse_pipe_probe(&Err(EvalError::Timeout {
        command: "nix-instantiate".to_owned(),
        limit:   Duration::from_secs(1),
      })),
      None
    );
    assert_eq!(parse_pipe_probe(&Ok("2\n".to_owned())), None);
  }
}
