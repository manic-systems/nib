//! Backend identity computed without running Nix.
//!
//! The key tracks the canonical executable and top-level configuration
//! files by path, size and modification time. It hashes `NIX_CONFIG` because
//! the value may contain credentials. Changes confined to included files
//! do not invalidate the key.

use std::{
  ffi::OsString,
  fmt::Write as _,
  fs::Metadata,
  path::{Path, PathBuf},
  time::UNIX_EPOCH,
};

/// Default system configuration directory when `NIX_CONF_DIR` is empty or
/// unset.
pub const DEFAULT_CONF_DIR: &str = "/etc/nix";

/// Reads one environment variable.
pub type Environment<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// Lists possible top-level configuration files for CppNix and Lix.
///
/// Includes the system `nix.conf`. `NIX_USER_CONF_FILES` replaces user and
/// XDG defaults. Otherwise includes both implementations' user locations
/// when `NIX_CONFIG_HOME` overrides the CppNix location.
#[must_use]
pub fn config_files(env: Environment<'_>) -> Vec<PathBuf> {
  let mut files = vec![conf_dir(env).join("nix.conf")];
  if let Some(listed) = env("NIX_USER_CONF_FILES") {
    files.extend(std::env::split_paths(&listed));
    return files;
  }
  if let Some(home) = env("NIX_CONFIG_HOME") {
    files.push(PathBuf::from(home).join("nix.conf"));
  }
  if let Some(config_home) = xdg_dir(env, "XDG_CONFIG_HOME", ".config", |_| true) {
    files.push(config_home.join("nix/nix.conf"));
  }
  let config_dirs = env("XDG_CONFIG_DIRS").unwrap_or_else(|| OsString::from("/etc/xdg"));
  files.extend(
    std::env::split_paths(&config_dirs)
      .filter(|dir| !dir.as_os_str().is_empty())
      .map(|dir| dir.join("nix/nix.conf")),
  );
  files
}

/// Returns the key for the binary at `canonical` under `env`.
#[must_use]
pub fn cache_key(canonical: &Path, env: Environment<'_>) -> String {
  let mut key = format!("binary {}", stamp(canonical));
  let config = env("NIX_CONFIG").map_or_else(
    || String::from("unset"),
    |value| format!("{:016x}", fnv1a(value.as_encoded_bytes())),
  );
  let _ = write!(key, "\nNIX_CONFIG {config}");
  for file in config_files(env) {
    let _ = write!(key, "\nconfig {}", stamp(&file));
  }
  key
}

pub(crate) fn stamp(path: &Path) -> String {
  path.metadata().map_or_else(
    |_| format!("{} absent", path.display()),
    |metadata| format!("{} {}", path.display(), size_and_time(&metadata)),
  )
}

pub(crate) fn size_and_time(metadata: &Metadata) -> String {
  let modified = metadata
    .modified()
    .ok()
    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    .map_or(0, |since| since.as_nanos());
  format!("{} {modified}", metadata.len())
}

pub(crate) fn conf_dir(env: Environment<'_>) -> PathBuf {
  env("NIX_CONF_DIR")
    .filter(|value| !value.is_empty())
    .map_or_else(|| PathBuf::from(DEFAULT_CONF_DIR), PathBuf::from)
}

pub(crate) fn xdg_dir(
  env: Environment<'_>,
  variable: &str,
  fallback: &str,
  accept: fn(&Path) -> bool,
) -> Option<PathBuf> {
  let get = |name: &str| env(name).map(PathBuf::from).filter(|path| accept(path));
  get(variable).or_else(|| get("HOME").map(|home| home.join(fallback)))
}

pub(crate) fn non_empty(path: &Path) -> bool {
  !path.as_os_str().is_empty()
}

/// The 64-bit FNV-1a hash, chosen because its output never changes between
/// Rust releases, unlike the standard library's hashers.
pub use nib_analysis::types::source_hash as fnv1a;

#[cfg(test)]
mod tests {
  use std::fs;

  use super::*;
  use crate::testing::environment;

  #[test]
  fn lists_the_files_nix_reads() {
    let defaults = environment(&[("HOME", "/home/u")]);
    assert_eq!(config_files(&defaults), [
      PathBuf::from("/etc/nix/nix.conf"),
      PathBuf::from("/home/u/.config/nix/nix.conf"),
      PathBuf::from("/etc/xdg/nix/nix.conf"),
    ]);
    let xdg = environment(&[
      ("HOME", "/home/u"),
      ("NIX_CONF_DIR", "/conf"),
      ("NIX_CONFIG_HOME", "/nch"),
      ("XDG_CONFIG_HOME", "/xch"),
      ("XDG_CONFIG_DIRS", "/a:/b"),
    ]);
    assert_eq!(config_files(&xdg), [
      PathBuf::from("/conf/nix.conf"),
      PathBuf::from("/nch/nix.conf"),
      PathBuf::from("/xch/nix/nix.conf"),
      PathBuf::from("/a/nix/nix.conf"),
      PathBuf::from("/b/nix/nix.conf"),
    ]);
    let listed = environment(&[
      ("HOME", "/home/u"),
      ("NIX_USER_CONF_FILES", "/one.conf:/two.conf"),
    ]);
    assert_eq!(config_files(&listed), [
      PathBuf::from("/etc/nix/nix.conf"),
      PathBuf::from("/one.conf"),
      PathBuf::from("/two.conf"),
    ]);
  }

  #[test]
  fn config_change_changes_the_key() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let binary = dir.join("nix");
    let conf = dir.join("nix.conf");
    assert!(fs::write(&binary, "binary").is_ok());
    let files = conf.display().to_string();
    let env = environment(&[
      ("NIX_CONF_DIR", dir.to_str().unwrap_or_default()),
      ("NIX_USER_CONF_FILES", &files),
    ]);
    let absent = cache_key(&binary, &env);
    assert!(absent.contains("nix.conf absent"), "{absent}");
    assert_eq!(cache_key(&binary, &env), absent);
    assert!(fs::write(&conf, "experimental-features = flakes\n").is_ok());
    let present = cache_key(&binary, &env);
    assert_ne!(present, absent);
    assert!(fs::write(&conf, "experimental-features = flakes nix-command\n").is_ok());
    assert_ne!(cache_key(&binary, &env), present);
    let with_config = environment(&[
      ("NIX_CONF_DIR", dir.to_str().unwrap_or_default()),
      ("NIX_USER_CONF_FILES", &files),
      ("NIX_CONFIG", "access-tokens = github.com=secret"),
    ]);
    let key = cache_key(&binary, &with_config);
    assert_ne!(key, cache_key(&binary, &env));
    assert!(!key.contains("secret"));
  }
}
