//! Generates the JSON schema of `nib.toml` from the configuration types.

use std::{fs, path::Path};

use nib_config::Config;
use nib_lint::Category;
use schemars::{
  Schema,
  generate::SchemaSettings,
  transform::{RecursiveTransform, Transform},
};
use serde_json::{Value, json};

use crate::Result;

/// The schema of `nib.toml`, relative to the repository root.
const SCHEMA: &str = "nib.schema.json";

pub(crate) fn run(root: &Path, check: bool) -> Result {
  let schema = serde_json::to_string_pretty(&config_schema())? + "\n";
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

/// Generates a draft 2020-12 schema with `$defs`, unwrapped doc-comment
/// descriptions, valid lint selectors and without JSON `null`s (since TOML
/// has no `null` value).
fn config_schema() -> Value {
  let mut schema = SchemaSettings::draft2020_12()
    .into_generator()
    .into_root_schema_for::<Config>();
  RecursiveTransform(clean_schema).transform(&mut schema);
  let mut value = schema.to_value();
  add_lint_selectors(&mut value);
  value
}

fn add_lint_selectors(root: &mut Value) {
  let selector_ref = json!({ "$ref": "#/$defs/LintSelector" });
  for pointer in [
    "/$defs/LintSection/properties/select/items",
    "/$defs/LintSection/properties/ignore/items",
    "/$defs/LintOverride/properties/select/items",
    "/$defs/LintOverride/properties/ignore/items",
  ] {
    if let Some(items) = root.pointer_mut(pointer) {
      *items = selector_ref.clone();
    }
  }
  if let Some(defs) = root.get_mut("$defs").and_then(Value::as_object_mut) {
    defs.insert("LintSelector".to_owned(), lint_selector_schema());
  }
}

fn lint_selector_schema() -> Value {
  let values = std::iter::once("all")
    .chain(Category::ALL.into_iter().map(Category::name))
    .chain(nib_lint::rules().into_iter().map(|rule| rule.name))
    .collect::<Vec<_>>();
  json!({
    "description": "A rule name, category or `\"all\"`.",
    "type": "string",
    "enum": values,
  })
}

fn clean_schema(schema: &mut Schema) {
  let Some(object) = schema.as_object_mut() else {
    return;
  };
  if let Some(description) = object.get("description").and_then(Value::as_str) {
    let unwrapped = unwrap_prose(description);
    object.insert("description".to_owned(), Value::String(unwrapped));
  }
  if object.get("default").is_some_and(Value::is_null) {
    object.remove("default");
  }
  if let Some(Value::Array(types)) = object.get_mut("type") {
    types.retain(|kind| kind.as_str() != Some("null"));
    if types.len() == 1
      && let Some(single) = types.pop()
    {
      object.insert("type".to_owned(), single);
    }
  }
  let unwrapped = object
    .get_mut("anyOf")
    .and_then(Value::as_array_mut)
    .and_then(|arms| {
      arms.retain(|arm| {
        !arm.as_object().is_some_and(|map| {
          map.len() == 1 && map.get("type").and_then(Value::as_str) == Some("null")
        })
      });
      (arms.len() == 1).then(|| arms.pop()).flatten()
    });
  if let Some(Value::Object(arm)) = unwrapped {
    object.remove("anyOf");
    object.extend(arm);
  }
}

fn unwrap_prose(text: &str) -> String {
  text
    .split("\n\n")
    .map(|paragraph| {
      paragraph
        .split('\n')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
    })
    .collect::<Vec<_>>()
    .join("\n\n")
}
