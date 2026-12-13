//! Derivation and command checks share one lazy build analysis per call.

use nib_analysis::{
  callee::Derivation,
  nixon::{
    Node,
    ast::{Apply, AstNode as _},
  },
};

use crate::{
  Context,
  RuleMeta,
  bash::Command,
  build::Build,
  rules::shellcheck::{self, Job},
  shell::Script,
};

pub(crate) type DerivationCheck = for<'a> fn(&mut Context<'a>, &Build<'a>);
pub(crate) type CommandCheck = fn(&mut Context<'_>, &Build<'_>, &Script, &Command<'_>);

pub(crate) struct CommandRule {
  pub meta:  &'static RuleMeta,
  pub names: &'static [&'static str],
  pub check: CommandCheck,
}

#[derive(Default)]
pub(crate) struct PackageChecks {
  pub derivations: Vec<(&'static RuleMeta, DerivationCheck)>,
  pub commands:    Vec<CommandRule>,
  pub shellcheck:  Option<Vec<Job>>,
}

impl PackageChecks {
  pub(crate) const fn enabled(&self) -> bool {
    self.shellcheck.is_some() || !self.derivations.is_empty() || !self.commands.is_empty()
  }

  pub(crate) fn visit<'a>(&mut self, context: &mut Context<'a>, node: Node<'a, 'a>) {
    let Some(drv) = Apply::cast(node)
      .and_then(|call| Derivation::resolve(context.db, context.file, call, context.parsed))
    else {
      return;
    };
    let build = Build::new(
      context.db,
      context.file,
      context.parsed,
      context.scopes,
      drv,
    );
    for &(meta, check) in &self.derivations {
      context.rule = meta;
      check(context, &build);
    }
    if self.shellcheck.is_none() && self.commands.is_empty() {
      return;
    }
    for body in build.bodies() {
      let Some(script) = body.script() else {
        continue;
      };
      if self
        .commands
        .iter()
        .any(|rule| rule.names.iter().any(|name| script.text.contains(name)))
      {
        self.visit_commands(context, &build, script);
      }
    }
    if let Some(jobs) = &mut self.shellcheck
      && !build.bodies().is_empty()
    {
      let env = shellcheck::Environment::load(build.hooks(), drv);
      jobs.extend(
        build
          .into_bodies()
          .into_iter()
          .filter_map(crate::build::Body::into_script)
          .map(|script| env.job(script)),
      );
    }
  }

  fn visit_commands(&self, context: &mut Context<'_>, build: &Build<'_>, script: &Script) {
    let Some(commands) = script.commands() else {
      return;
    };
    for cmd in &commands {
      let name = cmd.name.raw;
      if script.literal_range(&cmd.name).is_none() {
        continue;
      }
      for rule in &self.commands {
        if rule.names.contains(&name) {
          context.rule = rule.meta;
          (rule.check)(context, build, script, cmd);
        }
      }
    }
  }
}
