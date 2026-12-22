//! Values of arguments that `context.nix` gives a file, looked at one
//! attribute at a time.

use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc};

use nib_analysis::{
  syntax::quote,
  types::{Field, Lazy, Root, Type, ValueId, source_hash},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{RENDER_NIX, cap, decode, packages::attribute_position};
use crate::{
  Digest,
  EvalError,
  EvalFailure,
  NixCli,
  Position,
  Run,
  bindings::loader,
  cache::{hash_key, short_hash},
  eval::json_literal,
  session::Query,
  workspace::Workspace,
};

pub const VALUE_NIX: &str = include_str!("../nix/value.nix");

/// Which value inside a loaded `context.nix` to probe.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum Place {
  /// Arguments passed to `context.nix` itself (`{ flake, root }`).
  Arguments,
  /// Positional argument at this index for an entry. A plain value is index 0.
  Argument(String, usize),
}

/// Identifies a single root value in a `context.nix` file.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ValueSource {
  pub file:  PathBuf,
  pub place: Place,
}

impl ValueSource {
  /// Returns a workspace-unique identifier for this value source.
  #[must_use]
  pub fn id(&self, workspace: &Workspace) -> ValueId {
    ValueId(short_hash(&(&workspace.root, self)))
  }

  // Nix expression selecting this value from the loaded context file.
  fn select(&self, target: &str) -> String {
    match &self.place {
      Place::Arguments => format!("{target}.arguments"),
      Place::Argument(key, index) => format!("{target}.argument {} {index}", quote(key)),
    }
  }
}

/// Probed value at a path beneath a `context.nix` root, or the evaluation
/// error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValueQuery {
  pub source: ValueSource,
  pub path:   Vec<String>,
  /// Whether to render the value as text, dropped after a render failure.
  text:       bool,
}

impl ValueQuery {
  #[must_use]
  pub const fn new(source: ValueSource, path: Vec<String>) -> Self {
    Self {
      source,
      path,
      text: true,
    }
  }

  pub(crate) const fn drop_text(&mut self) -> bool {
    let dropped = self.text;
    self.text = false;
    dropped
  }

  pub(crate) fn function(&self, target: &str) -> String {
    format!(
      "{{ target }}: ({VALUE_NIX}) {{ value = {}; render = ({RENDER_NIX}).shallow; args = {}; }}",
      self.source.select(target),
      json_literal(&json!({ "path": self.path, "text": self.text }))
    )
  }

  pub(crate) fn decode(value: Value) -> Result<ValueDetail, EvalError> {
    decode::<Raw>(value).map(|raw| Ok(ValueInfo::new(raw)))
  }
}

/// What a [`ValueQuery`] found.
pub type ValueDetail = Result<ValueInfo, EvalFailure>;

/// Shallow summary of a Nix value (its kind, direct attribute names, or
/// rendered text, without recursing into nested values).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ValueInfo {
  /// Its `builtins.typeOf`, or `missing` when the path leads nowhere.
  pub kind:      String,
  /// The value, rendered, unless rendering fails.
  pub text:      Option<String>,
  /// The names of a set's attributes.
  pub names:     Vec<String>,
  /// The named parameters of a function, and whether each is optional.
  pub arguments: BTreeMap<String, bool>,
  /// The types of a short list's items.
  pub items:     Option<Vec<String>>,
  /// Where the attribute is defined.
  pub position:  Option<Position>,
  /// The [`source_hash`] of that file.
  pub source:    Option<u64>,
}

#[derive(Deserialize)]
struct Raw {
  #[serde(rename = "type")]
  kind:      String,
  text:      Option<String>,
  names:     Option<Vec<String>>,
  arguments: Option<BTreeMap<String, bool>>,
  items:     Option<Vec<String>>,
  position:  Option<Value>,
}

impl ValueInfo {
  fn new(raw: Raw) -> Self {
    // An expression nib wrote has positions outside any file.
    let position = raw
      .position
      .as_ref()
      .and_then(attribute_position)
      .filter(|position| position.file.is_absolute());
    let source = position
      .as_ref()
      .and_then(|position| Some(source_hash(&fs::read(&position.file).ok()?)));
    Self {
      kind: raw.kind,
      text: raw.text.map(cap),
      names: raw.names.unwrap_or_default(),
      arguments: raw.arguments.unwrap_or_default(),
      items: raw.items,
      position,
      source,
    }
  }

  /// Converts this summary into a [`Type`] at `path` below `root` (with child
  /// attributes pointing back to `root` for lazy probing), or `None` if the
  /// path is missing.
  #[must_use]
  pub fn ty(&self, root: Root, path: &[String]) -> Option<Type> {
    Some(match self.kind.as_str() {
      "missing" => return None,
      "set" => {
        let fields = self.names.iter().map(|name| {
          let path = path.iter().chain([name]).cloned().collect();
          (name.clone(), Field::of(Lazy::Eval(root, path)))
        });
        // Keep the set open so future evaluations can add attributes.
        Type::attrs(fields, true)
      },
      "list" => {
        let items = self.items.iter().flatten().map(|kind| plain(kind));
        Type::List(Arc::new(if self.items.is_some() {
          Type::union(items)
        } else {
          Type::Unknown
        }))
      },
      "lambda" => {
        let parameter = if self.arguments.is_empty() {
          Type::Unknown
        } else {
          let fields = self.arguments.iter().map(|(name, optional)| {
            (name.clone(), Field {
              optional: *optional,
              ..Field::of(Lazy::UNKNOWN)
            })
          });
          Type::attrs(fields, true)
        };
        Type::function(parameter, Type::Unknown)
      },
      kind => plain(kind),
    })
  }
}

fn plain(kind: &str) -> Type {
  match kind {
    "int" => Type::Int,
    "float" => Type::Float,
    "bool" => Type::Bool,
    "string" => Type::String,
    "path" => Type::Path,
    "null" => Type::Null,
    "list" => Type::List(Arc::new(Type::Unknown)),
    "set" => Type::any_attrs(),
    "lambda" => Type::function(Type::Unknown, Type::Unknown),
    _ => Type::Unknown,
  }
}

impl Query for ValueQuery {
  type Output = ValueDetail;

  const HEAVY: bool = false;
  const INTERACTIVE: bool = true;
  const KIND: &'static str = "value";

  fn identity(&self) -> String {
    format!("{:?} {}", self.source.place, self.path.join("."))
  }

  fn key_digest(&self) -> Digest {
    hash_key(&(Self::KIND, &self.source, &self.path))
  }

  fn evaluate(
    &self,
    backend: &NixCli,
    workspace: &Workspace,
    run: &Run,
  ) -> Result<Self::Output, EvalError> {
    let mut query = self.clone();
    let target = loader(workspace, &query.source.file);
    let eval = |query: &Self| {
      let expression = format!("({}) {{ target = {target}; }}", query.function("target"));
      backend.eval(&expression, &workspace.context, run)
    };
    match eval(&query) {
      Ok(value) => Self::decode(value),
      Err(EvalError::Evaluation(_)) if query.drop_text() => {
        match eval(&query) {
          Ok(value) => Self::decode(value),
          Err(EvalError::Evaluation(failure)) => Ok(Err(failure)),
          Err(error) => Err(error),
        }
      },
      Err(EvalError::Evaluation(failure)) => Ok(Err(failure)),
      Err(error) => Err(error),
    }
  }
}
