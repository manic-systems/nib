//! Generates the JSON schema of `nib.toml` from the configuration types.

use std::{fs, path::Path};

use nib_config::Config;
use serde_json::Value;

use crate::Result;

/// The schema of `nib.toml`, relative to the repository root.
const SCHEMA: &str = "nib.schema.json";

pub(crate) fn run(root: &Path, check: bool) -> Result {
  let schema = pretty(&Config::schema())?;
  let path = root.join(SCHEMA);
  if fs::read_to_string(&path).ok().as_deref() == Some(schema.as_str()) {
    return Ok(());
  }
  if check {
    return Err(format!("out of date: {SCHEMA}. Run `cargo xtask schema`").into());
  }
  println!("Updating: {SCHEMA}");
  fs::write(&path, schema)?;
  Ok(())
}

fn pretty(value: &Value) -> Result<String> {
  Ok(serde_json::to_string_pretty(value)? + "\n")
}
