use std::{
  fs,
  io::{self, Write as _},
  path::{Path, PathBuf},
  time::{Duration, SystemTime},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
  Builtins,
  Implementation,
  key::{fnv1a, xdg_dir},
};

pub(crate) const FORMAT: u32 = 4;

/// Builtins and probe results for one backend.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Cached {
  /// The implementation, so a hit needs no `--version`.
  pub implementation: Implementation,
  pub builtins:       Builtins,
  /// Whether the implementation accepts pipe operators, when the probe was
  /// conclusive.
  pub pipe_operators: Option<bool>,
}

#[derive(Deserialize, Serialize)]
struct Entry<T> {
  format: u32,
  key:    String,
  #[serde(flatten)]
  cached: T,
}

/// A directory of cached query results.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cache {
  dir: PathBuf,
}

impl Cache {
  /// Cache namespace for [`Cached`] builtins.
  pub const BUILTINS: &str = "builtins";
  /// Cache namespace for [`crate::inputs::LookupAnswer`].
  pub const LOOKUP: &str = "lookup";

  /// Returns a cache in `dir`, which is created when first written.
  #[must_use]
  pub fn new(dir: impl Into<PathBuf>) -> Self {
    Self { dir: dir.into() }
  }

  /// Uses `$XDG_CACHE_HOME/nib` if absolute, otherwise `$HOME/.cache/nib`.
  ///
  /// Returns `None` if neither is available.
  #[must_use]
  pub fn user() -> Option<Self> {
    xdg_dir(
      &|name| std::env::var_os(name),
      "XDG_CACHE_HOME",
      ".cache",
      Path::is_absolute,
    )
    .map(|base| Self::new(base.join("nib")))
  }

  fn file(&self, kind: &str, key: &str) -> PathBuf {
    self
      .dir
      .join(format!("{kind}-{:016x}.json", fnv1a(key.as_bytes())))
  }

  /// Reads an entry, ignoring unreadable files and mismatched keys or formats.
  #[must_use]
  pub fn load<T: DeserializeOwned>(&self, kind: &str, key: &str) -> Option<T> {
    let text = fs::read_to_string(self.file(kind, key)).ok()?;
    let entry = serde_json::from_str::<Entry<T>>(&text).ok()?;
    (entry.format == FORMAT && entry.key == key).then_some(entry.cached)
  }

  /// Replaces an entry by renaming a completed temporary file into place.
  ///
  /// # Errors
  ///
  /// Fails if serialisation, directory creation, writing or renaming fails.
  pub fn store<T: Serialize>(&self, kind: &str, key: &str, cached: &T) -> io::Result<()> {
    fs::create_dir_all(&self.dir)?;
    let entry = Entry {
      format: FORMAT,
      key: key.to_owned(),
      cached,
    };
    let mut temporary = tempfile::NamedTempFile::new_in(&self.dir)?;
    temporary.write_all(&serde_json::to_vec(&entry)?)?;
    temporary.persist(self.file(kind, key))?;
    Ok(())
  }

  // A failed write only costs the next caller a cache miss.
  pub(crate) fn or_compute<T: Serialize + DeserializeOwned, E>(
    cache: Option<&Self>,
    kind: &str,
    key: &str,
    compute: impl FnOnce() -> Result<T, E>,
  ) -> Result<(T, bool), E> {
    if let Some(cached) = cache.and_then(|cache| cache.load(kind, key)) {
      return Ok((cached, true));
    }
    let value = compute()?;
    if let Some(cache) = cache {
      let _ = cache.store(kind, key, &value);
    }
    Ok((value, false))
  }

  /// Removes expired files and returns the number of successful deletions.
  ///
  /// Keeps files newest first within `max_bytes`. Age is measured from the
  /// last write. Temporary files expire after at most an hour. Ignores I/O
  /// errors.
  pub fn clean(&self, max_bytes: u64, max_age: Duration) -> usize {
    let Ok(entries) = fs::read_dir(&self.dir) else {
      return 0;
    };
    let now = SystemTime::now();
    let mut files = entries
      .filter_map(Result::ok)
      .filter_map(|entry| {
        let metadata = entry.metadata().ok()?;
        let modified = metadata.modified().ok()?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let extension = entry
          .path()
          .extension()
          .map(|e| e.to_string_lossy().into_owned());
        let ours = matches!(extension.as_deref(), Some("json" | "tmp"));
        (metadata.is_file() && ours).then(|| (modified, metadata.len(), entry.path(), name))
      })
      .collect::<Vec<_>>();
    // Newest first, so the budget goes to what was written last.
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let mut kept = 0_u64;
    let mut removed = 0;
    for (modified, len, path, name) in files {
      let age = now.duration_since(modified).unwrap_or_default();
      let unfinished =
        Path::new(&name).extension().is_some_and(|e| e == "tmp") && age > Duration::from_hours(1);
      if unfinished || age > max_age || kept + len > max_bytes {
        if fs::remove_file(&path).is_ok() {
          removed += 1;
        }
      } else {
        kept += len;
      }
    }
    removed
  }
}

/// How many bytes of cache files are kept by default.
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Default maximum age since the last write.
pub const MAX_AGE: Duration = Duration::from_hours(30 * 24);

/// A stored answer and what it was computed from.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Answer<T> {
  /// Dependency snapshot used to detect stale answers.
  pub depends: String,
  pub value:   T,
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{Builtin, Kind, Source};

  fn sample(name: &str) -> Cached {
    Cached {
      implementation: Implementation {
        kind:   Kind::CppNix,
        banner: "nix (Nix) 2.36.0".to_owned(),
      },
      builtins:       Builtins {
        builtins: vec![Builtin {
          name: name.to_owned(),
          ..Builtin::default()
        }],
        globals:  vec![name.to_owned()],
        source:   Source::AttrNames,
      },
      pipe_operators: Some(true),
    }
  }

  #[test]
  fn pipe_operators_round_trip() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);
    for answer in [Some(true), Some(false), None] {
      let cached = Cached {
        pipe_operators: answer,
        ..sample("map")
      };
      assert!(cache.store(Cache::BUILTINS, KEY, &cached).is_ok());
      assert_eq!(
        cache
          .load::<Cached>(Cache::BUILTINS, KEY)
          .map(|cached| cached.pipe_operators),
        Some(answer)
      );
    }
  }

  const KEY: &str = "binary /nix/store/x-nix-2.36.0/bin/nix 4883328 0\nNIX_CONFIG unset";

  #[test]
  fn hit_after_store() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir.join("nib"));
    assert_eq!(cache.load::<Cached>(Cache::BUILTINS, KEY), None);
    assert!(cache.store(Cache::BUILTINS, KEY, &sample("map")).is_ok());
    assert_eq!(
      cache.load::<Cached>(Cache::BUILTINS, KEY),
      Some(sample("map"))
    );
    // The temporary file was renamed away.
    let files = fs::read_dir(&cache.dir).map_or(0, Iterator::count);
    assert_eq!(files, 1);
  }

  #[test]
  fn corrupt_file_is_ignored_and_rewritten() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);

    assert!(fs::write(cache.file(Cache::BUILTINS, KEY), "{\"format\": 1, \"key\"").is_ok());
    assert_eq!(cache.load::<Cached>(Cache::BUILTINS, KEY), None);
    assert!(cache.store(Cache::BUILTINS, KEY, &sample("map")).is_ok());
    assert_eq!(
      cache.load::<Cached>(Cache::BUILTINS, KEY),
      Some(sample("map"))
    );
  }

  #[test]
  fn other_format_is_ignored() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);
    assert!(cache.store(Cache::BUILTINS, KEY, &sample("map")).is_ok());
    let text = fs::read_to_string(cache.file(Cache::BUILTINS, KEY)).unwrap_or_default();
    let older = text.replacen(
      &format!("\"format\":{FORMAT}"),
      &format!("\"format\":{}", FORMAT + 1),
      1,
    );
    assert_ne!(text, older);
    assert!(fs::write(cache.file(Cache::BUILTINS, KEY), older).is_ok());
    assert_eq!(cache.load::<Cached>(Cache::BUILTINS, KEY), None);
  }

  #[test]
  fn version_change_misses() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);
    let newer = KEY.replace("2.36.0", "2.37.0");
    assert!(cache.store(Cache::BUILTINS, KEY, &sample("map")).is_ok());
    assert_eq!(cache.load::<Cached>(Cache::BUILTINS, &newer), None);
    assert!(
      cache
        .store(Cache::BUILTINS, &newer, &sample("filter"))
        .is_ok()
    );
    assert_eq!(
      cache.load::<Cached>(Cache::BUILTINS, KEY),
      Some(sample("map"))
    );
    assert_eq!(
      cache.load::<Cached>(Cache::BUILTINS, &newer),
      Some(sample("filter"))
    );
  }

  #[test]
  fn file_of_another_key_is_ignored() {
    // Two keys whose hashes collide must not read each other's answer; the
    // collision is simulated by copying one file over the other's name.
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);
    let other = KEY.replace("x-nix", "y-nix");
    assert!(cache.store(Cache::BUILTINS, KEY, &sample("map")).is_ok());
    assert!(
      fs::copy(
        cache.file(Cache::BUILTINS, KEY),
        cache.file(Cache::BUILTINS, &other)
      )
      .is_ok()
    );
    assert_eq!(cache.load::<Cached>(Cache::BUILTINS, &other), None);
  }

  #[test]
  fn answers_and_cleaning() {
    let scratch = nib_test::Scratch::new();
    let dir = scratch.path();
    let cache = Cache::new(dir);
    let answer = |depends: &str| {
      Answer {
        depends: depends.to_owned(),
        value:   vec![1_u32, 2, 3],
      }
    };
    assert!(cache.store("answer-tree", "a", &answer("one")).is_ok());
    assert!(cache.store("answer-tree", "a", &answer("two")).is_ok());
    assert!(cache.store("answer-tree", "b", &answer("one")).is_ok());
    let loaded = cache.load::<Answer<Vec<u32>>>("answer-tree", "a");
    assert_eq!(loaded, Some(answer("two")));
    assert_eq!(fs::read_dir(dir).map_or(0, Iterator::count), 2);
    // `a` is a month old.
    let old = SystemTime::now() - Duration::from_hours(40 * 24);
    let file = fs::File::options()
      .write(true)
      .open(cache.file("answer-tree", "a"));
    assert!(file.and_then(|file| file.set_modified(old)).is_ok());
    assert_eq!(cache.clean(MAX_BYTES, MAX_AGE), 1);
    assert_eq!(cache.load::<Answer<Vec<u32>>>("answer-tree", "a"), None);
    assert!(cache.store("answer-tree", "c", &answer("one")).is_ok());
    // A budget for one file keeps the newest.
    let one = fs::metadata(cache.file("answer-tree", "c")).map_or(0, |m| m.len());
    let newer = SystemTime::now() + Duration::from_secs(10);
    let file = fs::File::options()
      .write(true)
      .open(cache.file("answer-tree", "c"));
    assert!(file.and_then(|file| file.set_modified(newer)).is_ok());
    assert_eq!(cache.clean(one, MAX_AGE), 1);
    assert!(cache.load::<Answer<Vec<u32>>>("answer-tree", "c").is_some());
    assert_eq!(cache.load::<Answer<Vec<u32>>>("answer-tree", "b"), None);
  }
}
