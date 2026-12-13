use nib_analysis::{
  callee::binding,
  nixon::ast::{AstNode as _, Binding, Expression},
  syntax::{plain_string, quote},
};

use crate::{Context, Fix, TextEdit, edit::trimmed_range, rules::support::lib_function};

define_rule! {
  MANUAL_CMAKE_FLAG {
    name: "manual-cmake-flag",
    summary: "CMake flag with a Nixpkgs helper",
    category: Style,
    default: Off(Hint),
    check: derivation(check),
  }
}

fn check<'a>(context: &mut Context<'a>, build: &crate::build::Build<'a>) {
  let drv = build.drv;
  let Some(Expression::List(list)) = binding(drv.attrs, "cmakeFlags").and_then(Binding::value)
  else {
    return;
  };
  let map = context.scopes();
  let scope = map.scope_at(trimmed_range(list.syntax()).start());
  for item in list.items() {
    let Expression::String(string) = item else {
      continue;
    };
    let Some(flag) = plain_string(string) else {
      continue;
    };
    let Some((helper, args)) = rewrite(&flag) else {
      continue;
    };
    if helper == "cmakeBool"
      && ["true", "false"]
        .iter()
        .any(|name| map.lookup(scope, name).is_some())
    {
      continue;
    }
    let range = trimmed_range(string.syntax());
    let Some(callee) = lib_function(context, list.syntax(), helper) else {
      continue;
    };
    let replacement = format!("({callee} {args})");
    let title = format!("Use `{callee}`");
    context
      .report(range, format!("use `{callee}` for this flag"))
      .fix(Fix::unsafe_(title, vec![TextEdit::replace(
        range,
        replacement,
      )]));
  }
}

fn rewrite(flag: &str) -> Option<(&'static str, String)> {
  let (key, setting) = flag.strip_prefix("-D")?.split_once(':')?;
  if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
    return None;
  }
  let (helper, value) = match setting {
    "BOOL=TRUE" => ("cmakeBool", "true".to_owned()),
    "BOOL=FALSE" => ("cmakeBool", "false".to_owned()),
    other => ("cmakeFeature", quote(other.strip_prefix("STRING=")?)),
  };
  Some((helper, format!("{} {value}", quote(key))))
}
