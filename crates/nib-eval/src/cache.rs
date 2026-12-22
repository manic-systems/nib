//! Compressed on-disk cache for evaluation results.
//!
//! # Layout
//!
//! All files live under `<cache-dir>/v{FORMAT}/`, where `<cache-dir>` is
//! `$XDG_CACHE_HOME/nib` by default:
//!
//! ```text
//! v{FORMAT}/
//!   builtins-<key-hash>.bin          Cached backend probe results.
//!   last-clean                       Timestamp marker for [`Cache::clean_if_due`].
//!   roots/<root-hash>/               One directory per source tree.
//!     meta                           The tree's path (for dead-worktree GC).
//!     lookup-<key-hash>.bin          Cached `NIX_PATH` / pin lookup entries.
//!     <kind>-<key-hash>.bin          Answers and package signatures.
//! ```
//!
//! Putting everything under a version directory lets future format bumps drop
//! obsolete caches with a single `remove_dir_all`. Cleanup removes only older
//! `v<N>` directories (`N < FORMAT`). An older build therefore never touches
//! the cache of a newer one, but starts cold after a newer one has cleaned.
//!
//! File names carry the hash of the whole key, so several Nix/Lix binaries,
//! `NIX_CONFIG`/`NIX_PATH` settings and targets coexist without re-probing on
//! every switch. The `meta` file of each `roots/<root-hash>/` directory names
//! its tree, so temporary checkouts, deleted worktrees and garbage-collected
//! store paths are purged on the next clean instead of lingering until
//! [`MAX_AGE`].
//!
//! # Format and concurrency
//!
//! Every file starts with a 4-byte magic header (`NIB` + [`FORMAT`]) (wow,
//! what a crazy header!) followed by a deflate-compressed `MessagePack`
//! (see `rmp-serde` for more info) payload encoded with named fields
//! (`to_vec_named`) so field reordering cannot silently mis-decode across
//! structs. Writes go to a sibling `NamedTempFile` which gets atomically
//! renamed. (This is _probably_ overkill, but who knows? I did pay attention
//! to Linux 101 and need to flex my skills, so in it stays.)
//!
//! Atomic files give us lock-free concurrency across simultaneous `nib lsp` and
//! `nib check` processes, immediate disk reclamation on deletion, and zero C
//! dependencies (yippee!). `MessagePack` + deflate compresses repetitive Nix
//! paths, shapes, and prose ~8–15× while handling `serde_json::Value` (inside
//! `TypeShape::Enum`) natively, which means we don't have to maintain any
//! codecs by hand.
//!
//! # Freshness and eviction
//!
//! Each [`Answer`] embeds an opaque 32-byte SHA-256 `depends` digest rather
//! than encoding the workspace fingerprint in the filename. Edits therefore
//! overwrite the same file instead of creating a new one per save, and callers
//! can still serve stale answers during a background refresh.
//!
//! Cache hits refresh file mtimes at most once per hour, approximating LRU
//! without amplifying writes on every read. [`Cache::clean_if_due`] runs at
//! worker startup and after storing an answer, and cleans at most once per
//! hour. [`Cache::clean`] goes by names, sizes and mtimes and never reads an
//! entry:
//!
//! 1. Deletes legacy top-level `*.json`/`.tmp*` files and older `v<N>`
//!    directories.
//! 2. Removes `roots/<root-hash>/` directories whose tree no longer exists,
//!    plus stale `.tmp*` files (> 1 hour old).
//! 3. Keeps the newest entries within [`MAX_AGE`] (7 days) and [`MAX_BYTES`]
//!    (32 MiB).
//! 4. Removes root directories left without entries for an hour.

use std::{
  ffi::OsString,
  fs::{self, DirEntry},
  hash::{Hash, Hasher},
  io::{self, Read as _, Write as _},
  path::{Path, PathBuf},
  time::{Duration, SystemTime},
};

use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use nib_analysis::hash::encode_base16;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tempfile::NamedTempFile;

use crate::{Builtins, Implementation, key::xdg_dir};

pub(crate) const FORMAT: u8 = 3;

const MAGIC: [u8; 4] = [b'N', b'I', b'B', FORMAT];

const HOUR: Duration = Duration::from_hours(1);

/// Maximum bytes of cache files kept by default.
pub(crate) const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Default maximum age since last access or write.
pub(crate) const MAX_AGE: Duration = Duration::from_hours(7 * 24);

/// SHA-256 digest used for cache keys and dependency tokens.
pub type Digest = [u8; 32];

struct Sha256(hmac_sha256::Hash);

impl Hasher for Sha256 {
  fn write(&mut self, bytes: &[u8]) {
    self.0.update(bytes);
  }

  // Required by the trait. `hash_key` takes the whole digest instead.
  fn finish(&self) -> u64 {
    self
      .0
      .finalize()
      .iter()
      .take(8)
      .fold(0, |short, byte| short << 8 | u64::from(*byte))
  }
}

/// Returns the digest of a structured cache key.
///
/// [`Hash`] delimits strings and slices, so neighbouring fields cannot run
/// into each other.
#[must_use]
pub fn hash_key(key: &impl Hash) -> Digest {
  let mut hasher = Sha256(hmac_sha256::Hash::new());
  key.hash(&mut hasher);
  hasher.0.finalize()
}

/// Returns the first eight bytes of [`hash_key`], as an identifier within a
/// process.
pub(crate) fn short_hash(key: &impl Hash) -> u64 {
  hash_key(key)
    .iter()
    .take(8)
    .fold(0, |id, byte| id << 8 | u64::from(*byte))
}

/// Builtins and probe results for one backend.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Cached {
  /// The implementation, so a hit needs no `--version`.
  pub(crate) implementation: Implementation,
  pub(crate) builtins:       Builtins,
  /// Whether the implementation accepts pipe operators, when conclusive.
  pub(crate) pipe_operators: Option<bool>,
}

/// A stored answer and what it was computed from.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Answer<T> {
  /// Dependency snapshot used to detect stale answers.
  pub(crate) depends: Digest,
  pub(crate) value:   T,
}

#[derive(Deserialize, Serialize)]
struct Entry<T> {
  key:   Digest,
  value: T,
}

fn write<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
  let parent = path
    .parent()
    .ok_or_else(|| io::Error::other("cache path has no parent"))?;
  fs::create_dir_all(parent)?;
  let mut encoder = DeflateEncoder::new(MAGIC.to_vec(), Compression::default());
  encoder.write_all(&rmp_serde::to_vec_named(value).map_err(io::Error::other)?)?;
  let mut temporary = NamedTempFile::new_in(parent)?;
  temporary.write_all(&encoder.finish()?)?;
  temporary.persist(path)?;
  Ok(())
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Option<T> {
  let mut raw = Vec::new();
  DeflateDecoder::new(bytes.strip_prefix(&MAGIC)?)
    .read_to_end(&mut raw)
    .ok()?;
  rmp_serde::from_slice(&raw).ok()
}

fn modified(path: &Path) -> Option<SystemTime> {
  path.metadata().ok()?.modified().ok()
}

fn older_than_an_hour(path: &Path) -> bool {
  modified(path).is_some_and(|time| time.elapsed().unwrap_or_default() > HOUR)
}

fn list(dir: &Path) -> impl Iterator<Item = DirEntry> {
  fs::read_dir(dir)
    .into_iter()
    .flatten()
    .filter_map(Result::ok)
}

fn is_temporary(entry: &DirEntry) -> bool {
  entry.file_name().to_string_lossy().starts_with(".tmp")
}

fn has_extension(entry: &DirEntry, extension: &str) -> bool {
  entry.path().extension().is_some_and(|e| e == extension)
}

// Any other error, such as running out of file descriptors, says nothing
// about the tree.
fn is_dead(root_dir: &Path) -> bool {
  match fs::read(root_dir.join("meta")) {
    Ok(meta) => {
      decode::<OsString>(&meta)
        .is_some_and(|root| matches!(Path::new(&root).try_exists(), Ok(false)))
    },
    Err(error) => error.kind() == io::ErrorKind::NotFound && older_than_an_hour(root_dir),
  }
}

/// A directory of compressed query results.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cache {
  dir: PathBuf,
}

impl Cache {
  /// Returns a cache in `dir`, created lazily on first write.
  #[must_use]
  pub fn new(dir: impl Into<PathBuf>) -> Self {
    Self { dir: dir.into() }
  }

  /// Uses `$XDG_CACHE_HOME/nib` if absolute, otherwise `$HOME/.cache/nib`.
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

  fn version_dir(&self) -> PathBuf {
    self.dir.join(format!("v{FORMAT}"))
  }

  fn root_dir(&self, root: &Path) -> PathBuf {
    let hash = encode_base16(&hash_key(&root));
    self.version_dir().join("roots").join(hash)
  }

  fn file(&self, root: Option<&Path>, kind: &str, key: &Digest) -> PathBuf {
    root
      .map_or_else(|| self.version_dir(), |root| self.root_dir(root))
      .join(format!("{kind}-{}.bin", encode_base16(key)))
  }

  /// Reads the entry for `key`, which belongs to the tree at `root` if given.
  /// Ignores unreadable files.
  pub(crate) fn load<T: DeserializeOwned>(
    &self,
    root: Option<&Path>,
    kind: &str,
    key: &Digest,
  ) -> Option<T> {
    let path = self.file(root, kind, key);
    let entry = decode::<Entry<T>>(&fs::read(&path).ok()?)?;
    if entry.key != *key {
      return None;
    }
    if older_than_an_hour(&path)
      && let Ok(file) = fs::File::options().write(true).open(&path)
    {
      let _ = file.set_modified(SystemTime::now());
    }
    Some(entry.value)
  }

  /// Replaces the entry for `key`.
  ///
  /// # Errors
  ///
  /// Fails if serialisation, directory creation, writing or renaming fails.
  pub(crate) fn store<T: Serialize>(
    &self,
    root: Option<&Path>,
    kind: &str,
    key: &Digest,
    value: &T,
  ) -> io::Result<()> {
    if let Some(root) = root {
      let meta = self.root_dir(root).join("meta");
      if !meta.exists() {
        write(&meta, &root.as_os_str())?;
      }
    }
    write(&self.file(root, kind, key), &Entry { key: *key, value })
  }

  // A failed write only costs the next caller a cache miss.
  pub(crate) fn or_compute<T: Serialize + DeserializeOwned, E>(
    cache: Option<&Self>,
    root: Option<&Path>,
    kind: &str,
    key: &Digest,
    compute: impl FnOnce() -> Result<T, E>,
  ) -> Result<(T, bool), E> {
    if let Some(hit) = cache.and_then(|cache| cache.load(root, kind, key)) {
      return Ok((hit, true));
    }
    let value = compute()?;
    if let Some(cache) = cache {
      let _ = cache.store(root, kind, key, &value);
    }
    Ok((value, false))
  }

  /// Removes obsolete, orphaned, expired and over-budget files, least recently
  /// used first. Returns the number of deletions and ignores I/O errors.
  pub(crate) fn clean(&self, max_bytes: u64, max_age: Duration) -> usize {
    let mut removed = 0;
    for entry in list(&self.dir) {
      let obsolete = entry
        .file_name()
        .to_string_lossy()
        .strip_prefix('v')
        .and_then(|version| version.parse::<u8>().ok())
        .is_some_and(|version| version < FORMAT);
      if obsolete {
        removed += usize::from(fs::remove_dir_all(entry.path()).is_ok());
      } else if has_extension(&entry, "json") || is_temporary(&entry) {
        removed += usize::from(fs::remove_file(entry.path()).is_ok());
      }
    }

    let version_dir = self.version_dir();
    let (dead, roots) = list(&version_dir.join("roots"))
      .map(|entry| entry.path())
      .partition::<Vec<_>, _>(|dir| is_dead(dir));
    for dir in dead {
      removed += usize::from(fs::remove_dir_all(dir).is_ok());
    }

    let mut files = Vec::new();
    for entry in list(&version_dir).chain(roots.iter().flat_map(|dir| list(dir))) {
      let path = entry.path();
      if is_temporary(&entry) {
        removed += usize::from(older_than_an_hour(&path) && fs::remove_file(path).is_ok());
      } else if has_extension(&entry, "bin")
        && let Ok(metadata) = entry.metadata()
        && let Ok(modified) = metadata.modified()
      {
        files.push((modified, metadata.len(), path));
      }
    }

    // Newest first, so the budget goes to what was used last.
    files.sort_by_key(|file| std::cmp::Reverse(file.0));
    let mut kept = 0_u64;
    for (used, len, path) in files {
      let expired = used.elapsed().unwrap_or_default() > max_age;
      if !expired && kept.saturating_add(len) <= max_bytes {
        kept += len;
      } else if modified(&path) == Some(used) {
        // Not rewritten or read since it was listed.
        removed += usize::from(fs::remove_file(path).is_ok());
      }
    }

    for dir in roots {
      if older_than_an_hour(&dir) && !list(&dir).any(|entry| entry.file_name() != "meta") {
        removed += usize::from(fs::remove_dir_all(dir).is_ok());
      }
    }
    removed
  }

  /// Runs [`Self::clean`] if more than an hour has elapsed since the last run.
  pub(crate) fn clean_if_due(&self) {
    let marker = self.version_dir().join("last-clean");
    if marker.exists() && !older_than_an_hour(&marker) {
      return;
    }
    // Written first, so that other processes do not start cleaning too.
    let _ = fs::create_dir_all(self.version_dir());
    let _ = fs::write(marker, []);
    self.clean(MAX_BYTES, MAX_AGE);
  }
}

#[cfg(test)]
mod tests {
  use nib_test::Scratch;

  use super::*;
  use crate::query::options::TypeShape;

  fn age(path: &Path, age: Duration) {
    let file = fs::File::options().write(true).open(path);
    let aged = file.and_then(|file| file.set_modified(SystemTime::now() - age));
    assert!(aged.is_ok(), "{aged:?}");
  }

  #[test]
  fn entries_round_trip() {
    let scratch = Scratch::new();
    let cache = Cache::new(scratch.path().join("cache"));
    let root = Some(scratch.path());
    let [a, b] = ["a", "b"].map(|key| hash_key(&key));
    let answer = Answer {
      depends: hash_key(&"depends"),
      value:   TypeShape::Enum {
        values: vec![serde_json::json!("quiet"), serde_json::json!(1)],
      },
    };
    assert_eq!(cache.load::<Answer<TypeShape>>(root, "tree", &a), None);
    assert!(cache.store(root, "tree", &a, &answer).is_ok());
    assert!(cache.store(None, "builtins", &a, &1_u32).is_ok());
    assert!(cache.store(None, "builtins", &b, &2_u32).is_ok());
    assert_eq!(cache.clean(MAX_BYTES, MAX_AGE), 0);
    assert_eq!(cache.load(root, "tree", &a), Some(answer));
    assert_eq!(cache.load(None, "builtins", &a), Some(1_u32));
    assert_eq!(cache.load(None, "builtins", &b), Some(2_u32));

    // An entry under the name of another key and a corrupt one are ignored.
    let file = cache.file(None, "builtins", &a);
    assert!(fs::copy(cache.file(None, "builtins", &b), &file).is_ok());
    assert_eq!(cache.load::<u32>(None, "builtins", &a), None);
    assert!(fs::write(&file, b"bad").is_ok());
    assert_eq!(cache.load::<u32>(None, "builtins", &a), None);
  }

  #[test]
  fn clean_purges_legacy_files_and_dead_roots() {
    let scratch = Scratch::new();
    let cache = Cache::new(scratch.path().join("cache"));
    let [alive, dead] = ["alive", "dead"].map(|name| scratch.path().join(name));
    let key = hash_key(&"a");
    for root in [&alive, &dead] {
      assert!(fs::create_dir_all(root).is_ok());
      assert!(cache.store(Some(root), "tree", &key, &1_u32).is_ok());
    }
    assert!(fs::remove_dir(&dead).is_ok());
    let newer = format!("cache/v{}/x.bin", FORMAT + 1);
    for file in ["cache/legacy.json", "cache/v0/x.bin", &newer] {
      scratch.write(file, "");
    }

    assert_eq!(cache.clean(MAX_BYTES, MAX_AGE), 3);
    assert!(!cache.root_dir(&dead).exists());
    assert!(scratch.path().join(newer).exists());
    assert_eq!(cache.load(Some(&alive), "tree", &key), Some(1_u32));
  }

  #[test]
  fn clean_evicts_by_age_and_size() {
    let scratch = Scratch::new();
    let cache = Cache::new(scratch.path().join("cache"));
    let root = Some(scratch.path());
    let keys = [0, 1, 2, 3].map(|hours: u64| (hours, hash_key(&hours)));
    for (hours, key) in &keys {
      assert!(cache.store(root, "tree", key, hours).is_ok());
      age(
        &cache.file(root, "tree", key),
        HOUR * u32::try_from(*hours).unwrap_or(0),
      );
    }
    let kept = || keys.map(|(_, key)| cache.file(root, "tree", &key).exists());

    assert_eq!(cache.clean(MAX_BYTES, HOUR * 5 / 2), 1);
    assert_eq!(kept(), [true, true, true, false]);
    let budget = keys[..2]
      .iter()
      .filter_map(|(_, key)| cache.file(root, "tree", key).metadata().ok())
      .map(|metadata| metadata.len())
      .sum();
    assert_eq!(cache.clean(budget, MAX_AGE), 1);
    assert_eq!(kept(), [true, true, false, false]);
  }
}
