//! Generates the JSON schema of `nib.toml` and the VS Code settings from
//! the configuration types.

use std::{fs, path::Path};

use nib_config::{Config, EditorSettings};
use serde_json::{Map, Value, json};

use crate::Result;

/// The schema of `nib.toml`, relative to the repository root.
const SCHEMA: &str = "nib.schema.json";
/// The VS Code extension manifest, relative to the repository root.
const MANIFEST: &str = "editors/vscode/package.json";
/// The section editor settings live under.
const SECTION: &str = "nib";

pub(crate) fn run(root: &Path, check: bool) -> Result {
  let mut stale = Vec::new();

  let schema = pretty(&Config::schema())?;
  let schema_path = root.join(SCHEMA);
  if fs::read_to_string(&schema_path).ok().as_deref() != Some(schema.as_str()) {
    if check {
      stale.push(SCHEMA);
    } else {
      println!("Updating: {SCHEMA}");
      fs::write(&schema_path, schema)?;
    }
  }

  let manifest_path = root.join(MANIFEST);
  let mut manifest = serde_json::from_str::<Value>(&fs::read_to_string(&manifest_path)?)?;
  let properties = manifest
    .pointer_mut("/contributes/configuration/properties")
    .and_then(Value::as_object_mut)
    .ok_or("package.json has no contributes.configuration.properties")?;
  let mut expected = properties
    .iter()
    .filter(|(key, _)| is_extension_property(key))
    .map(|(key, value)| (key.clone(), value.clone()))
    .collect::<Map<_, _>>();
  expected.extend(vscode_properties(&EditorSettings::schema())?);
  if *properties != expected {
    if check {
      stale.push(MANIFEST);
    } else {
      *properties = expected;
      println!("Updating: {MANIFEST}");
      fs::write(&manifest_path, pretty(&manifest)?)?;
    }
  }

  if stale.is_empty() {
    Ok(())
  } else {
    Err(
      format!(
        "out of date: {}. Run `cargo xtask schema`",
        stale.join(", ")
      )
      .into(),
    )
  }
}

/// Extension-owned settings that are not generated from [`EditorSettings`].
fn is_extension_property(key: &str) -> bool {
  let Some(rest) = key.strip_prefix(&format!("{SECTION}.")) else {
    return true;
  };
  rest.starts_with("server.") || rest.starts_with("trace.")
}

fn pretty(value: &Value) -> Result<String> {
  Ok(serde_json::to_string_pretty(value)? + "\n")
}

/// Turns the editor settings schema into VS Code settings named
/// `nib.<key>`, with Markdown descriptions throughout.
fn vscode_properties(schema: &Value) -> Result<Map<String, Value>> {
  let properties = schema
    .get("properties")
    .and_then(Value::as_object)
    .ok_or("editor settings schema has no properties")?;
  let mut out = Map::with_capacity(properties.len());
  for (key, property) in properties {
    let mut property = property
      .as_object()
      .cloned()
      .ok_or_else(|| format!("schema property `{key}` is not an object"))?;
    rewrite_vscode(&mut property);
    property.insert("scope".to_owned(), json!("window"));
    out.insert(format!("{SECTION}.{key}"), Value::Object(property));
  }
  Ok(out)
}

/// Recursively converts JSON Schema `description` keywords to VS Code's
/// `markdownDescription` and rewrites `oneOf` `const` enums into `enum`
/// plus `markdownEnumDescriptions`.
fn rewrite_vscode(object: &mut Map<String, Value>) {
  if let Some(description) = object.remove("description") {
    object.insert("markdownDescription".to_owned(), description);
  }
  if let Some(variants) = object.get("oneOf").and_then(Value::as_array)
    && let Some(values) = variants
      .iter()
      .map(|variant| variant.get("const").cloned())
      .collect::<Option<Vec<_>>>()
  {
    let descriptions = variants
      .iter()
      .map(|variant| variant.get("description").cloned())
      .collect::<Option<Vec<_>>>();
    let all_strings = values.iter().all(Value::is_string);
    object.remove("oneOf");
    if all_strings {
      object.insert("type".to_owned(), json!("string"));
    }
    object.insert("enum".to_owned(), Value::Array(values));
    if let Some(descriptions) = descriptions {
      object.insert(
        "markdownEnumDescriptions".to_owned(),
        Value::Array(descriptions),
      );
    }
  }
  if let Some(Value::Object(properties)) = object.get_mut("properties") {
    for value in properties.values_mut() {
      if let Value::Object(sub) = value {
        rewrite_vscode(sub);
      }
    }
  }
  for key in ["anyOf", "oneOf", "allOf"] {
    if let Some(Value::Array(arms)) = object.get_mut(key) {
      for arm in arms {
        if let Value::Object(sub) = arm {
          rewrite_vscode(sub);
        }
      }
    }
  }
  if let Some(Value::Object(items)) = object.get_mut("items") {
    rewrite_vscode(items);
  }
}
