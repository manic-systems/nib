//! `tests/fixtures/types.txt` snapshots root types and static imports for
//! top-level Nix files, then `type` markers and reverse imports across all
//! files, including subdirectories. A marker selects the innermost expression
//! covering its carets. Attribute definitions appear as `file:line:column`.
//!
//! With `NIB_TEST_EVAL=1`, `type eval` evaluates a closed expression in its
//! file's directory using `nix-instantiate --eval --strict --json`. The
//! result must satisfy [`inhabits`] for the inferred type.
//!
//! `inputs.toml` maps flake and lookup path names to case-relative directories.
//! For a tack project, use `[tack]` with `dir` and `[tack.pins]` instead.
//! Optional `eval.toml` answers supply types for `config` and `pkgs`.

use std::{
  collections::BTreeMap,
  fmt::Write as _,
  fs,
  path::{Path, PathBuf},
  process::Command,
};

use nib_analysis::{
  Database,
  Db as _,
  Inputs,
  PositionEncoding,
  importers,
  imports,
  line_index,
  resolve::{normalise, resolve_import},
  types::{
    Field,
    Limits,
    Rest,
    Site,
    Type,
    expression_at,
    file_type,
    parameter_of,
    result_of,
    show as show_inline,
    type_at,
  },
};

use crate::{Case, Options, Rendered, Skip, carets::markers, nix_files, relative_path};

/// Fixture group for type inference.
pub const TYPE_FIXTURES: &str = "types";

/// Case-relative input mappings.
pub const INPUTS: &str = "inputs.toml";

// Bound expansion of recursive types.
const DEPTH: usize = 5;

/// Renders the case, checking `type eval` markers when `options.eval` is set.
pub fn render_case(case: &Case, options: Options) -> Result<Rendered, Skip> {
  Ok(Rendered {
    snapshot:   render(&case.dir, options.eval).map_err(Skip::Broken)?,
    violations: Vec::new(),
  })
}

/// Snapshots types and imports in `dir`, optionally checking marked expressions
/// with Nix.
pub fn render(dir: &Path, eval: bool) -> Result<String, String> {
  let dir = normalise(dir);
  let mut db = Database::new();
  db.set_inputs(inputs(&dir)?);
  db.set_evaluation(crate::evaluated::evaluation(&dir)?);
  let files = nix_files(&dir).map_err(|error| format!("reading files: {error}"))?;
  let mut output = String::new();
  for path in &files {
    if path.parent() != Some(dir.as_path()) {
      continue;
    }
    let relative = relative_path(&dir, path);
    let file = db.load(path);
    let _ = writeln!(output, "-- {relative}");
    let _ = writeln!(output, "{}", show(&db, &dir, &file_type(&db, file), 0));
    for import in imports(&db, file).iter() {
      let source = &file.text(&db)[import.range.start().as_usize()..import.range.end().as_usize()];
      let target = resolve_import(&db, &import.path).map_or_else(
        || "unknown".to_owned(),
        |target| relative_path(&dir, target.path(&db)),
      );
      let _ = writeln!(output, "imports {:?} {source} -> {target}", import.kind);
    }
  }
  let mut failures = Vec::new();
  for path in &files {
    let relative = relative_path(&dir, path);
    let file = db.load(path);
    let text = file.text(&db);
    for marker in markers(&relative, &text)? {
      if marker.name != "type" {
        return Err(format!("{relative}: unknown marker `{}`", marker.name));
      }
      let range = nib_analysis::nixon::TextRange::new(marker.start, marker.end);
      let ty = type_at(&db, file, range);
      let _ = writeln!(
        output,
        "-- {relative}:{}:{} type",
        marker.line + 1,
        column(&text, marker.start)
      );
      let _ = writeln!(output, "{}", show(&db, &dir, &ty, 0));
      match marker.argument.as_deref() {
        None => {},
        Some("eval") => {
          if eval {
            let expression = expression_at(&db, file, range)
              .and_then(|expr| {
                let parsed = nib_analysis::parse(&db, expr.file);
                let node = parsed.document().element(expr.node)?.as_node()?;
                let range = nib_analysis::syntax::trimmed_range(node);
                Some(text[range.start().as_usize()..range.end().as_usize()].to_owned())
              })
              .unwrap_or_default();
            let place = format!("{relative}:{}", marker.line + 1);
            if let Err(error) = check(&db, &expression, &ty, path) {
              failures.push(format!("{place}: {error}"));
            }
          }
        },
        Some(other) => {
          return Err(format!("{relative}: unknown argument `{other}`"));
        },
      }
    }
  }
  if !failures.is_empty() {
    return Err(failures.join("\n"));
  }
  if output.is_empty() {
    return Err("the case has no .nix files".to_owned());
  }
  // Reverse imports need the entire workspace, including nested files.
  db.set_workspace(files.iter().cloned());
  for path in &files {
    let file = db.load(path);
    for importer in importers(&db, file) {
      let text = importer.file.text(&db);
      let range = importer.import.range;
      let _ = writeln!(
        output,
        "{} is imported by {} ({:?} {})",
        relative_path(&dir, path),
        relative_path(&dir, importer.file.path(&db)),
        importer.import.kind,
        &text[range.start().as_usize()..range.end().as_usize()],
      );
    }
  }
  Ok(output)
}

fn check(db: &Database, expression: &str, ty: &Type, path: &Path) -> Result<(), String> {
  let output = Command::new("nix-instantiate")
    .args(["--eval", "--strict", "--json", "-E"])
    .arg(expression)
    .current_dir(path.parent().unwrap_or(path))
    .output()
    .map_err(|error| format!("running nix-instantiate: {error}"))?;
  if !output.status.success() {
    return Err(format!(
      "nix-instantiate failed: {}",
      String::from_utf8_lossy(&output.stderr).trim()
    ));
  }
  let value = serde_json::from_slice::<serde_json::Value>(&output.stdout)
    .map_err(|error| format!("reading the value: {error}"))?;
  if inhabits(db, &value, ty, DEPTH * 2) {
    Ok(())
  } else {
    Err(format!(
      "{value} does not inhabit {}",
      show_inline(db, ty, Limits::DEFAULT)
    ))
  }
}

/// Checks a JSON value against `ty` down to `depth` levels. Deeper values pass
/// unchecked. JSON represents paths as strings and may print floats as
/// integers.
#[must_use]
pub fn inhabits(db: &Database, value: &serde_json::Value, ty: &Type, depth: usize) -> bool {
  let Some(depth) = depth.checked_sub(1) else {
    return true;
  };
  match ty {
    Type::Unknown | Type::Var(_) => true,
    // A function has no JSON form, and nothing is `Never`.
    Type::Function(_) | Type::Never => false,
    Type::Bool => value.is_boolean(),
    Type::Int => value.is_i64() || value.is_u64(),
    Type::Float => value.is_number(),
    Type::String | Type::Path => value.is_string(),
    Type::Null => value.is_null(),
    Type::List(element) => {
      value
        .as_array()
        .is_some_and(|items| items.iter().all(|item| inhabits(db, item, element, depth)))
    },
    Type::Attrs(attrs) => {
      let Some(object) = value.as_object() else {
        return false;
      };
      let fields = attrs.fields.iter().all(|(name, field)| {
        object.get(name).map_or(field.optional, |value| {
          inhabits(db, value, &field.ty(db), depth)
        })
      });
      let rest = object
        .iter()
        .filter(|(name, _)| !attrs.fields.contains_key(name.as_str()))
        .all(|(_, value)| {
          match &attrs.rest {
            Rest::Closed => false,
            Rest::Open => true,
            Rest::Values(ty) => inhabits(db, value, ty, depth),
          }
        });
      fields && rest
    },
    Type::Union(members) => {
      members
        .iter()
        .any(|member| inhabits(db, value, member, depth + 1))
    },
  }
}

#[derive(serde::Deserialize)]
struct InputsFile {
  tack:  Option<crate::carets::TackOptions>,
  #[serde(flatten)]
  named: BTreeMap<String, PathBuf>,
}

fn inputs(dir: &Path) -> Result<Inputs, String> {
  let Ok(text) = fs::read_to_string(dir.join(INPUTS)) else {
    return Ok(Inputs::default());
  };
  let file = toml::from_str::<InputsFile>(&text).map_err(|error| format!("{INPUTS}: {error}"))?;
  let mut discovery = crate::carets::flake_inputs(dir, &file.named);
  discovery.tack = file.tack.map(|tack| tack.resolve(dir));
  Ok(discovery.analysis_inputs(dir))
}

fn column(text: &str, offset: nib_analysis::nixon::TextSize) -> u32 {
  let index = nib_analysis::LineIndex::new(text);
  index
    .position(text, offset, PositionEncoding::Utf32)
    .character
    + 1
}

fn show_site(db: &Database, dir: &Path, site: Site) -> String {
  let text = site.file.text(db);
  let position =
    line_index(db, site.file).position(&text, site.name_range.start(), PositionEncoding::Utf32);
  format!(
    "{}:{}:{}",
    relative_path(dir, site.file.path(db)),
    position.line + 1,
    position.character + 1
  )
}

fn show(db: &Database, dir: &Path, ty: &Type, depth: usize) -> String {
  if depth > DEPTH {
    return "…".to_owned();
  }
  let indent = "  ".repeat(depth + 1);
  let closing = "  ".repeat(depth);
  match ty {
    Type::Attrs(attrs) if !attrs.fields.is_empty() => {
      let mut text = String::from("{\n");
      for (name, field) in &attrs.fields {
        let _ = writeln!(
          text,
          "{indent}{}{} :: {};{}",
          field_name(name),
          if field.optional { "?" } else { "" },
          show(db, dir, &field.ty(db), depth + 1),
          sites(db, dir, field)
        );
      }
      match &attrs.rest {
        Rest::Closed => {},
        Rest::Open => {
          let _ = writeln!(text, "{indent}...");
        },
        Rest::Values(rest) => {
          let _ = writeln!(
            text,
            "{indent}[String] :: {};",
            show(db, dir, rest, depth + 1)
          );
        },
      }
      let _ = write!(text, "{closing}}}");
      text
    },
    Type::Function(function) => {
      let parameter = show(db, dir, &parameter_of(db, function), depth + 1);
      let result = show(db, dir, &result_of(db, function), depth + 1);
      let parameter = if matches!(parameter_of(db, function), Type::Function(_)) {
        format!("({parameter})")
      } else {
        parameter
      };
      format!("{parameter} -> {result}")
    },
    other => {
      show_inline(db, other, Limits {
        depth:  2,
        fields: 16,
      })
    },
  }
}

fn sites(db: &Database, dir: &Path, field: &Field) -> String {
  if field.sites.is_empty() {
    return String::new();
  }
  let sites = field
    .sites
    .iter()
    .map(|site| show_site(db, dir, *site))
    .collect::<Vec<_>>()
    .join(", ");
  format!(" # {sites}")
}

fn field_name(name: &str) -> String {
  let plain = name
    .chars()
    .next()
    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    && name
      .chars()
      .all(|c| c.is_ascii_alphanumeric() || "_'-".contains(c));
  if plain {
    name.to_owned()
  } else {
    format!("{name:?}")
  }
}
