//! Discover inputs of each folder's project on startup and when folders,
//! watched input files or `[eval]` change. Only the latest discovery updates
//! analysis.

use std::{
  collections::HashSet,
  path::{Path, PathBuf},
  sync::Arc,
};

use crossbeam_channel::Sender;
use nib_config::EvalSection;
use nib_eval::{Discovery, InputSource, NixUse, Reason};

use crate::{
  handlers::code_action::fetch_input,
  server,
  worker::{Question, Requests, Tagged, Update, start},
};

/// How the server finds its inputs.
#[derive(Clone, Debug, Default)]
pub enum InputsSource {
  /// Discover inputs from lock files, tack pins and Nix lookup paths.
  #[default]
  Discover,
  /// Skip discovery and use no inputs.
  None,
  /// Deliver the same prepared discovery for every project.
  Given(Box<Discovery>),
}

/// Discoveries by project root in workspace order, including unresolved inputs.
pub(crate) type Found = Arc<[(PathBuf, Discovery)]>;

pub(crate) type Discovered = Tagged<Found>;

pub(crate) struct Inputs {
  found:    Found,
  table:    nib_analysis::Inputs,
  source:   InputsSource,
  requests: Requests,
  /// The roots the newest request was made for.
  roots:    Vec<PathBuf>,
  /// The folders and missing store paths the user was asked about.
  asked:    HashSet<(PathBuf, Vec<PathBuf>)>,
}

impl Inputs {
  #[must_use]
  pub(crate) fn new(source: InputsSource) -> Self {
    Self {
      found: Arc::default(),
      table: nib_analysis::Inputs::default(),
      source,
      requests: Requests::default(),
      roots: Vec::new(),
      asked: HashSet::new(),
    }
  }

  #[must_use]
  pub(crate) fn found(&self) -> Found {
    Arc::clone(&self.found)
  }

  #[must_use]
  pub(crate) fn table(&self) -> nib_analysis::Inputs {
    self.table.clone()
  }

  /// Reuse the last request for unchanged `roots` and `[eval]` unless forced by
  /// a file change.
  pub(crate) fn sync(
    &mut self,
    roots: Vec<PathBuf>,
    section: &EvalSection,
    force: bool,
    sender: &Sender<server::Event>,
  ) -> Update {
    let force = force || self.roots != roots;
    let Some(generation) = self.requests.start(section, force) else {
      return Update::default();
    };
    self.roots.clone_from(&roots);
    let given = match &self.source {
      InputsSource::None => return Update::default(),
      InputsSource::Discover => None,
      InputsSource::Given(discovery) => Some((**discovery).clone()),
    };
    let section = section.clone();
    let work = move || {
      let cache = nib_eval::Cache::user();
      roots
        .into_iter()
        .map(|root| {
          let discovery = given
            .clone()
            .unwrap_or_else(|| nib_eval::discover_inputs(&root, &section, cache.as_ref()));
          (root, discovery)
        })
        .collect()
    };
    start("inputs", generation, work, sender, server::Event::Inputs)
  }

  /// Discard stale results before updating the table or prompting.
  pub(crate) fn report(&mut self, discovered: Discovered) -> Update {
    let mut update = Update::default();
    if !self.requests.is_newest(&discovered) {
      return update;
    }
    for (folder, discovery) in discovered.value.iter() {
      update.warnings.extend(discovery.warnings.iter().cloned());
      update.messages.push(describe(folder, discovery));
      update
        .questions
        .extend(self.ask_to_fetch(folder, discovery));
    }
    let mut table = nib_analysis::Inputs::default();
    for (folder, discovery) in discovered.value.iter() {
      table.extend(discovery.analysis_inputs(folder));
    }
    self.found = discovered.value;
    if self.table != table {
      self.table = table;
      update.changed = true;
    }
    update
  }

  /// With evaluation enabled, offer to fetch missing locked inputs once
  /// per folder and set of missing store paths.
  fn ask_to_fetch(&mut self, folder: &Path, discovery: &Discovery) -> Option<Question> {
    if discovery.source != InputSource::Flake || discovery.nix == NixUse::Disabled {
      return None;
    }
    let (names, mut paths): (Vec<_>, Vec<_>) = discovery
      .unresolved
      .iter()
      .filter_map(|entry| {
        match &entry.reason {
          Reason::NotFetched { store_path } => Some((entry.name.clone(), store_path.clone())),
          _ => None,
        }
      })
      .unzip();
    paths.sort_unstable();
    if names.is_empty() || !self.asked.insert((folder.to_owned(), paths)) {
      return None;
    }
    let message = format!(
      "{}: missing flake input{} in the Nix store: {}",
      folder.display(),
      if names.len() == 1 { "" } else { "s" },
      names.join(", ")
    );
    Some(Question {
      message,
      actions: vec![fetch_input::command(
        "Fetch inputs".to_owned(),
        folder,
        names,
      )],
    })
  }
}

fn describe(folder: &Path, discovery: &Discovery) -> String {
  let mut names = discovery
    .inputs
    .keys()
    .filter(|name| name.as_str() != "self")
    .map(String::as_str)
    .collect::<Vec<_>>();
  names.sort_unstable();
  let mut message = format!(
    "inputs of {} from {:?}: {}; {} lookup path entries",
    folder.display(),
    discovery.source,
    if names.is_empty() {
      "none".to_owned()
    } else {
      names.join(", ")
    },
    discovery.lookup_path.len()
  );
  if !discovery.unresolved.is_empty() {
    let unresolved = discovery
      .unresolved
      .iter()
      .map(|entry| format!("{} ({})", entry.name, entry.reason))
      .collect::<Vec<_>>();
    message.push_str("; unresolved: ");
    message.push_str(&unresolved.join(", "));
  }
  message
}
