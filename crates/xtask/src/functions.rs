//! Offline index of public builder signatures.

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use serde_json::Value;

use super::{Result, stdout};

pub(super) fn run(root: &Path, parts: Option<&Path>, data: &Path) -> Result {
  let root = root.canonicalize()?;
  let parts = parts.map(Path::canonicalize).transpose()?;

  let eval = |expr: &str| -> Result<String> {
    stdout(
      Command::new("iets")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
        .env("NIB_ROOT", &root)
        .env(
          "NIB_PARTS",
          parts.as_deref().unwrap_or_else(|| Path::new("")),
        )
        .args([
          "eval",
          "--impure",
          "--readonly-mode",
          "--option",
          "allow-import-from-derivation",
          "false",
          "--strict",
          "--json",
          "--expr",
          expr,
        ]),
    )
  };

  let entries: Vec<Value> = serde_json::from_str(&eval("import ./package-functions.nix")?)?;
  let mut rows = Vec::new();
  for entry in entries {
    let path = serde_json::from_value::<Vec<String>>(entry["path"].clone())?.join(".");
    let kind = entry["kind"].as_str().ok_or("missing helper kind")?;

    let mut files = BTreeMap::<_, Vec<_>>::new();
    let mut extra = Vec::new();
    if let Some(fields) = entry["fields"].as_object() {
      for (key, field) in fields {
        if let Some(file) = field["position"]["file"].as_str()
          && let Ok(file) = Path::new(file).strip_prefix(&root)
          && file.starts_with("pkgs")
        {
          files.entry(file).or_default().push(key.as_str());
        } else if field["position"].is_null() && field["optional"] == true {
          extra.push(format!("?{key}"));
        }
      }
    }

    if files.is_empty() && kind.starts_with("fetch") {
      rows.push(format!("{path}\t{kind}\t-\t-"));
    }

    for (file, mut keys) in files {
      keys.sort_unstable();
      keys.extend(extra.iter().map(String::as_str));
      rows.push(format!(
        "{path}\t{kind}\t{}\t{}",
        file.display(),
        keys.join(" ")
      ));
    }
  }

  if rows.is_empty() {
    return Err("no public parameter patterns found".into());
  }

  // The unpatterned fnOrAttrs delegates directly to stdenv.
  let dotnet = root.join("pkgs/build-support/dotnet/build-dotnet-module/default.nix");
  if !rows
    .iter()
    .any(|row| row.starts_with("buildDotnetModule\t"))
    && fs::read_to_string(dotnet).is_ok_and(|s| s.contains("fnOrAttrs:\nstdenvNoCC.mkDerivation ("))
  {
    rows.push("buildDotnetModule\textend\t-\t-".into());
  }

  rows.sort_unstable();

  if parts.is_some() {
    let expr = r#"import ./module-arguments.nix { nixpkgs = builtins.getEnv "NIB_ROOT"; flakeParts = builtins.getEnv "NIB_PARTS"; }"#;
    let sets: BTreeMap<String, Vec<String>> = serde_json::from_str(&eval(expr)?)?;

    let mut table = String::new();
    for (name, mut names) in sets {
      use std::fmt::Write as _;
      names.sort_unstable();
      writeln!(table, "{name}\t{}", names.join(" "))?;
    }

    fs::write(data.join("module-arguments.tsv"), table)?;
  }

  fs::write(data.join("package-functions.tsv"), rows.join("\n") + "\n")?;
  Ok(())
}
