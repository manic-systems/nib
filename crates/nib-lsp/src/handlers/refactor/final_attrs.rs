use nib_analysis::{
  nixon::{
    SyntaxKind,
    ast::{Apply, AstNode as _, AttributeSet},
  },
  syntax::trimmed_range,
};

use super::{Refactoring, Request};
use crate::ide::cursor::best_token;

pub(super) fn offer(
  db: &dyn nib_analysis::Db,
  file: nib_analysis::SourceFile,
  request: &Request<'_>,
) -> Option<Refactoring> {
  let apply = call_at(request)?;
  let parsed = &request.analysis.parsed;
  let builder = nib_analysis::callee::Derivation::resolve(db, file, apply, parsed)?;
  let (_, fix) = nib_lint::final_attrs_fix(builder, request.map(), parsed)?;
  Some(Refactoring::new(
    fix.title,
    gen_lsp_types::CodeActionKind::RefactorRewrite,
    fix.edits,
  ))
}

/// Accept the callee or `rec`. The shared rewrite checks the argument.
/// Switching to `finalAttrs` lets overrides see final values.
fn call_at<'a>(request: &Request<'a>) -> Option<Apply<'a, 'a>> {
  let token = best_token(&request.analysis.parsed, request.range.start())?;
  if token.kind() == SyntaxKind::RecKeyword {
    let set = AttributeSet::cast(token.parent())?;
    return nib_analysis::callee::call_of_set(set);
  }
  let apply = token.ancestors().find_map(|node| {
    let apply = Apply::cast(node.parent()?)?;
    (apply.syntax().child_nodes().next() == Some(node)).then_some(apply)
  })?;
  let callee = apply.syntax().child_nodes().next()?;
  if !trimmed_range(callee).contains_range(request.range) {
    return None;
  }
  Some(apply)
}
