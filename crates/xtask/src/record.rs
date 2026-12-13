//! Record raw evaluator output for the existing fixtures.

use std::{fs, path::Path, process::Command};

use nib_eval::{Builtins, Implementation, Kind, builtins};
use nib_test::Scratch;
use serde_json::json;

use super::{Result, stdout};

pub(super) fn run(bin: &Path, case: &str, out: &Path) -> Result {
  if case.is_empty()
    || !case
      .bytes()
      .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    || case.starts_with('.')
  {
    return Err("expected a fixture name such as cppnix-2.36".into());
  }

  let bin = bin.canonicalize()?;
  let nix = bin.join("nix");
  let instantiate = bin.join("nix-instantiate");

  let version = stdout(Command::new(&nix).arg("--version"))?;
  let (family, pipe) = match Implementation::parse(&version).map(|i| i.kind) {
    Some(Kind::Lix) => ("lix", "pipe-operator"),
    Some(Kind::CppNix) => ("cppnix", "pipe-operators"),
    _ => return Err("expected Nix or Lix".into()),
  };

  let dump = stdout(Command::new(&nix).arg("__dump-language"))?;
  let documented = builtins::parse_dump(&dump)?;
  let features = Builtins::experimental_features(&documented);
  let eval = |expr: &str| -> Result<String> {
    let mut cmd = Command::new(&instantiate);
    cmd.args(["--store", "dummy://"]);
    if !features.is_empty() {
      cmd.args(["--extra-experimental-features", &features.join(" ")]);
    }
    stdout(cmd.args(["--eval", "--strict", "--json", "--expr", expr]))
  };

  let names = eval("builtins.attrNames builtins")?;
  let all = builtins::merge(documented, builtins::parse_attr_names(&names)?);
  let names_for_probe = all.into_iter().map(|b| b.name).collect::<Vec<_>>();
  let globals = eval(&builtins::globals_probe(&builtins::globals_candidates(
    &names_for_probe,
  )))?;

  let dir = out.join(case);
  fs::create_dir_all(&dir)?;
  for (file, contents) in [
    ("version.txt", version),
    ("dump-language.json", dump),
    ("attr-names.json", names),
    ("globals-probe.json", globals),
  ] {
    fs::write(dir.join(file), contents)?;
  }

  let probes = out.join("pipe-probe");
  fs::create_dir_all(&probes)?;
  for (mode, flags) in [
    ("enabled", format!("nix-command {pipe}")),
    ("disabled", "nix-command".into()),
  ] {
    let result = Command::new(&instantiate)
      .args([
        "--store",
        "dummy://",
        "--option",
        "experimental-features",
        &flags,
        "--eval",
        "--expr",
        builtins::PIPE_PROBE,
      ])
      .output()?;

    if result.status.success() != (mode == "enabled") {
      return Err(
        format!(
          "unexpected {mode} pipe probe: {}",
          String::from_utf8_lossy(&result.stderr)
        )
        .into(),
      );
    }

    let value = json!({
      "exit_code": result.status.code(),
      "stdout": String::from_utf8(result.stdout)?,
      "stderr": String::from_utf8(result.stderr)?,
    });
    fs::write(
      probes.join(format!("{case}-{mode}.json")),
      serde_json::to_vec_pretty(&value)?,
    )?;
  }

  let fixtures = super::crates()
    .join("nib-eval/tests/fixtures")
    .canonicalize()?;
  let cases = fixtures.join("failures/cases");
  let errors = out.join("failures").join(case);
  fs::create_dir_all(&errors)?;
  fs::create_dir_all(out.join("hash"))?;

  for (format, flags) in [
    ("text", &[][..]),
    ("records", &["--log-format", "internal-json"][..]),
  ] {
    for file in fs::read_dir(&cases)? {
      let path = file?.path();
      if path.extension().is_none_or(|s| s != "nix") {
        continue;
      }

      let result = Command::new(&instantiate)
        .args(flags)
        .args([
          "--readonly-mode",
          "--option",
          "allow-import-from-derivation",
          "false",
          "--show-trace",
          "--eval",
          "--strict",
          "--json",
        ])
        .arg(&path)
        .output()?;

      if result.status.success() || result.stderr.is_empty() {
        return Err(format!("expected an error from {}", path.display()).into());
      }

      let text = String::from_utf8(result.stderr)?
        .replace(cases.to_str().ok_or("invalid fixture path")?, "/fixture");
      fs::write(
        errors
          .join(path.file_name().ok_or("invalid case")?)
          .with_extension(format),
        text,
      )?;
    }

    let scratch = Scratch::new();
    let expr = r#"derivation { name = "source"; system = "builtin"; builder = "builtin:fetchurl"; url = "file://${./source.txt}"; outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = ""; }"#;
    let result = Command::new(bin.join("nix-build"))
      .args(flags)
      .current_dir(fixtures.join("hash"))
      .env(
        "NIX_CONFIG",
        format!("build-dir = {}", scratch.path().display()),
      )
      .args(["--no-out-link", "--store"])
      .arg(scratch.path().join("store"))
      .args(["--option", "builders", "", "-E", expr])
      .output()?;

    let stderr = String::from_utf8(result.stderr)?
      .replace(fixtures.to_str().ok_or("invalid fixture path")?, "/fixture");
    if !stderr.contains("hash mismatch") {
      return Err(stderr.into());
    }
    fs::write(out.join("hash").join(format!("{case}.{format}")), stderr)?;
  }

  let scratch = Scratch::new();
  scratch.copy_from(&fixtures.join("inputs/_path-template"))?;
  stdout(Command::new(nix).current_dir(scratch.path()).args([
    "--extra-experimental-features",
    "nix-command flakes",
    "flake",
    "lock",
    "--option",
    "substitute",
    "false",
  ]))?;

  let path = out.join(format!("inputs/flake-path-{family}"));
  nib_test::copy_tree(scratch.path(), &path)?;
  Ok(())
}
