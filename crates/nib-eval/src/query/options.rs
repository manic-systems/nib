//! Configuration options and their definitions.
//!
//! Submodule paths use templates such as `users.users.<name>.shell`.
//! At [`MAX_LEVEL`] the tree marks further descent as truncated.

use std::{collections::HashMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{cap, run};
use crate::{EvalError, NixCli, Run, target::Target, workspace::Workspace};

pub const OPTIONS_NIX: &str = include_str!("../nix/options.nix");

pub const OPTION_NIX: &str = include_str!("../nix/option.nix");

/// Whether `segment` matches any name in a template path.
///
/// Recognises `*` and angle-bracketed segments such as `<name>`.
#[must_use]
pub fn is_placeholder(segment: &str) -> bool {
  segment == "*" || (segment.starts_with('<') && segment.ends_with('>'))
}

/// How many submodules deep the tree goes.
pub const MAX_LEVEL: u32 = 3;

/// What an option's type allows, as far as an editor can use it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "kind")]
pub enum TypeShape {
  Bool,
  /// An integer, possibly bounded.
  Int,
  Float,
  String,
  Path,
  Package,
  Enum {
    values: Vec<Value>,
  },
  ListOf {
    element: Box<Self>,
  },
  AttrsOf {
    element: Box<Self>,
  },
  NullOr {
    element: Box<Self>,
  },
  Either {
    alternatives: Vec<Self>,
  },
  /// A submodule with options nested under this path.
  Submodule {
    /// Whether it allows attributes it does not declare.
    #[serde(default)]
    freeform:       bool,
    /// The module system its modules are written for, such as `homeManager`.
    #[serde(default)]
    class:          Option<String>,
    /// Whether a set defining it holds option values only, so that `config`,
    /// `options` and `imports` have no special meaning.
    #[serde(default)]
    shorthand_only: bool,
  },
  Function,
  Anything,
  /// A type nib does not classify, by its name.
  Unknown {
    name: String,
  },
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawType {
  #[serde(default)]
  name:           Option<String>,
  #[serde(default)]
  constructor:    Option<String>,
  #[serde(default)]
  values:         Option<Vec<Value>>,
  #[serde(default)]
  nested:         std::collections::BTreeMap<String, Option<Self>>,
  #[serde(default)]
  class:          Option<String>,
  #[serde(default, rename = "shorthandOnly")]
  shorthand_only: bool,
}

impl RawType {
  fn nested(&self, key: &str) -> TypeShape {
    self.nested.get(key).and_then(Option::as_ref).map_or(
      TypeShape::Unknown {
        name: String::new(),
      },
      Self::shape,
    )
  }

  // Constructors survive refinements and parameterised display names
  // (ints.between, strMatching). Custom types can omit the functor.
  fn shape(&self) -> TypeShape {
    let name = self.name.as_deref().unwrap_or_default();
    match self.constructor.as_deref().unwrap_or(name) {
      "bool" | "boolean" | "boolByOr" => TypeShape::Bool,
      "float" | "number" | "numberBetween" | "numberPositive" | "numberNonnegative" => {
        TypeShape::Float
      },
      "str" | "string" | "lines" | "commas" | "envVar" | "singleLineStr" | "nonEmptyStr"
      | "strMatching" | "separatedString" | "passwdEntry" => TypeShape::String,
      "path" | "pathInStore" | "externalPath" | "pathWith" => TypeShape::Path,
      "package" | "shellPackage" => TypeShape::Package,
      "enum" => {
        TypeShape::Enum {
          values: self.values.clone().unwrap_or_default(),
        }
      },
      "listOf" | "nonEmptyListOf" => {
        TypeShape::ListOf {
          element: Box::new(self.nested("elemType")),
        }
      },
      "attrsOf" | "lazyAttrsOf" | "attrsWith" => {
        TypeShape::AttrsOf {
          element: Box::new(self.nested("elemType")),
        }
      },
      "nullOr" => {
        TypeShape::NullOr {
          element: Box::new(self.nested("elemType")),
        }
      },
      "uniq" | "unique" => self.nested("elemType"),
      "coercedTo" => self.nested("finalType"),
      "either" | "oneOf" => {
        let mut alternatives = Vec::new();
        for side in ["left", "right"] {
          match self.nested(side) {
            TypeShape::Either {
              alternatives: inner,
            } => alternatives.extend(inner),
            other => alternatives.push(other),
          }
        }
        TypeShape::Either { alternatives }
      },
      "submodule" => {
        TypeShape::Submodule {
          freeform:       self.nested.contains_key("freeformType"),
          class:          self.class.clone(),
          shorthand_only: self.shorthand_only,
        }
      },
      "functionTo" => TypeShape::Function,
      "anything" | "unspecified" | "raw" => TypeShape::Anything,
      "int" | "intBetween" | "unsignedInt" | "positiveInt" => TypeShape::Int,
      _ => {
        TypeShape::Unknown {
          name: name.to_owned(),
        }
      },
    }
  }
}

/// Where an option is declared.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Declaration {
  pub file:   PathBuf,
  /// The line, from 1, when nixpkgs records it in `declarationPositions`.
  pub line:   Option<u32>,
  /// The column, from 1.
  pub column: Option<u32>,
}

/// Whether an option is still in use.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "status")]
pub enum Status {
  Current,
  /// Definitions forward to the new name in `to`.
  Renamed {
    /// The option it was renamed to.
    to: String,
  },
  /// Defining this removed option fails.
  Removed {
    /// What to do instead, as the module says.
    message: String,
  },
}

/// Option metadata at one template path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OptionInfo {
  /// The path, with placeholders ([`is_placeholder`]) inside submodules.
  pub path:         Vec<String>,
  /// The type as the module system describes it, such as `list of string`.
  pub type_name:    Option<String>,
  pub shape:        TypeShape,
  /// The description, in Markdown.
  pub description:  Option<String>,
  /// Where it is declared.
  pub declarations: Vec<Declaration>,
  /// Whether its sub-options were cut off at [`MAX_LEVEL`].
  pub truncated:    bool,
  /// Whether it is described without type, description and sub-options,
  /// because evaluating them failed.
  pub incomplete:   bool,
  /// Whether it was renamed or removed.
  pub status:       Status,
}

impl OptionInfo {
  /// Returns the path joined by dots, as the module system shows it.
  #[must_use]
  pub fn name(&self) -> String {
    self.path.join(".")
  }
}

/// Option metadata for a configuration, including incomplete entries.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct OptionTree {
  /// The options, sorted by path.
  pub options:  Vec<OptionInfo>,
  /// The options described without type, description and sub-options,
  /// because evaluating those failed ([`option_tree`]).
  pub excluded: Vec<String>,
}

impl OptionTree {
  /// Returns the option at `path`, matching placeholders by any name.
  #[must_use]
  pub fn find(&self, path: &[&str]) -> Option<&OptionInfo> {
    self.options.iter().find(|option| {
      option.path.len() == path.len()
        && option
          .path
          .iter()
          .zip(path)
          .all(|(own, wanted)| own == wanted || is_placeholder(own))
    })
  }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawOption {
  loc:          Vec<String>,
  #[serde(rename = "type")]
  type_name:    Option<String>,
  shape:        Option<RawType>,
  description:  Option<String>,
  truncated:    bool,
  incomplete:   bool,
  declarations: Option<Vec<Declaration>>,
}

#[derive(Deserialize)]
struct RawTree {
  options: Vec<RawOption>,
  removed: Vec<String>,
}

/// How many times the tree is listed again after an error.
pub const MAX_RETRIES: usize = 16;

/// Lists options, reusing `excluded` from a previous tree to avoid retries.
///
/// On evaluation failure, retries with the innermost failing option marked
/// incomplete or with removal messages disabled. Each retry evaluates the
/// tree again, up to [`MAX_RETRIES`] times.
///
/// # Errors
///
/// Fails if no further exclusion applies, retries run out, the process
/// fails or the result cannot be decoded.
pub fn option_tree(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  excluded: &[String],
  run_with: &Run,
) -> Result<OptionTree, EvalError> {
  let mut excluded = excluded.to_vec();
  let mut removed = true;
  for _ in 0..=MAX_RETRIES {
    let args = json!({ "maxLevel": MAX_LEVEL, "excluded": excluded, "removed": removed });
    match run::<RawTree>(backend, workspace, target, OPTIONS_NIX, &args, run_with) {
      Ok(raw) => return Ok(build_tree(raw, excluded)),
      Err(EvalError::Evaluation(failure)) => {
        // The innermost option not yet excluded: when an excluded one still
        // fails, the option whose sub-options include it goes next.
        let culprit = failure
          .trace
          .iter()
          .filter_map(|frame| frame.message.strip_prefix("nib-option: "))
          .find(|option| !excluded.iter().any(|known| known == option));
        match culprit {
          Some(option) => {
            excluded.push(option.to_owned());
          },
          None
            if removed
              && failure
                .trace
                .iter()
                .any(|frame| frame.message == "nib-removed") =>
          {
            removed = false;
          },
          _ => return Err(EvalError::Evaluation(failure)),
        }
      },
      Err(error) => return Err(error),
    }
  }
  Err(EvalError::Evaluation(crate::EvalFailure::message(format!(
    "the option tree still failed after leaving out {} options",
    excluded.len()
  ))))
}

fn build_tree(raw: RawTree, excluded: Vec<String>) -> OptionTree {
  let mut options = raw
    .options
    .into_iter()
    .map(|option| {
      let name = option.loc.join(".");
      let status = status(&name, option.description.as_deref(), &raw.removed);
      OptionInfo {
        shape: option.shape.map_or(
          TypeShape::Unknown {
            name: String::new(),
          },
          |shape| shape.shape(),
        ),
        type_name: option.type_name,
        description: option.description,
        declarations: option.declarations.unwrap_or_default(),
        truncated: option.truncated,
        incomplete: option.incomplete,
        status,
        path: option.loc,
      }
    })
    .collect::<Vec<_>>();
  options.sort_by(|a, b| a.path.cmp(&b.path));
  OptionTree { options, excluded }
}

fn status(name: &str, description: Option<&str>, removed: &[String]) -> Status {
  if let Some(to) = description
    .and_then(|text| text.strip_prefix("Alias of {option}`"))
    .and_then(|rest| rest.split_once('`'))
    .map(|(to, _)| to.to_owned())
  {
    return Status::Renamed { to };
  }
  let prefix = format!("The option definition `{name}' in ");
  removed
    .iter()
    .find_map(|message| {
      let rest = message.strip_prefix(&prefix)?;
      let (_, instructions) = rest.split_once("please remove it.")?;
      Some(Status::Removed {
        message: instructions.trim().to_owned(),
      })
    })
    .unwrap_or(Status::Current)
}

/// One definition of an option.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Definition {
  /// Nix only records the file. The editor finds the attribute inside it.
  pub file:  PathBuf,
  /// The defined value, rendered.
  pub value: String,
}

/// One option in detail.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct OptionDetail {
  /// The default, as text.
  pub default:     Option<String>,
  /// The example, as text.
  pub example:     Option<String>,
  /// The final value, rendered, or why it could not be evaluated. `None`
  /// without an instance path or when the configuration has nothing there.
  pub value:       Option<Result<String, crate::EvalFailure>>,
  /// Every definition, for options outside submodules, or why they could
  /// not be evaluated.
  pub definitions: Result<Vec<Definition>, crate::EvalFailure>,
}

#[derive(Deserialize)]
struct RawDetail {
  default:     Option<String>,
  example:     Option<String>,
  value:       Option<String>,
  definitions: Option<Vec<Definition>>,
}

/// Looks up an option, its default and example, and, for an instance path,
/// its value and definitions.
///
/// When a field fails to evaluate, retries without that field, so each one
/// fails on its own. A failed value or definitions carry their own error; a
/// failed default or example is left out.
///
/// # Errors
///
/// Fails if finding the option fails, the process fails or the result cannot
/// be decoded.
pub fn option_detail(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  template_path: &[String],
  instance_path: Option<&[String]>,
  run_with: &Run,
) -> Result<OptionDetail, EvalError> {
  let concrete = instance_path.is_some();
  let mut failed = HashMap::<&str, crate::EvalFailure>::new();
  // Every retry adds another field to `failed`, so there are at most four.
  loop {
    let healthy = |field: &str| !failed.contains_key(field);
    let args = json!({
      "templatePath": template_path,
      "instancePath": instance_path,
      "default": healthy("default"),
      "example": healthy("example"),
      "value": concrete && healthy("value"),
      "definitions": concrete && healthy("definitions"),
    });
    let failure = match run::<RawDetail>(backend, workspace, target, OPTION_NIX, &args, run_with) {
      Ok(raw) => return Ok(build_detail(raw, failed)),
      Err(EvalError::Evaluation(failure)) => failure,
      Err(error) => return Err(error),
    };
    let culprit = ["default", "example", "value", "definitions"]
      .into_iter()
      .find(|field| {
        healthy(field)
          && failure
            .trace
            .iter()
            .any(|frame| frame.message.strip_prefix("nib-field: ") == Some(field))
      });
    let Some(culprit) = culprit else {
      return Err(EvalError::Evaluation(failure));
    };
    failed.insert(culprit, failure);
  }
}

fn build_detail(raw: RawDetail, mut failed: HashMap<&str, crate::EvalFailure>) -> OptionDetail {
  let definitions = raw.definitions.unwrap_or_default().into_iter();
  OptionDetail {
    default:     raw.default.map(cap),
    example:     raw.example.map(cap),
    value:       failed
      .remove("value")
      .map(Err)
      .or_else(|| raw.value.map(|value| Ok(cap(value)))),
    definitions: failed.remove("definitions").map_or_else(
      || {
        Ok(
          definitions
            .map(|definition| {
              Definition {
                value: cap(definition.value),
                ..definition
              }
            })
            .collect(),
        )
      },
      Err,
    ),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn recognises_renamed_and_removed() {
    assert_eq!(
      status("a.old", Some("Alias of {option}`a.new`."), &[]),
      Status::Renamed {
        to: "a.new".to_owned(),
      }
    );
    let removed = vec![
      "The option definition `a.gone' in  no longer has any effect; please remove it.\nUse b.\n"
        .to_owned(),
    ];
    assert_eq!(status("a.gone", None, &removed), Status::Removed {
      message: "Use b.".to_owned(),
    });
    assert_eq!(status("a.other", None, &removed), Status::Current);
  }
}
