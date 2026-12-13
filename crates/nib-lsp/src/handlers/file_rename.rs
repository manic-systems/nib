//! Address edits by old URI. Rebase relative literals when either end
//! moves, including directory imports whose `default.nix` moves. Keep
//! absolute paths absolute and update `~/` only for moved targets.
//! Skip unrepresentable paths and follow only the literal in concatenations.

use std::{
  collections::HashMap,
  path::{Component, Path, PathBuf},
};

use gen_lsp_types as lsp;
use nib_analysis::{
  SourceFile,
  index::{literals_under, summary, workspace_index},
  resolve::normalise,
};
use nib_lint::TextEdit;

use crate::{Client, Error, Handler, Snapshot, convert::uri_to_path, ide::paths::is_path_char};

pub(crate) struct WillRenameFiles;

impl Handler for WillRenameFiles {
  type Request = lsp::WillRenameFilesRequest;

  const NEEDS_INDEX: bool = true;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    let filter = |glob: &str, matches| {
      lsp::FileOperationFilter {
        scheme:  Some("file".to_owned()),
        pattern: lsp::FileOperationPattern {
          glob:    glob.to_owned(),
          matches: Some(matches),
          options: None,
        },
      }
    };
    let workspace = capabilities.workspace.get_or_insert({
      lsp::WorkspaceOptions {
        workspace_folders:     None,
        file_operations:       None,
        text_document_content: None,
      }
    });
    workspace
      .file_operations
      .get_or_insert_with(lsp::FileOperationOptions::default)
      .will_rename = Some(lsp::FileOperationRegistrationOptions {
      filters: vec![
        filter("**/*.nix", lsp::FileOperationPatternKind::File),
        filter("**", lsp::FileOperationPatternKind::Folder),
      ],
    });
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::RenameFilesParams,
  ) -> Result<Option<lsp::WorkspaceEdit>, Error> {
    let moves = params
      .files
      .iter()
      .filter_map(|rename| {
        Some(Move {
          old: normalise(&uri_to_path(&rename.old_uri)?),
          new: normalise(&uri_to_path(&rename.new_uri)?),
        })
      })
      .collect::<Vec<_>>();
    let edits = edits(&snapshot, &moves);
    if edits.is_empty() {
      return Ok(None);
    }
    super::file_edits(&snapshot, edits).map(Some)
  }
}

struct Move {
  old: PathBuf,
  new: PathBuf,
}

fn moved(moves: &[Move], path: &Path) -> PathBuf {
  moves
    .iter()
    .find_map(|rename| {
      let rest = path.strip_prefix(&rename.old).ok()?;
      Some(if rest.as_os_str().is_empty() {
        rename.new.clone()
      } else {
        rename.new.join(rest)
      })
    })
    .unwrap_or_else(|| path.to_owned())
}

fn edits(snapshot: &Snapshot, moves: &[Move]) -> HashMap<SourceFile, Vec<TextEdit>> {
  let db = &snapshot.db;
  // The literals to look at: those naming a moved path, those importing a
  // directory whose `default.nix` moves, and those inside moved files.
  let mut candidates = Vec::new();
  for rename in moves {
    candidates.extend(literals_under(db, &rename.old));
    if rename
      .old
      .file_name()
      .is_some_and(|name| name == "default.nix")
      && let Some(directory) = rename.old.parent()
    {
      candidates.extend(
        literals_under(db, directory)
          .into_iter()
          .filter(|(file, literal)| {
            literal.path == directory
              && summary(db, *file)
                .imports
                .iter()
                .any(|import| import.range == literal.range)
          }),
      );
    }
  }
  for index in workspace_index(db) {
    for (file, summary) in &index.files {
      let path = file.path(db);
      if moves.iter().any(|rename| path.starts_with(&rename.old)) {
        candidates.extend(summary.paths.iter().map(|literal| (*file, literal.clone())));
      }
    }
  }
  let mut edits = HashMap::<SourceFile, Vec<TextEdit>>::new();
  for (file, literal) in candidates {
    let text = file.text(db);
    let Some(original) = text.get(literal.range.start().as_usize()..literal.range.end().as_usize())
    else {
      continue;
    };
    let from = moved(moves, file.path(db));
    let mut target = moved(moves, &literal.path);
    // An import of `./dir` reads `dir/default.nix`: it follows that file.
    let import = summary(db, file)
      .imports
      .iter()
      .any(|import| import.range == literal.range);
    let default = moves.iter().find(|rename| {
      rename.old.parent() == Some(literal.path.as_path())
        && rename
          .old
          .file_name()
          .is_some_and(|name| name == "default.nix")
    });
    if import
      && target == literal.path
      && let Some(rename) = default
    {
      target = match rename.new.parent() {
        Some(parent) if rename.new.ends_with("default.nix") => parent.to_owned(),
        _ => rename.new.clone(),
      };
    }
    let Some(directory) = from.parent() else {
      continue;
    };
    // A literal still naming its target from where its file goes stays.
    if nib_analysis::resolve::resolve_literal(original, directory).as_deref()
      == Some(target.as_path())
    {
      continue;
    }
    let Some(written) = write_literal(original, directory, &target) else {
      continue;
    };
    if written != original {
      let list = edits.entry(file).or_default();
      if !list.iter().any(|edit| edit.range == literal.range) {
        list.push(TextEdit::replace(literal.range, written));
      }
    }
  }
  for list in edits.values_mut() {
    list.sort_by_key(|edit| edit.range.start());
  }
  edits
}

/// Preserves the original path style when `target` can be written as a literal.
fn write_literal(original: &str, directory: &Path, target: &Path) -> Option<String> {
  let written = if original.starts_with('/') {
    target.display().to_string()
  } else if let Some(rest) = original.strip_prefix("~/") {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    match target.strip_prefix(&home) {
      Ok(relative) => format!("~/{}", relative.display()),
      // The target left the home directory; the literal stays when it still
      // names it.
      Err(_) if home.join(rest) == target => original.to_owned(),
      Err(_) => target.display().to_string(),
    }
  } else {
    relative_literal(directory, target)?
  };
  written.chars().all(is_path_char).then_some(written)
}

/// Returns the relative path literal from `directory` to `target`: `./x`,
/// `../x`, or `./.` for the directory itself.
fn relative_literal(directory: &Path, target: &Path) -> Option<String> {
  let from = directory.components().collect::<Vec<_>>();
  let to = target.components().collect::<Vec<_>>();
  let common = from
    .iter()
    .zip(&to)
    .take_while(|(left, right)| left == right)
    .count();
  if common == 0
    || from[common..]
      .iter()
      .any(|part| !matches!(part, Component::Normal(_)))
  {
    return None;
  }
  let ups = from.len() - common;
  let rest = to[common..]
    .iter()
    .map(|part| part.as_os_str().to_str())
    .collect::<Option<Vec<_>>>()?
    .join("/");
  Some(match (ups, rest.is_empty()) {
    (0, true) => "./.".to_owned(),
    (0, false) => format!("./{rest}"),
    (ups, true) => vec![".."; ups].join("/"),
    (ups, false) => format!("{}/{rest}", vec![".."; ups].join("/")),
  })
}
