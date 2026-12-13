//! Follow literal `setupHook` paths and hooks added by `extendMkDerivation`.
use std::path::Path;

use nib_analysis::{
  Db,
  FileStatus,
  callee,
  nixon::ast::{Apply, AstNode as _, Binding, Expression},
  packages,
  parse,
  phase,
  resolve::unparenthesise,
  syntax,
};

use super::Model;
use crate::build::{Build, Flag};

impl Model {
  pub(super) fn package_hook(&mut self, db: &dyn Db, root: &Path, name: &str) {
    let path = packages::by_name(root, name);
    let Some(dir) = path.parent() else { return };
    // Avoid parsing every dependency. A sibling script is only a lead,
    // and must actually be supplied by the returned derivation.
    let script = dir.join("setup-hook.sh");
    if db.stat(&script).status(db) != FileStatus::Text {
      return;
    }
    let file = db.load(&path);
    let parsed = parse(db, file);
    if let Some(drv) = packages::returned(db, file, &parsed)
      && let Some(expr) = callee::binding(drv.attrs, "setupHook").and_then(Binding::value)
      && let Some(source) = hook_source(expr)
      && source.syntax().text().trim() == "./setup-hook.sh"
    {
      self.add(db, &script);
    }
  }

  pub(super) fn builder_hooks(&mut self, db: &dyn Db, build: &Build<'_>, path: &Path) {
    let Some(dir) = path.parent() else { return };
    let Some(registry) = dir
      .ancestors()
      .take(2)
      .map(|base| base.join("hooks/default.nix"))
      .find(|file| db.stat(file).status(db) == FileStatus::Text)
    else {
      return;
    };
    let parsed = parse(db, db.load(path));
    let Some(inputs) = callee::returned_call(&parsed)
      .and_then(Apply::argument)
      .and_then(callee::arguments)
      .and_then(|set| callee::binding(set, "extendDrvArgs"))
      .and_then(Binding::value)
      .and_then(callee::arguments)
      .and_then(|set| callee::binding(set, phase::BUILD.native))
      .and_then(Binding::value)
    else {
      return;
    };
    for item in phase::items(inputs) {
      if let Some(name) = input_name(build, item).filter(|n| n.ends_with("Hook"))
        && let Some((script, _)) = super::hook_source(db, db.load(&registry), Some(name))
      {
        self.add(db, &script);
      }
    }
  }
}

fn hook_source<'a>(expr: Expression<'a, 'a>) -> Option<Expression<'a, 'a>> {
  let Expression::Apply(call) = expr else {
    return Some(expr);
  };
  let Expression::Apply(inner) = call.function()? else {
    return None;
  };
  (syntax::last_name(inner.function()?.syntax())? == "replaceVars").then_some(inner.argument()?)
}

// Only choose a conditional input when the actual argument or its
// checkout-local default is a known boolean.
fn input_name<'a>(build: &Build<'_>, item: Expression<'a, 'a>) -> Option<&'a str> {
  let mut node = unparenthesise(item.syntax());
  if let Expression::IfThenElse(branch) = Expression::cast(node)? {
    let key = syntax::identifier_reference(branch.condition()?.syntax())?.text();
    if !build.drv.declares(key) {
      return None;
    }
    node = match build.flag(key) {
      Flag::Default(true) | Flag::Explicit(true) => branch.then_branch()?,
      Flag::Default(false) | Flag::Explicit(false) => branch.else_branch()?,
      Flag::Unknown => return None,
    }
    .syntax();
  }
  Some(syntax::identifier_reference(node)?.text())
}
