//! Offline discovery from tack declarations and locked locations.

use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;
use toml::Table;

use super::{FixedPin, InputSource, Location, Planned, Read, Reason, hashed};
use crate::key::{Environment, fnv1a};

const PIN_FILE: &str = "pins.toml";
const LOCK_FILE: &str = "pins.lock.json";

/// Files watched for changes to pinned inputs.
pub const FILES: &[&str] = &[PIN_FILE, LOCK_FILE];

/// Reads tack pins, returning `None` when the declarations file is absent.
///
/// An invalid project adds a warning and yields no planned inputs.
pub fn read(
  root: &Path,
  store_dir: &str,
  env: Environment<'_>,
  warnings: &mut Vec<String>,
) -> Option<Read> {
  let dir = env("TACK_DIR")
    .map(PathBuf::from)
    .filter(|dir| dir.is_absolute())
    .unwrap_or_else(|| {
      if root.join(PIN_FILE).exists() || root.join("inputs.nix").exists() {
        root.to_owned()
      } else {
        root.join(".tack")
      }
    });
  let path = dir.join(PIN_FILE);
  if !path.is_file() {
    return None;
  }
  let pins = fs::read(&path);
  let lock = match fs::read(dir.join(LOCK_FILE)) {
    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(b"{}".to_vec()),
    result => result,
  };
  let content = format!(
    "tack {:016x} {:016x}",
    fnv1a(pins.as_deref().unwrap_or_default()),
    fnv1a(lock.as_deref().unwrap_or_default())
  );
  let result = pins
    .and_then(|pins| lock.map(|lock| (pins, lock)))
    .map_err(|e| e.to_string())
    .and_then(|(pins, lock)| plan(&dir, store_dir, &pins, &lock));
  let (planned, fixed) = result.unwrap_or_else(|error| {
    warnings.push(format!(
      "could not read the tack pins in {}: {error}",
      dir.display()
    ));
    (Vec::new(), Vec::new())
  });
  Some(Read {
    source: InputSource::Tack,
    dir,
    planned,
    fixed,
    content,
  })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Pins {
  tack:       Table,
  groups:     Table,
  inputs:     Table,
  all_follow: Table,
}

struct Pin<'a> {
  flake:    bool,
  patched:  bool,
  build:    bool,
  subdir:   &'a str,
  follows:  Option<&'a Table>,
  excluded: &'a [toml::Value],
}

// Only flake-side rules with a known top-level target can supply
// arguments to an input's outputs function.
fn flake_name(name: &str) -> Option<&str> {
  (!name.starts_with("tack:")).then(|| name.strip_prefix("flake:").unwrap_or(name))
}

impl Pin<'_> {
  fn inputs(&self, global: &BTreeMap<&str, &str>) -> BTreeMap<String, Option<Vec<String>>> {
    if !self.flake {
      return BTreeMap::new();
    }
    let excluded = |name: &str| {
      self
        .excluded
        .iter()
        .filter_map(toml::Value::as_str)
        .filter_map(flake_name)
        .any(|key| key == "*" || key == name)
    };
    let local = self
      .follows
      .into_iter()
      .flatten()
      .filter_map(|(key, value)| Some((flake_name(key)?, value.as_str()?)));
    global
      .iter()
      .map(|(&k, &v)| (k, v))
      .filter(|(k, _)| !excluded(k))
      .chain(local)
      .map(|(key, target)| {
        (
          key.to_owned(),
          (!target.contains('/')).then(|| vec![target.to_owned()]),
        )
      })
      .collect()
  }
}

impl Pins {
  fn settings<'a>(&'a self, entry: &'a Table, group: &str) -> Pin<'a> {
    let group = entry
      .get("group")
      .and_then(toml::Value::as_str)
      .unwrap_or(group);
    // Defaults cascade from the outer group inwards. Patches accumulate.
    let mut layers = Vec::new();
    for end in group
      .match_indices('/')
      .map(|(i, _)| i)
      .chain([group.len()])
    {
      let path = &group[..end];
      let nested = || {
        path
          .split('/')
          .try_fold(&self.groups, |table, key| table.get(key)?.as_table())
      };
      if let Some(values) = self
        .groups
        .get(path)
        .and_then(toml::Value::as_table)
        .or_else(nested)
      {
        layers.push(values);
      }
    }
    layers.push(entry);
    let get = |key: &str| layers.iter().rev().find_map(|layer| layer.get(key));
    let default = |key: &str| self.tack.get(key)?.as_str();
    let kind = get("type")
      .and_then(toml::Value::as_str)
      .or_else(|| {
        get("flake")?
          .as_bool()
          .map(|v| if v { "flake" } else { "fetch" })
      })
      .or_else(|| default("type"))
      .unwrap_or("flake");
    Pin {
      flake:    kind == "flake",
      build:    kind == "fetch"
        && get("fetch_mode")
          .and_then(toml::Value::as_str)
          .or_else(|| default("fetch_mode"))
          == Some("build"),
      patched:  layers.iter().any(|t| {
        t.get("patches")
          .and_then(toml::Value::as_array)
          .is_some_and(|p| !p.is_empty())
      }),
      subdir:   get("dir").and_then(toml::Value::as_str).unwrap_or_default(),
      follows:  get("follows").and_then(toml::Value::as_table),
      excluded: get("exclude_follow")
        .and_then(toml::Value::as_array)
        .map_or(&[], Vec::as_slice),
    }
  }

  fn declarations(&self) -> Result<BTreeMap<&str, Declaration<'_>>, String> {
    let mut declared = BTreeMap::new();
    let mut pending = vec![(String::new(), &self.inputs)];
    while let Some((group, entries)) = pending.pop() {
      for (name, entry) in entries {
        let pin = entry
          .as_table()
          .ok_or_else(|| format!("invalid pin {name}"))?;
        let declaration = if let Some(target) = pin.get("follows").and_then(toml::Value::as_str) {
          Declaration::Follows(target)
        } else if pin.get("url").and_then(toml::Value::as_str).is_some() {
          Declaration::Pin(self.settings(pin, &group))
        } else if !pin.is_empty() && pin.values().all(toml::Value::is_table) {
          pending.push((
            if group.is_empty() {
              name.clone()
            } else {
              format!("{group}/{name}")
            },
            pin,
          ));
          continue;
        } else {
          return Err(format!("missing URL for {name}"));
        };
        if declared.insert(name.as_str(), declaration).is_some() {
          return Err(format!("duplicate input {name}"));
        }
      }
    }
    Ok(declared)
  }
}

enum Declaration<'a> {
  Pin(Pin<'a>),
  Follows(&'a str),
}

// Resolve top-level follows against the declarations before locating trees.
fn plan(
  dir: &Path,
  store: &str,
  pins: &[u8],
  lock: &[u8],
) -> Result<(Vec<Planned>, Vec<FixedPin>), String> {
  let pins: Pins = toml::from_slice(pins).map_err(|e| e.to_string())?;
  let lock: BTreeMap<String, Value> = serde_json::from_slice(lock).map_err(|e| e.to_string())?;
  let mut declared = pins.declarations()?;
  let mut global = BTreeMap::new();
  for (key, rule) in &pins.all_follow {
    let target = rule.as_str().unwrap_or(key);
    // `target = ["alias"]` covers the target's own name too.
    for name in std::iter::once(key.as_str())
      .chain(
        rule
          .as_array()
          .into_iter()
          .flatten()
          .filter_map(toml::Value::as_str),
      )
      .filter_map(flake_name)
    {
      global.entry(name).or_insert(target);
    }
    if lock.contains_key(target) {
      declared.entry(target).or_insert(Declaration::Pin(Pin {
        flake:    true,
        patched:  false,
        build:    false,
        subdir:   "",
        follows:  None,
        excluded: &[],
      }));
    }
  }
  // Locate concrete pins before aliases so fixed tarballs are computed once.
  let mut fixed = Vec::new();
  let mut locations = BTreeMap::new();
  for (&name, declaration) in &declared {
    if let Declaration::Pin(pin) = declaration {
      let location = locate(dir, store, name, lock.get(name), pin, &mut fixed);
      locations.insert(name, (location.join(pin.subdir), pin.flake));
    }
  }
  let mut planned = Vec::new();
  for &name in declared.keys() {
    let mut target = name;
    for _ in 0..declared.len() {
      match declared.get(target) {
        Some(Declaration::Follows(next)) => target = next,
        _ => break,
      }
    }
    let (location, flake) = if let Some(value) = locations.get(target) {
      value.clone()
    } else if target.contains('/') {
      (
        Location::Unavailable(Reason::Nested {
          target: target.to_owned(),
        }),
        true,
      )
    } else {
      return Err(format!("unknown or cyclic follows for {name}"));
    };
    let inputs = match declared.get(target) {
      Some(Declaration::Pin(pin)) => pin.inputs(&global),
      _ => BTreeMap::new(),
    };
    planned.push(Planned {
      path: vec![name.to_owned()],
      location,
      flake,
      inputs,
    });
  }
  Ok((planned, fixed))
}

fn locate(
  dir: &Path,
  store: &str,
  name: &str,
  node: Option<&Value>,
  pin: &Pin<'_>,
  fixed: &mut Vec<FixedPin>,
) -> Location {
  let Some(node) = node else {
    return Location::Unavailable(Reason::NoLockEntry);
  };
  let unlocked = Location::Unavailable(Reason::Unlocked);
  if node["type"] == "fixed" {
    if node["unpack"] != "tarball" {
      return Location::Unavailable(Reason::File);
    }
    let (Some(url), Some(hash)) = (node["url"].as_str(), node["sha256"].as_str()) else {
      return unlocked;
    };
    fixed.push(FixedPin {
      name:   name.to_owned(),
      url:    url.to_owned(),
      sha256: hash.to_owned(),
    });
    return Location::Derived {
      pin: name.to_owned(),
    };
  }
  if pin.patched {
    let Some(path) = node["patched"]["path"]
      .as_str()
      .and_then(|p| Path::new(p).file_name())
    else {
      return unlocked;
    };
    return Location::Store {
      root:   Path::new(store).join(path),
      subdir: String::new(),
    };
  }
  if pin.build
    && let Some(hash) = node["archive"]["outHash"].as_str()
  {
    return hashed(store, hash, "source").join("source");
  }
  if node["type"] == "path" {
    return node["path"]
      .as_str()
      .map_or(unlocked, |path| Location::Local(dir.join(path)));
  }
  node["narHash"]
    .as_str()
    .map_or(unlocked, |hash| hashed(store, hash, "source"))
}
