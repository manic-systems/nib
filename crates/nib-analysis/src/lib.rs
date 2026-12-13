//! Incremental analysis of Nix source.
//!
//! A [`Database`] tracks edits and disk reads by path. Queries share
//! results across revisions until an input they read changes.

pub mod arguments;
pub mod callee;
pub mod config;
mod db;
pub mod flake;
pub mod hash;
pub mod index;
pub mod library;
pub mod live;
pub mod module;
pub mod origin;
pub mod packages;
mod parsing;
pub mod phase;
mod position;
pub mod resolve;
pub mod scope;
pub mod source;
pub mod store;
pub mod string;
pub mod syntax;
pub mod types;
pub mod uses;
pub mod workspace;

pub use db::{
  Database,
  Db,
  FileStatus,
  Inputs,
  LookupEntry,
  MAX_FILE_SIZE,
  PARSER_GLOBALS,
  PathEntry,
  Settings,
  SourceFile,
  TackProject,
  default_builtins,
  default_globals,
  find_file,
};
pub use hash::{Hash, HashAlgorithm, HashEncoding};
pub use live::{Liveness, liveness};
// Rules and the language server work on nixon's tree directly.
pub use nixon;
pub use parsing::{Parsed, line_index, parse};
pub use position::{LineIndex, Position, PositionEncoding};
pub use resolve::{Import, ImportKind, Importer, import_target, importers, imports};
pub use scope::{ScopeMap, scopes};
pub use types::{Type, type_of};
