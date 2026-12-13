use super::prelude::*;
use crate::{
  bash::Command,
  build::Build,
  shell::Script,
  wrapper::{COMMANDS, Position, path_list},
};

define_rule! {
  INVALID_WRAPPER_ARGUMENTS {
    name: "invalid-wrapper-arguments",
    summary: "Invalid wrapper arguments",
    category: Correctness,
    default: Off(Warning),
    check: command(COMMANDS, check),
  }
}

fn check(context: &mut Context<'_>, build: &Build<'_>, script: &Script, cmd: &Command<'_>) {
  let Some(mut pos) = Position::new(build, cmd.name.raw) else {
    return;
  };
  // After an ambiguous expansion the remaining operand positions are unknown.
  if let Err(i) = pos.consume(build, script, &cmd.args) {
    let arg = &cmd.args[i];
    let Some(flag) = script
      .static_text(arg)
      .filter(|s| s.starts_with("--") && s.len() < 80)
    else {
      return;
    };
    let Some(range) = script.literal_range(arg) else {
      return;
    };
    if pos.start == 0 && i < pos.signature.args.len() {
      context.report(
        range,
        format!(
          "Missing {} before `{flag}`",
          pos.signature.args[i..].join(" ")
        ),
      );
      return;
    }
    if i != pos.start + pos.signature.args.len() {
      return;
    }
    let d = context.report(
      range,
      format!("`{}` does not accept `{flag}`", cmd.name.raw),
    );
    let mut nearby = pos
      .options()
      .filter(|s| crate::edit_distance(s.name, flag) == 1);
    if let (Some(s), None) = (nearby.next(), nearby.next()) {
      d.fix(Fix::unsafe_(format!("Use `{}`", s.name), vec![
        TextEdit::replace(range, s.name),
      ]));
    }
    return;
  }
  let Some(active) = pos.active else { return };
  let head = pos.start.checked_sub(1).map_or(&cmd.name, |i| &cmd.args[i]);
  let Some(range) = script.literal_range(head) else {
    return;
  };
  let sig = pos.signature;
  if sig.args.get(1) == Some(&"SEP")
    && active == 2
    && path_list(build, script, &cmd.args[pos.start + 1]) == Some(true)
    && let Some(var) = script.literal_range(&cmd.args[pos.start])
  {
    context
      .report(range, format!("Missing separator in `{}`", sig.label()))
      .fix(Fix::unsafe_("Insert `:` separator", vec![
        TextEdit::insert(var.end(), " :"),
      ]));
  } else {
    context.report(
      range,
      format!(
        "Missing {} in `{}`",
        sig.args[active..].join(" "),
        sig.label()
      ),
    );
  }
}
