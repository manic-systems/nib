//! Package queries against the configuration's `pkgs`, including overlays.
//!
//! Listing names leaves package values lazy. Alias detection is limited
//! to the top level.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::run;
use crate::{EvalError, EvalFailure, NixCli, Position, Run, target::Target, workspace::Workspace};

/// The package names query.
pub const PACKAGES_NIX: &str = include_str!("../nix/packages.nix");

/// The package detail query.
pub const PACKAGE_NIX: &str = include_str!("../nix/package.nix");

pub const VERSIONS_NIX: &str = include_str!("../nix/versions.nix");

/// One attribute of a package set.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageName {
  pub name:     String,
  /// Whether it is an alias, or `None` when that is not known cheaply.
  pub alias:    Option<bool>,
  /// The package a direct alias refers to.
  pub alias_of: Option<String>,
}

/// The attributes of a package set.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageNames {
  /// Its attributes, sorted.
  pub names: Vec<PackageName>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawNames {
  alias_file: Option<PathBuf>,
  names:      Vec<String>,
  aliases:    Option<Vec<String>>,
}

/// Lists top-level package attributes without forcing their values.
///
/// # Errors
///
/// Fails if the set cannot be evaluated or the result cannot be decoded.
pub fn package_names(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  run_with: &Run,
) -> Result<PackageNames, EvalError> {
  let raw = run::<RawNames>(backend, workspace, target, PACKAGES_NIX, &(), run_with)?;
  // attrNames returns both lists in lexical order.
  let alias = |name: &String| {
    raw
      .aliases
      .as_ref()
      .map(|names| names.binary_search(name).is_ok())
  };
  let mut redirects = raw
    .alias_file
    .as_deref()
    .map(nib_analysis::packages::aliases)
    .unwrap_or_default();
  // Both names must exist. Leave alias chains and cycles alone.
  redirects
    .retain(|_, target| raw.names.binary_search(target).is_ok() && alias(target) == Some(false));
  let names = raw
    .names
    .into_iter()
    .map(|name| {
      let alias = alias(&name);
      PackageName {
        alias,
        alias_of: if alias == Some(true) {
          redirects.remove(&name)
        } else {
          None
        },
        name,
      }
    })
    .collect::<Vec<_>>();
  Ok(PackageNames { names })
}

/// What evaluating one package showed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageDetail {
  /// The attribute path inside `pkgs`.
  pub path:  Vec<String>,
  /// The package, or why it does not evaluate, such as the message of an
  /// alias for a removed package.
  pub value: Result<PackageInfo, EvalFailure>,
}

/// Package metadata with unavailable or malformed fields omitted.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PackageInfo {
  /// `name`.
  pub name:                  Option<String>,
  /// `version`.
  pub version:               Option<String>,
  /// `meta.description`.
  pub description:           Option<String>,
  /// `meta.position`: where the package's definition is, usually its
  /// `mkDerivation` call.
  pub position:              Option<Position>,
  /// Where the attribute is defined in its package set, from
  /// `builtins.unsafeGetAttrPos`.
  pub attribute_position:    Option<Position>,
  /// `meta.broken`.
  pub broken:                bool,
  /// `meta.insecure`.
  pub insecure:              bool,
  /// `meta.knownVulnerabilities`.
  pub known_vulnerabilities: Vec<String>,
  /// `meta.unfree`.
  pub unfree:                bool,
  /// `meta.available`: whether it evaluates on this platform with this
  /// configuration, when nixpkgs says.
  pub available:             Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawPackage {
  name:                  Option<Value>,
  version:               Option<Value>,
  description:           Option<Value>,
  position:              Option<Value>,
  attribute_position:    Option<Value>,
  broken:                Option<Value>,
  insecure:              Option<Value>,
  known_vulnerabilities: Option<Vec<Value>>,
  unfree:                Option<Value>,
  available:             Option<Value>,
}

/// Reads a package under `pkgs`, recording evaluation errors in
/// [`PackageDetail::value`].
///
/// # Errors
///
/// Fails for an empty path, process failure, timeout, cancellation or
/// malformed query output.
pub fn package_detail(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  path: &[String],
  run_with: &Run,
) -> Result<PackageDetail, EvalError> {
  if path.is_empty() {
    return Err(EvalError::Evaluation(EvalFailure::message(
      "no package named",
    )));
  }
  let value = match run::<RawPackage>(
    backend,
    workspace,
    target,
    PACKAGE_NIX,
    &json!({ "path": path }),
    run_with,
  ) {
    Ok(raw) => Ok(info(raw)),
    Err(EvalError::Evaluation(failure)) => Err(failure),
    Err(error) => return Err(error),
  };
  Ok(PackageDetail {
    path: path.to_vec(),
    value,
  })
}

/// # Errors
///
/// Fails on process failure, timeout, cancellation or malformed output.
pub fn package_version(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  path: &[String],
  run_with: &Run,
) -> Result<Option<String>, EvalError> {
  let versions = package_versions(backend, workspace, target, &[path], run_with)?;
  Ok(versions.into_iter().next().flatten())
}

/// Paths that fail or name non-derivations return `None`.
///
/// # Errors
///
/// Fails on process failure, timeout, cancellation or malformed output.
pub fn package_versions(
  backend: &NixCli,
  workspace: &Workspace,
  target: &Target,
  paths: &[&[String]],
  run_with: &Run,
) -> Result<Vec<Option<String>>, EvalError> {
  run(
    backend,
    workspace,
    target,
    VERSIONS_NIX,
    &json!({ "paths": paths }),
    run_with,
  )
}

// Nixpkgs does not enforce the types of all metadata fields.
fn info(raw: RawPackage) -> PackageInfo {
  let text = |value: Option<Value>| value.and_then(|value| value.as_str().map(str::to_owned));
  let flag = |value: Option<Value>| value.and_then(|value| value.as_bool());
  let texts = |values: Option<Vec<Value>>| {
    values
      .unwrap_or_default()
      .into_iter()
      .filter_map(|value| value.as_str().map(str::to_owned))
      .collect::<Vec<_>>()
  };
  PackageInfo {
    name:                  text(raw.name),
    version:               text(raw.version),
    description:           text(raw.description),
    position:              text(raw.position).as_deref().and_then(meta_position),
    attribute_position:    raw.attribute_position.as_ref().and_then(attribute_position),
    broken:                flag(raw.broken).unwrap_or(false),
    insecure:              flag(raw.insecure).unwrap_or(false),
    known_vulnerabilities: texts(raw.known_vulnerabilities),
    unfree:                flag(raw.unfree).unwrap_or(false),
    available:             flag(raw.available),
  }
}

fn meta_position(text: &str) -> Option<Position> {
  let (file, line) = text.rsplit_once(':')?;
  Some(Position {
    file:   PathBuf::from(file),
    line:   line.parse().ok()?,
    column: 1,
  })
}

fn attribute_position(value: &Value) -> Option<Position> {
  Some(Position {
    file:   PathBuf::from(value.get("file")?.as_str()?),
    line:   u32::try_from(value.get("line")?.as_u64()?).ok()?,
    column: u32::try_from(value.get("column")?.as_u64()?).ok()?,
  })
}
