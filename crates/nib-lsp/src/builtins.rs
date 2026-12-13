//! Static builtins let diagnostics start before Nix answers. Only the
//! latest resolution can replace them and trigger another lint pass.

use std::sync::Arc;

use crossbeam_channel::{Receiver, Sender};
use nib_analysis::config::EvalSection;
use nib_eval::{Origin, Resolution};

use crate::{
  server,
  worker::{Requests, Tagged, Update, start},
};

/// How the server finds its builtins.
#[derive(Clone, Debug, Default)]
pub enum BuiltinsSource {
  /// Resolve builtins with the Nix binary configured in `[eval]`.
  #[default]
  Resolve,
  /// Use static builtins and honour `[eval] pipe-operators` without running
  /// Nix.
  Static,
  /// Deliver a prepared result through the resolution worker.
  Given(GivenBuiltins),
}

/// A prepared answer for [`BuiltinsSource::Given`].
#[derive(Clone, Debug)]
pub struct GivenBuiltins {
  /// Result of every resolution, including any warning.
  pub resolution: Resolution,
  /// Delay the first result until this channel receives a message or closes.
  pub release:    Option<Receiver<()>>,
}

impl GivenBuiltins {
  /// Supplies `builtins` immediately without a warning or pipe operator
  /// override.
  #[must_use]
  pub const fn detected(builtins: nib_eval::Builtins) -> Self {
    Self {
      resolution: Resolution {
        builtins,
        origin: Origin::Disabled,
        warning: None,
        pipe_operators: None,
      },
      release:    None,
    }
  }
}

pub(crate) type Resolved = Tagged<Resolution>;

pub(crate) struct Builtins {
  current:        Arc<nib_eval::Builtins>,
  pipe_operators: bool,
  source:         BuiltinsSource,
  requests:       Requests,
}

impl Builtins {
  /// Allow pipe operators until resolution says otherwise.
  #[must_use]
  pub(crate) fn new(source: BuiltinsSource) -> Self {
    Self {
      current: Arc::new(nib_eval::static_builtins()),
      pipe_operators: true,
      source,
      requests: Requests::default(),
    }
  }

  #[must_use]
  pub(crate) fn current(&self) -> Arc<nib_eval::Builtins> {
    Arc::clone(&self.current)
  }

  #[must_use]
  pub(crate) const fn pipe_operators(&self) -> bool {
    self.pipe_operators
  }

  /// Resolves once per change to `[eval]`. Static results apply synchronously.
  pub(crate) fn sync(&mut self, section: &EvalSection, sender: &Sender<server::Event>) -> Update {
    let Some(generation) = self.requests.start(section, false) else {
      return Update::default();
    };
    let section = section.clone();
    let task: Box<dyn FnOnce() -> Resolution + Send> = match &mut self.source {
      BuiltinsSource::Static => {
        return self.report(Tagged {
          generation,
          value: Resolution::fixed(&section),
        });
      },
      BuiltinsSource::Resolve => {
        Box::new(move || nib_eval::resolve_builtins(&section, nib_eval::Cache::user().as_ref()))
      },
      BuiltinsSource::Given(given) => {
        let resolution = given.resolution.clone();
        // Only the first answer waits.
        let release = given.release.take();
        Box::new(move || {
          if let Some(release) = release {
            let _ = release.recv();
          }
          resolution
        })
      },
    };
    start(
      "builtins",
      generation,
      task,
      sender,
      server::Event::Builtins,
    )
  }

  /// Ignores results superseded by a configuration change.
  pub(crate) fn report(&mut self, resolved: Resolved) -> Update {
    let mut update = Update::default();
    if !self.requests.is_newest(&resolved) {
      return update;
    }
    let resolution = resolved.value;
    update.warnings.extend(resolution.warning.clone());
    update.messages.push(format!(
      "using {} builtins from {}",
      resolution.builtins.builtins.len(),
      describe(&resolution.origin)
    ));
    let pipe_operators = resolution.pipe_operators_enabled();
    if *self.current != resolution.builtins || self.pipe_operators != pipe_operators {
      self.current = Arc::new(resolution.builtins);
      self.pipe_operators = pipe_operators;
      update.changed = true;
    }
    update
  }
}

fn describe(origin: &Origin) -> String {
  match origin {
    Origin::Detected {
      binary,
      implementation,
      cached,
    } => {
      format!(
        "{} at {}{}",
        implementation.banner,
        binary.display(),
        if *cached { ", cached" } else { "" }
      )
    },
    Origin::Disabled => "a source that did not ask Nix".to_owned(),
    Origin::Fallback => "nib's list".to_owned(),
  }
}
