use std::fmt::Write as _;

use nib_lint::{RuleDefault, RuleMeta, edit_distance, rule_meta, rules};

use crate::{cli::RulesFormat, error::CliError, format::pretty};

pub(crate) fn explain(name: &str) -> Result<String, CliError> {
  let Some(meta) = rule_meta(name) else {
    return Err(CliError::UnknownRule {
      name: name.to_owned(),
      hint: closest(name).map_or_else(
        || String::from(". See `nib rules`"),
        |rule| format!(". Did you mean `{rule}`?"),
      ),
    });
  };
  let mut page = String::new();
  let _ = writeln!(page, "{}", meta.name);
  let _ = writeln!(page, "  category: {}", meta.category.name());
  let _ = writeln!(page, "  default:  {}", default_text(meta));
  if let Some(origin) = meta.origin {
    let _ = writeln!(page, "  origin:   {origin}");
  }
  let _ = write!(page, "\n{}", meta.explanation.trim_end());
  page.push('\n');
  Ok(page)
}

fn closest(name: &str) -> Option<&'static str> {
  let (distance, best) = rules()
    .into_iter()
    .map(|meta| (edit_distance(name, meta.name), meta.name))
    .min()?;
  // Allow one typo per three characters and fragments like `unused` in
  // `unused-binding`.
  let substring = rules()
    .into_iter()
    .find(|meta| name.len() >= 3 && meta.name.contains(name))
    .map(|meta| meta.name);
  if distance <= name.len().max(best.len()) / 3 {
    Some(best)
  } else {
    substring
  }
}

const fn default_word(meta: &RuleMeta) -> &'static str {
  if meta.enabled_by_default() {
    "on"
  } else {
    "off"
  }
}

fn default_text(meta: &RuleMeta) -> String {
  match meta.default {
    RuleDefault::On(severity) => format!("on ({severity})"),
    RuleDefault::Off(severity) => format!("off ({severity})"),
  }
}

pub(crate) fn list(format: RulesFormat) -> Result<String, serde_json::Error> {
  let all = rules();
  match format {
    RulesFormat::Json => {
      let rows = all
        .iter()
        .map(|meta| {
          serde_json::json!({
            "name": meta.name,
            "category": meta.category.name(),
            "default": default_word(meta),
            "severity": meta.severity().as_str(),
            "summary": meta.summary,
            "origin": meta.origin,
          })
        })
        .collect::<Vec<_>>();
      pretty(&rows)
    },
    RulesFormat::Human => {
      let width =
        |column: fn(&RuleMeta) -> usize| all.iter().map(|meta| column(meta)).max().unwrap_or(0);
      let name_width = width(|meta| meta.name.len()).max("RULE".len());
      let category_width = width(|meta| meta.category.name().len()).max("CATEGORY".len());
      let mut table = String::new();
      let _ = writeln!(
        table,
        "{:name_width$}  {:category_width$}  {:7}  SUMMARY",
        "RULE", "CATEGORY", "DEFAULT"
      );
      for meta in all {
        let _ = writeln!(
          table,
          "{:name_width$}  {:category_width$}  {:7}  {}",
          meta.name,
          meta.category.name(),
          default_word(meta),
          meta.summary
        );
      }
      Ok(table)
    },
  }
}
