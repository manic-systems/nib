//! Each path keeps its input even when the file disappears.
//! Loading holds the table lock through the disk read so a concurrent
//! refresh cannot miss a change between reading and registering the file.

use std::{
  collections::{BTreeMap, HashMap, HashSet},
  fs,
  io,
  path::{Path, PathBuf},
  sync::{Arc, Mutex, MutexGuard, PoisonError},
};

pub use inputs::{PathEntry, Settings, SourceFile};
use salsa::Setter as _;

use crate::index::Shard;

/// Maximum disk file size in bytes. Larger files yield empty text and
/// [`FileStatus::TooLarge`].
pub const MAX_FILE_SIZE: u64 = 8 * 1024 * 1024;

/// Source trees available through lookup paths, flake inputs and tack pins.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Inputs {
  /// The lookup path in resolution order, as Nix's `findFile` walks it.
  pub lookup_path: Vec<LookupEntry>,
  /// Input names and source paths by flake directory, including nested flakes.
  /// `self` is implicit and resolves to the directory itself.
  pub flakes:      BTreeMap<PathBuf, BTreeMap<String, PathBuf>>,
  /// The tack projects by the workspace root they belong to.
  pub tack:        BTreeMap<PathBuf, TackProject>,
}

/// A tack project: the pins its resolver exposes.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct TackProject {
  /// The tack directory, holding `pins.toml` and the resolver
  /// (`default.nix`).
  pub dir:  PathBuf,
  /// Source paths keyed by the names exposed by `import ./.tack`.
  pub pins: BTreeMap<String, PathBuf>,
}

/// One entry of the lookup path.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LookupEntry {
  /// For `nixpkgs=/path` the prefix is `nixpkgs`. A bare directory has
  /// an empty prefix and is searched for every name.
  pub prefix: String,
  /// The absolute path.
  pub path:   PathBuf,
}

/// Returns the first lookup path candidate for `<target>` accepted by `exists`.
pub fn find_file(
  lookup_path: &[LookupEntry],
  target: &str,
  exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
  lookup_path.iter().find_map(|entry| {
    let candidate = if entry.prefix.is_empty() {
      entry.path.join(target)
    } else if target == entry.prefix {
      entry.path.clone()
    } else {
      let rest = target.strip_prefix(&entry.prefix)?.strip_prefix('/')?;
      entry.path.join(rest)
    };
    exists(&candidate).then_some(candidate)
  })
}

impl Inputs {
  /// Resolves `<target>` in lookup order. Use [`Db::load`] in `exists` to
  /// track changes to candidate paths.
  pub fn find_file(&self, target: &str, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    find_file(&self.lookup_path, target, exists)
  }

  /// Returns the input `name` of the flake whose `flake.nix` is in `dir`.
  #[must_use]
  pub fn flake_input(&self, dir: &Path, name: &str) -> Option<&Path> {
    self.flakes.get(dir)?.get(name).map(PathBuf::as_path)
  }

  /// Returns the tack project whose resolver is `file`.
  #[must_use]
  pub fn tack_resolver(&self, file: &Path) -> Option<&TackProject> {
    if file.file_name()? != "default.nix" {
      return None;
    }
    let dir = file.parent()?;
    self.tack.values().find(|project| project.dir == dir)
  }

  /// Returns the tack project of the innermost workspace root holding
  /// `file`.
  #[must_use]
  pub fn tack_project(&self, file: &Path) -> Option<&TackProject> {
    file.ancestors().skip(1).find_map(|dir| self.tack.get(dir))
  }

  /// Adds the entries of `other` after these: its lookup path entries come
  /// later, and a flake or tack project already listed keeps its inputs.
  pub fn extend(&mut self, other: Self) {
    self.lookup_path.extend(other.lookup_path);
    for (dir, inputs) in other.flakes {
      self.flakes.entry(dir).or_insert(inputs);
    }
    for (root, project) in other.tack {
      self.tack.entry(root).or_insert(project);
    }
  }
}

/// What a [`SourceFile`]'s path held when it was last read.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum FileStatus {
  /// A readable text file, or text given by [`Database::set_file`].
  #[default]
  Text,
  /// `import` reads the directory's `default.nix`.
  Directory,
  /// Nothing exists at the path.
  Missing,
  /// A file larger than [`MAX_FILE_SIZE`].
  TooLarge,
  /// A file that could not be read or is not UTF-8.
  Unreadable,
}

#[expect(
  missing_docs,
  reason = "salsa generates undocumented constructors, getters and setters"
)]
mod inputs {
  use std::{path::PathBuf, sync::Arc};

  use super::{FileStatus, Inputs};

  /// One path known to the database and what it holds.
  #[salsa::input(debug)]
  pub struct SourceFile {
    /// The path the file was registered under.
    #[returns(ref)]
    pub path:        PathBuf,
    /// Empty unless `status` is [`FileStatus::Text`].
    #[returns(clone)]
    pub text:        Arc<str>,
    /// Result of the last read.
    #[returns(copy)]
    pub status:      FileStatus,
    /// Explicit inspection of this saved package.
    #[returns(clone)]
    pub environment: Option<Arc<crate::packages::Environment>>,
  }

  /// Path metadata without file contents. [`FileStatus::Text`] covers any file.
  #[salsa::input(debug)]
  pub struct PathEntry {
    #[returns(ref)]
    pub path:   PathBuf,
    /// What the path held when it was last looked at.
    #[returns(copy)]
    pub status: FileStatus,
  }

  /// Analysis settings shared by every file.
  #[salsa::input(singleton, debug)]
  pub struct Settings {
    /// Names bound in the global scope, such as `builtins` and `true`.
    #[returns(ref)]
    pub globals:         Vec<String>,
    /// Whether the experimental `|>` and `<|` operators are accepted.
    #[returns(copy)]
    pub pipe_operators:  bool,
    /// Attribute names of `builtins`, such as `map` and `foldl'`.
    #[returns(ref)]
    pub builtins:        Vec<String>,
    /// Names the evaluator explicitly marks as unavailable in pure mode.
    #[returns(ref)]
    pub impure_builtins: Vec<String>,
    /// Lookup paths and flake inputs.
    #[returns(ref)]
    pub inputs:          Inputs,
  }
}

/// The query interface every analysis runs against.
#[salsa::db]
pub trait Db: salsa::Database {
  /// Returns an already loaded text file without reading disk.
  ///
  /// Use [`Self::load`] to track a missing file that may appear later.
  fn file(&self, path: &Path) -> Option<SourceFile>;

  /// Loads `path` once, including failures. [`Database::refresh`] updates
  /// the same input so queries can track changes.
  fn load(&self, path: &Path) -> SourceFile;

  /// Tracks the kind of `path` without reading its contents.
  /// Overlays count as files. [`Database::refresh`] updates disk entries.
  fn stat(&self, path: &Path) -> PathEntry;

  /// Lists loaded text files in path order. Membership is untracked.
  fn loaded_files(&self) -> Vec<SourceFile>;

  /// Returns the settings singleton.
  fn settings(&self) -> Settings;

  /// Returns the current workspace shards outside salsa tracking.
  fn workspace(&self) -> Arc<[Shard]>;
}

#[derive(Default)]
struct FileTable {
  by_path:  HashMap<PathBuf, SourceFile>,
  overlays: HashSet<PathBuf>,
  entries:  HashMap<PathBuf, PathEntry>,
}

/// Incremental analysis database shared by queries.
///
/// [`Db::load`] reads each path on first use. [`Self::refresh`] picks up
/// disk changes unless [`Self::set_file`] supplied an overlay.
#[salsa::db]
#[derive(Clone)]
pub struct Database {
  storage: salsa::Storage<Self>,
  // A plain table rather than a salsa input: adding a file must not
  // invalidate every query that never looks files up, and loading happens
  // inside queries, which cannot write inputs.
  files:   Arc<Mutex<FileTable>>,
  // Not an input either: setting the workspace must not cancel running
  // queries, so a shard whose files change is replaced by a new input.
  shards:  Arc<Mutex<Arc<[Shard]>>>,
}

impl Default for Database {
  fn default() -> Self {
    Self::new()
  }
}

impl Database {
  /// Creates an empty database with nixon globals, [`default_builtins`],
  /// pipe operators enabled and no lookup paths or project inputs.
  #[must_use]
  pub fn new() -> Self {
    let database = Self {
      storage: salsa::Storage::default(),
      files:   Arc::default(),
      shards:  Arc::default(),
    };
    let shards = (0..crate::index::SHARDS)
      .map(|_| Shard::new(&database, Arc::default()))
      .collect();
    *database.lock_shards() = shards;
    Settings::new(
      &database,
      default_globals(),
      true,
      default_builtins(),
      Vec::new(),
      Inputs::default(),
    );
    crate::types::reflect::Reflected::new(&database, crate::types::reflect::Provider::default());
    database
  }

  /// Sets an overlay until [`Self::close_file`] and returns its file.
  /// Identical text preserves the current revision.
  pub fn set_file(&mut self, path: impl Into<PathBuf>, text: impl Into<Arc<str>>) -> SourceFile {
    let path = path.into();
    let text = text.into();
    let (existing, entry) = {
      let mut table = self.lock_files();
      table.overlays.insert(path.clone());
      (
        table.by_path.get(&path).copied(),
        table.entries.get(&path).copied(),
      )
    };
    if let Some(entry) = entry
      && entry.status(self) != FileStatus::Text
    {
      entry.set_status(self).to(FileStatus::Text);
    }
    if let Some(file) = existing {
      self.update(file, text, FileStatus::Text);
      return file;
    }
    let file = SourceFile::new(self, path.clone(), text, FileStatus::Text, None);
    self.lock_files().by_path.insert(path, file);
    file
  }

  /// Removes the overlay and reloads `path` from disk.
  pub fn close_file(&mut self, path: &Path) {
    let was_overlay = self.lock_files().overlays.remove(path);
    if was_overlay {
      self.refresh(path);
    }
  }

  /// Rereads `path` and its loaded ancestors, skipping overlays and unloaded
  /// paths.
  ///
  /// A directory appearing or disappearing changes how `import ./dir` resolves.
  pub fn refresh(&mut self, path: &Path) {
    for ancestor in path.ancestors() {
      let (file, entry) = {
        let table = self.lock_files();
        if table.overlays.contains(ancestor) {
          continue;
        }
        (
          table.by_path.get(ancestor).copied(),
          table.entries.get(ancestor).copied(),
        )
      };
      if let Some(file) = file {
        let (text, status) = read(ancestor);
        self.update(file, text, status);
      }
      if let Some(entry) = entry {
        let status = stat(ancestor);
        if entry.status(self) != status {
          entry.set_status(self).to(status);
        }
      }
    }
  }

  fn update(&mut self, file: SourceFile, text: Arc<str>, status: FileStatus) {
    if *file.text(self) != *text {
      file.set_text(self).to(text);
    }
    if file.status(self) != status {
      file.set_status(self).to(status);
    }
  }

  /// Attach or clear the result of explicit build input inspection.
  pub fn set_environment(
    &mut self,
    file: SourceFile,
    result: Option<Arc<crate::packages::Environment>>,
  ) {
    file.set_environment(self).to(result);
  }

  /// Replaces the global names and the pipe operator switch.
  pub fn set_settings(&mut self, globals: Vec<String>, pipe_operators: bool) {
    let settings = Settings::get(self);
    if *settings.globals(self) != globals {
      settings.set_globals(self).to(globals);
    }
    if settings.pipe_operators(self) != pipe_operators {
      settings.set_pipe_operators(self).to(pipe_operators);
    }
  }

  /// Replaces the known attribute names of `builtins`, such as those
  /// reported by the running Nix.
  pub fn set_builtins(&mut self, builtins: Vec<String>, impure: Vec<String>) {
    let settings = Settings::get(self);
    if *settings.builtins(self) != builtins {
      settings.set_builtins(self).to(builtins);
    }
    if *settings.impure_builtins(self) != impure {
      settings.set_impure_builtins(self).to(impure);
    }
  }

  /// Updates lookup paths and flake inputs only when the table changes.
  pub fn set_inputs(&mut self, inputs: Inputs) {
    let settings = Settings::get(self);
    if *settings.inputs(self) != inputs {
      settings.set_inputs(self).to(inputs);
    }
  }

  /// Replaces the workspace searched by [`crate::importers`] and other
  /// reverse lookups. Unchanged shards are reused. Running queries can
  /// see either workspace and continue without cancellation.
  pub fn set_workspace(&self, paths: impl IntoIterator<Item = PathBuf>) {
    let mut split = vec![Vec::new(); crate::index::SHARDS];
    for path in paths {
      if let Some(shard) = split.get_mut(crate::index::shard_of(&path)) {
        shard.push(path);
      }
    }
    let current = Arc::clone(&self.lock_shards());
    let shards = current
      .iter()
      .zip(split)
      .map(|(shard, mut paths)| {
        paths.sort();
        paths.dedup();
        if **shard.paths(self) == *paths {
          *shard
        } else {
          Shard::new(self, paths.into())
        }
      })
      .collect();
    *self.lock_shards() = shards;
  }

  fn lock_shards(&self) -> MutexGuard<'_, Arc<[Shard]>> {
    // Replaced whole, so a poisoned lock still holds a consistent list.
    self.shards.lock().unwrap_or_else(PoisonError::into_inner)
  }

  /// Installs or removes the source of types reflected from evaluation
  /// (see [`crate::types::reflect`]).
  pub fn set_reflection(&mut self, reflection: Option<Arc<dyn crate::types::Reflection>>) {
    let provider = crate::types::reflect::Provider::new(reflection);
    let reflected = crate::types::reflect::Reflected::get(self);
    if *reflected.provider(self) != provider {
      reflected.set_provider(self).to(provider);
    }
  }

  /// Returns every overlay registered with [`Self::set_file`], sorted by
  /// path.
  #[must_use]
  pub fn files(&self) -> Vec<SourceFile> {
    let table = self.lock_files();
    let mut entries = table
      .overlays
      .iter()
      .filter_map(|path| Some((path.clone(), *table.by_path.get(path)?)))
      .collect::<Vec<_>>();
    drop(table);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries.into_iter().map(|(_, file)| file).collect()
  }

  fn lock_files(&self) -> MutexGuard<'_, FileTable> {
    // The table is never left half-updated, so a poisoned lock is still
    // consistent.
    self.files.lock().unwrap_or_else(PoisonError::into_inner)
  }
}

fn stat(path: &Path) -> FileStatus {
  match fs::metadata(path) {
    Ok(metadata) if metadata.is_dir() => FileStatus::Directory,
    Ok(_) => FileStatus::Text,
    Err(error) if error.kind() == io::ErrorKind::NotFound => FileStatus::Missing,
    Err(_) => FileStatus::Unreadable,
  }
}

pub(crate) fn read(path: &Path) -> (Arc<str>, FileStatus) {
  let empty = || Arc::from("");
  let metadata = match fs::metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == io::ErrorKind::NotFound => {
      return (empty(), FileStatus::Missing);
    },
    Err(_) => return (empty(), FileStatus::Unreadable),
  };
  if metadata.is_dir() {
    return (empty(), FileStatus::Directory);
  }
  if metadata.len() > MAX_FILE_SIZE {
    return (empty(), FileStatus::TooLarge);
  }
  fs::read_to_string(path).map_or_else(
    |_| (empty(), FileStatus::Unreadable),
    |text| (text.into(), FileStatus::Text),
  )
}

/// Returns nixon's base globals, the names in scope everywhere, such as
/// `map`, `__add` and `true`.
#[must_use]
pub fn default_globals() -> Vec<String> {
  nixon::BASE_GLOBALS
    .iter()
    .map(|name| (*name).to_owned())
    .collect()
}

/// Globals resolved by the parser itself, never exposed on `builtins`.
pub const PARSER_GLOBALS: &[&str] = &["__curPos"];

/// Returns the attribute names of `builtins` derived from nixon's base
/// globals, sorted.
///
/// Every `__name` global is `builtins.name`, and the other globals except
/// `__curPos` (a parser keyword, not an attribute) are attributes too. Like
/// nixon's list, it includes the builtins behind experimental features and
/// settings, such as `getFlake` and `importNative`.
#[must_use]
pub fn default_builtins() -> Vec<String> {
  let mut names = nixon::BASE_GLOBALS
    .iter()
    .filter(|name| !PARSER_GLOBALS.contains(name))
    .map(|name| name.strip_prefix("__").unwrap_or(name))
    .map(str::to_owned)
    .collect::<Vec<_>>();
  names.sort();
  names.dedup();
  names
}

#[salsa::db]
impl salsa::Database for Database {}

#[salsa::db]
impl Db for Database {
  fn file(&self, path: &Path) -> Option<SourceFile> {
    let file = self.lock_files().by_path.get(path).copied()?;
    (file.status(self) == FileStatus::Text).then_some(file)
  }

  fn load(&self, path: &Path) -> SourceFile {
    let mut table = self.lock_files();
    if let Some(file) = table.by_path.get(path) {
      return *file;
    }
    let (text, status) = read(path);
    let file = SourceFile::new(self, path.to_owned(), text, status, None);
    table.by_path.insert(path.to_owned(), file);
    file
  }

  fn stat(&self, path: &Path) -> PathEntry {
    let mut table = self.lock_files();
    if let Some(entry) = table.entries.get(path) {
      return *entry;
    }
    let status = if table.overlays.contains(path) {
      FileStatus::Text
    } else {
      stat(path)
    };
    let entry = PathEntry::new(self, path.to_owned(), status);
    table.entries.insert(path.to_owned(), entry);
    entry
  }

  fn loaded_files(&self) -> Vec<SourceFile> {
    let table = self.lock_files();
    let mut entries = table
      .by_path
      .iter()
      .map(|(path, file)| (path.clone(), *file))
      .collect::<Vec<_>>();
    drop(table);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
      .into_iter()
      .map(|(_, file)| file)
      .filter(|file| file.status(self) == FileStatus::Text)
      .collect()
  }

  fn settings(&self) -> Settings {
    Settings::get(self)
  }

  fn workspace(&self) -> Arc<[Shard]> {
    Arc::clone(&self.lock_shards())
  }
}
