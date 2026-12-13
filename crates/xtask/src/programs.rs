//! Index packages and commands for prefix lookup in both directions.

use std::{collections::BTreeSet, fs, path::Path, process::Command};

use super::{Result, stdout};

pub(super) fn run(root: &Path, data: &Path) -> Result {
  let rows = stdout(
    Command::new("sqlite3")
      .args(["-readonly", "-tabs"])
      .arg(root.join("programs.sqlite"))
      .arg(
        "SELECT DISTINCT package, name FROM Programs WHERE system IN ('x86_64-linux', \
         'aarch64-linux')",
      ),
  )?;

  let mut keys = BTreeSet::new();
  for line in rows.lines() {
    let Some((package, command)) = line.split_once('\t') else {
      return Err("expected package and command".into());
    };

    if !command.starts_with(['-', '.'])
      && !command.is_empty()
      && command
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
    {
      keys.insert(format!("p{package}\t{command}"));
      if nib_analysis::syntax::is_identifier(package) {
        keys.insert(format!("c{command}\t{package}"));
      }
    }
  }

  if keys.is_empty() {
    return Err("empty programs database".into());
  }

  let mut builder = fst::SetBuilder::memory();
  builder.extend_iter(keys)?;

  let common = fs::read_to_string(root.join("pkgs/stdenv/generic/common-path.nix"))?;
  let names = nib_lint::hooks::common_path(&nib_analysis::Parsed::new(common.into(), true));
  if names.is_empty() {
    return Err("empty stdenv path".into());
  }

  for action in ["builtin", "keyword"] {
    let words = stdout(Command::new("bash").args([
      "--noprofile",
      "--norc",
      "-c",
      &format!("compgen -A {action}"),
    ]))?;

    let mut words = words.lines().collect::<Vec<_>>();
    words.sort_unstable();
    fs::write(data.join(format!("{action}s.txt")), words.join("\n"))?;
  }

  fs::write(data.join("stdenv.txt"), names.join("\n"))?;
  fs::write(data.join("programs.fst"), builder.into_inner()?)?;
  Ok(())
}
