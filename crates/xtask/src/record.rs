//! Record evaluator builtin metadata for the offline fixtures.

use std::{fs, path::Path, process::Command};

use nib_eval::{Builtins, Implementation, Kind, builtins};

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
  if !matches!(
    Implementation::parse(&version).map(|i| i.kind),
    Some(Kind::CppNix | Kind::Lix)
  ) {
    return Err("expected Nix or Lix".into());
  }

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
  Ok(())
}
