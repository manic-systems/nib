use nib_analysis::{
  importers,
  index::{literals_naming, shard_of},
  nixon::{
    Element,
    TextRange,
    ast::{Apply, AstNode as _},
  },
  parse,
  resolve::{normalise, unparenthesise},
  syntax::first_significant_token,
};

use crate::Context;

define_rule! {
  UNIMPORTED_FILE {
    name: "unimported-file",
    summary: "File without workspace imports",
    category: DeadCode,
    default: Off(Hint),
    check: file(check),
  }
}

// Directory walkers can import files without naming them individually.
const WALKERS: &[&str] = &[
  "readDir",
  "listFilesRecursive",
  "packagesFromDirectoryRecursive",
  "listFiles",
  "import-tree",
  "haumea",
];

fn check(context: &mut Context<'_>) {
  // A reverse lookup would build every missing shard on the request
  // thread. The server refreshes diagnostics when indexing finishes.
  if !context.indexed {
    return;
  }
  let db = context.db();
  let file = context.file();
  let path = normalise(file.path(db));
  // Without the file in the workspace, nothing can be said about who
  // imports it.
  let in_workspace = db
    .workspace()
    .get(shard_of(file.path(db)))
    .is_some_and(|shard| shard.paths(db).binary_search(file.path(db)).is_ok());
  if nib_analysis::workspace::is_entry_point(&path) || !in_workspace {
    return;
  }
  if !importers(db, file).is_empty() || !literals_naming(db, &path).is_empty() {
    return;
  }
  for directory in path.ancestors().skip(1) {
    for (holder, literal) in literals_naming(db, directory) {
      let parsed = parse(db, holder);
      let passed = parsed
        .root()
        .descendants()
        .filter_map(Element::as_node)
        .filter_map(Apply::cast)
        .any(|call| {
          call
            .function()
            .and_then(|f| nib_analysis::syntax::last_name(f.syntax()))
            .is_some_and(|name| WALKERS.contains(&name.as_str()))
            || call.argument().is_some_and(|arg| {
              nib_analysis::syntax::trimmed_range(unparenthesise(arg.syntax())) == literal.range
            })
        });
      if passed {
        return;
      }
    }
  }
  let range = first_significant_token(context.root())
    .map_or_else(TextRange::default, nib_analysis::nixon::TokenNode::range);
  context.report(range, "file not imported by this workspace");
}
