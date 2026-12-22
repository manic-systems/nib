//! `eval.toml` supplies evaluation results without running Nix. Lint and
//! type fixtures use them for evaluation. The language server also reads
//! option and package details. Paths are relative to the case directory.
//!
//! ```toml
//! stale = false                   # answers from older files
//! modules = ["configuration.nix"] # omit when the module graph is unavailable
//! anonymous = ["flake.nix"]       # files with modules written inside them
//! args = ["inputs"]               # the names of `_module.args`
//! special-args = ["hostName"]     # the names of the `specialArgs`
//!
//! [[options]]
//! path = "services.web.enable"
//! type = "boolean"
//! shape = { kind = "bool" }       # a nib_eval TypeShape
//! description = "Whether to serve."
//! declared = "modules/web.nix:3"
//! renamed = "services.web.on"     # or removed = "message"
//! default = "false"               # the option's detail
//! example = "true"
//! value = "true"
//! definitions = [{ file = "configuration.nix", value = "true" }]
//!
//! [[packages]]
//! name = "hello"
//! alias = false                  # alias-of = "name" when an alias
//! version = "2.12"
//! description = "Says hello."
//! position = "pkgs/hello.nix:4"
//! broken = false
//! insecure = false
//!
//! [rebuild]
//! error = { message = "boom", file = "configuration.nix", line = 2, column = 3 }
//! assertions = [{ message = "x must be set", file = "configuration.nix" }]
//! warnings = [{ message = "y is deprecated" }]
//! ```

use std::{fs, path::Path, sync::Arc};

use nib_analysis::{
  resolve::normalise,
  types::{Evaluation, ModuleArguments},
};
use nib_eval::{
  EvalFailure,
  Position,
  query::{
    diagnostics::{Check, Diagnostics, Toplevel},
    graph::ModuleGraph,
    options::{Declaration, Definition, OptionDetail, OptionInfo, OptionTree, Status, TypeShape},
    packages::{PackageDetail, PackageInfo, PackageName, PackageNames},
  },
  session::Cached,
  snapshot::{Answers, EvalSnapshot, WorkspaceEvaluation},
  target::{Configuration, Origin, Output},
};
use nib_lsp::GivenEvaluation;
use serde::Deserialize;

/// The file holding a case's evaluation answers.
pub const EVAL_TABLE: &str = "eval.toml";

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Table {
  stale:     bool,
  modules:   Option<Vec<String>>,
  anonymous: Vec<String>,
  args:      Option<Vec<String>>,
  #[serde(rename = "special-args")]
  special:   Option<Vec<String>>,
  options:   Vec<OptionEntry>,
  packages:  Vec<PackageEntry>,
  rebuild:   Option<Rebuild>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionEntry {
  path:        String,
  #[serde(rename = "type")]
  type_name:   Option<String>,
  shape:       Option<TypeShape>,
  description: Option<String>,
  default:     Option<String>,
  example:     Option<String>,
  declared:    Option<String>,
  renamed:     Option<String>,
  removed:     Option<String>,
  value:       Option<String>,
  #[serde(default)]
  definitions: Vec<DefinitionEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DefinitionEntry {
  file:  String,
  value: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PackageEntry {
  name:        String,
  #[serde(default)]
  alias:       bool,
  #[serde(rename = "alias-of")]
  alias_of:    Option<String>,
  version:     Option<String>,
  description: Option<String>,
  position:    Option<String>,
  #[serde(default)]
  broken:      bool,
  #[serde(default)]
  insecure:    bool,
  // Some aliases throw when forced.
  throws:      Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Rebuild {
  error:      Option<Report>,
  assertions: Vec<Report>,
  warnings:   Vec<Report>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
  message: String,
  file:    Option<String>,
  line:    Option<u32>,
  column:  Option<u32>,
}

/// Loads `eval.toml`, returning `None` if absent.
pub fn load(dir: &Path) -> Result<Option<Arc<GivenEvaluation>>, String> {
  let path = dir.join(EVAL_TABLE);
  let text = match fs::read_to_string(&path) {
    Ok(text) => text,
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(format!("{}: {error}", path.display())),
  };
  let table =
    toml::from_str::<Table>(&text).map_err(|error| format!("{}: {error}", path.display()))?;
  Ok(Some(Arc::new(given(&normalise(dir), table))))
}

/// Exposes the case's evaluation results to analysis, if present.
pub fn evaluation(dir: &Path) -> Result<Option<Arc<dyn Evaluation>>, String> {
  let dir = normalise(dir);
  Ok(load(&dir)?.map(|given| {
    let configuration = Configuration {
      origin: Origin::Flake {
        output: Output::NixosConfigurations,
      },
      name:   "given".to_owned(),
    };
    let evaluation = EvalSnapshot::new(Some(&dir), configuration, given.answers.clone());
    Arc::new(WorkspaceEvaluation::new(
      vec![Arc::new(evaluation)],
      Arc::default(),
      None,
    )) as Arc<dyn Evaluation>
  }))
}

fn position(dir: &Path, text: &str) -> Position {
  let (file, line) = text
    .rsplit_once(':')
    .and_then(|(file, line)| Some((file, line.parse().ok()?)))
    .unwrap_or((text, 1));
  Position {
    file: dir.join(file),
    line,
    column: 1,
  }
}

impl OptionEntry {
  fn info(&self, dir: &Path) -> OptionInfo {
    let status = match (&self.renamed, &self.removed) {
      (Some(to), _) => Status::Renamed { to: to.clone() },
      (None, Some(message)) => {
        Status::Removed {
          message: message.clone(),
        }
      },
      (None, None) => Status::Current,
    };
    OptionInfo {
      path: self.path.split('.').map(str::to_owned).collect(),
      type_name: self.type_name.clone(),
      shape: self.shape.clone().unwrap_or(TypeShape::Anything),
      description: self.description.clone(),
      declarations: self
        .declared
        .iter()
        .map(|declared| {
          let at = position(dir, declared);
          Declaration {
            file:   at.file,
            line:   Some(at.line),
            column: Some(at.column),
          }
        })
        .collect(),
      truncated: false,
      incomplete: false,
      status,
    }
  }

  fn detail(&self, dir: &Path) -> Option<OptionDetail> {
    let definitions = self.definitions.iter().map(|definition| {
      Definition {
        file:  dir.join(&definition.file),
        value: definition.value.clone(),
      }
    });
    (self.default.is_some()
      || self.example.is_some()
      || self.value.is_some()
      || !self.definitions.is_empty())
    .then(|| {
      OptionDetail {
        default:     self.default.clone(),
        example:     self.example.clone(),
        value:       self.value.clone().map(Ok),
        definitions: Ok(definitions.collect()),
      }
    })
  }
}

impl PackageEntry {
  fn info(&self, dir: &Path) -> Result<PackageInfo, EvalFailure> {
    if let Some(message) = &self.throws {
      return Err(EvalFailure::message(message.clone()));
    }
    Ok(PackageInfo {
      name:                  self
        .version
        .as_ref()
        .map(|version| format!("{}-{version}", self.name)),
      version:               self.version.clone(),
      description:           self.description.clone(),
      position:              self.position.as_deref().map(|text| position(dir, text)),
      attribute_position:    None,
      broken:                self.broken,
      insecure:              self.insecure,
      known_vulnerabilities: Vec::new(),
      unfree:                false,
      available:             None,
    })
  }
}

impl Report {
  fn check(&self, dir: &Path) -> Check {
    Check {
      message:   self.message.clone(),
      file:      self.file.as_ref().map(|file| dir.join(file)),
      mentioned: Vec::new(),
    }
  }

  fn failure(&self, dir: &Path) -> EvalFailure {
    EvalFailure {
      position: self.file.as_ref().map(|file| {
        Position {
          file:   dir.join(file),
          line:   self.line.unwrap_or(1),
          column: self.column.unwrap_or(1),
        }
      }),
      ..EvalFailure::message(self.message.clone())
    }
  }
}

fn given(dir: &Path, table: Table) -> GivenEvaluation {
  let mut given = GivenEvaluation::default();
  given.answers = answers(dir, table, &mut given);
  given
}

fn answers(dir: &Path, table: Table, given: &mut GivenEvaluation) -> Answers {
  let fresh = !table.stale;
  given.options.extend(
    table
      .options
      .iter()
      .filter_map(|entry| Some((entry.path.clone(), entry.detail(dir)?))),
  );
  given.packages.extend(table.packages.iter().map(|entry| {
    (entry.name.clone(), PackageDetail {
      path:  vec![entry.name.clone()],
      value: entry.info(dir),
    })
  }));
  let mut infos = table
    .options
    .iter()
    .map(|entry| entry.info(dir))
    .collect::<Vec<_>>();
  infos.sort_by(|a, b| a.path.cmp(&b.path));
  let mut names = table
    .packages
    .iter()
    .map(|entry| {
      PackageName {
        name:     entry.name.clone(),
        alias:    Some(entry.alias),
        alias_of: entry.alias_of.clone(),
      }
    })
    .collect::<Vec<_>>();
  names.sort_by(|a, b| a.name.cmp(&b.name));
  let files = |files: &[String]| files.iter().map(|file| dir.join(file)).collect();
  let graph = table
    .modules
    .as_ref()
    .map_or(ModuleGraph::Unavailable, |modules| {
      ModuleGraph::Available {
        files:     files(modules),
        anonymous: files(&table.anonymous),
      }
    });
  let checks = |reports: &[Report]| reports.iter().map(|report| report.check(dir)).collect();
  let diagnostics = table.rebuild.as_ref().map(|rebuild| {
    let mut diagnostics = Diagnostics {
      assertions: checks(&rebuild.assertions),
      warnings:   checks(&rebuild.warnings),
      checks:     None,
      toplevel:   rebuild.error.as_ref().map_or(
        Toplevel::Evaluated {
          drv_path: String::new(),
        },
        |error| {
          Toplevel::Failed {
            failure: error.failure(dir),
          }
        },
      ),
      sources:    std::collections::BTreeMap::new(),
    };
    diagnostics.hash_sources(Some(dir));
    diagnostics
  });
  Answers {
    graph:       Some(cached(fresh, graph)),
    arguments:   (table.args.is_some() || table.special.is_some()).then(|| {
      cached(fresh, ModuleArguments {
        args:        table.args.unwrap_or_default().into(),
        special:     table.special.unwrap_or_default().into(),
        parent_args: std::sync::Arc::default(),
      })
    }),
    packages:    (!names.is_empty()).then(|| cached(fresh, PackageNames { names })),
    options:     (!infos.is_empty()).then(|| {
      cached(fresh, OptionTree {
        options:  infos,
        excluded: Vec::new(),
      })
    }),
    diagnostics: diagnostics.map(|value| cached(fresh, value)),
    nested:      Vec::new(),
    instances:   None,
  }
}

// Omitted freshness flags mean the result is current.
fn cached<T>(fresh: bool, value: T) -> Cached<T> {
  Cached {
    value: Arc::new(value),
    fresh,
  }
}
