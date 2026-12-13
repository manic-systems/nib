//! Each `=== name` starts a case. Each `//- path` starts a file within it.
//! Case names must be unique single directory names. File paths must be
//! unique within a case, relative, and use `/`. Subdirectories are allowed.
//!
//! All text up to the next header belongs to the file, including blank
//! lines. Adjacent headers can denote an empty file. Nonempty files must
//! end in a newline. There is no escape for a line starting with
//! [`CASE_HEADER`] or [`FILE_HEADER`].
//!
//! ```text
//! === simple
//! //- default.nix
//! let in 1
//! //- expected.snap
//! -- default.nix
//! ```

use std::{
  fs,
  path::{Component, Path},
};

/// The extension of fixture files.
pub const EXTENSION: &str = "txt";

/// Prefix for a case name.
pub const CASE_HEADER: &str = "=== ";

/// Prefix for a case-relative file path.
pub const FILE_HEADER: &str = "//- ";

/// A case in fixture order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Entry {
  pub name:  String,
  /// Relative paths and contents in file order.
  pub files: Vec<(String, String)>,
}

impl Entry {
  /// Looks up a file by its exact path.
  #[must_use]
  pub fn file(&self, path: &str) -> Option<&str> {
    self
      .files
      .iter()
      .find(|(name, _)| name == path)
      .map(|(_, text)| text.as_str())
  }

  /// Replaces an existing file in place or appends a new one.
  pub fn set_file(&mut self, path: &str, text: &str) {
    match self.files.iter_mut().find(|(name, _)| name == path) {
      Some((_, existing)) => text.clone_into(existing),
      None => self.files.push((path.to_owned(), text.to_owned())),
    }
  }

  /// Writes every file below `dir`, creating directories.
  pub fn write(&self, dir: &Path) -> Result<(), String> {
    for (path, text) in &self.files {
      let target = dir.join(path);
      if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
      }
      fs::write(&target, text).map_err(|error| format!("{}: {error}", target.display()))?;
    }
    Ok(())
  }
}

/// Parses cases in order, rejecting invalid headers, duplicate names and text
/// outside files.
pub fn parse(text: &str) -> Result<Vec<Entry>, String> {
  let mut entries = Vec::<Entry>::new();
  for (number, line) in text.split_inclusive('\n').enumerate() {
    let failed = |message: String| format!("line {}: {message}", number + 1);
    let header = line.strip_suffix('\n').unwrap_or(line);
    if let Some(name) = header.strip_prefix(CASE_HEADER) {
      if !is_name(name) {
        return Err(failed(format!("`{name}` is not a valid case name")));
      }
      if entries.iter().any(|entry| entry.name == name) {
        return Err(failed(format!("case `{name}` appears twice")));
      }
      entries.push(Entry {
        name:  name.to_owned(),
        files: Vec::new(),
      });
    } else if let Some(path) = header.strip_prefix(FILE_HEADER) {
      let entry = entries
        .last_mut()
        .ok_or_else(|| failed("a file before any case".to_owned()))?;
      if !is_relative(path) {
        return Err(failed(format!("`{path}` is not a relative path")));
      }
      if entry.file(path).is_some() {
        return Err(failed(format!("file `{path}` appears twice")));
      }
      entry.files.push((path.to_owned(), String::new()));
    } else {
      let file = entries
        .last_mut()
        .and_then(|entry| entry.files.last_mut())
        .ok_or_else(|| failed("text before any file".to_owned()))?;
      file.1.push_str(line);
    }
  }
  if let Some((path, _)) = entries
    .iter()
    .flat_map(|entry| &entry.files)
    .find(|(_, text)| !text.is_empty() && !text.ends_with('\n'))
  {
    return Err(format!("`{path}` does not end with a newline"));
  }
  Ok(entries)
}

/// Writes cases in order. Checks file contents for missing final newlines
/// and header collisions. Callers supply valid, unique names and paths.
pub fn print(entries: &[Entry]) -> Result<String, String> {
  let mut output = String::new();
  for entry in entries {
    output.push_str(CASE_HEADER);
    output.push_str(&entry.name);
    output.push('\n');
    for (path, text) in &entry.files {
      let place = format!("{}: {path}", entry.name);
      if !text.is_empty() && !text.ends_with('\n') {
        return Err(format!("{place}: the text does not end with a newline"));
      }
      if let Some(line) = text
        .lines()
        .find(|line| line.starts_with(CASE_HEADER) || line.starts_with(FILE_HEADER))
      {
        return Err(format!("{place}: the line `{line}` would start a section"));
      }
      output.push_str(FILE_HEADER);
      output.push_str(path);
      output.push('\n');
      output.push_str(text);
    }
  }
  Ok(output)
}

/// Replaces or adds `path` in an existing case and rewrites the fixture.
pub fn update(fixture: &Path, name: &str, path: &str, text: &str) -> Result<(), String> {
  let failed = |error: &dyn std::fmt::Display| format!("{}: {error}", fixture.display());
  let source = fs::read_to_string(fixture).map_err(|error| failed(&error))?;
  let mut entries = parse(&source).map_err(|error| failed(&error))?;
  let entry = entries
    .iter_mut()
    .find(|entry| entry.name == name)
    .ok_or_else(|| failed(&format!("no case `{name}`")))?;
  entry.set_file(path, text);
  let printed = print(&entries).map_err(|error| failed(&error))?;
  fs::write(fixture, printed).map_err(|error| failed(&error))
}

fn is_name(name: &str) -> bool {
  is_relative(name) && !name.contains('/')
}

fn is_relative(path: &str) -> bool {
  !path.is_empty()
    && !path.contains('\\')
    && Path::new(path)
      .components()
      .all(|component| matches!(component, Component::Normal(_)))
}
