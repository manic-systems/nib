//! Prefer the type at the use site. Applying a function can reveal more
//! about a parameter than its definition alone.

use std::{fmt::Write as _, path::Path};

use gen_lsp_types as lsp;
use nib_analysis::{
  Database,
  Parsed,
  ScopeMap,
  SourceFile,
  nixon::{
    SyntaxKind,
    TextRange,
    TokenAtOffset,
    TokenNode,
    ast::{AstNode as _, AttributePath},
  },
  resolve::resolve_literal,
  scope::{Definition, Resolution, SiteKind},
  syntax::trimmed_range,
  types::{Doc, Field, definition_type, eval, type_of},
};
use nib_eval::{Builtin, Builtins};
use nib_lint::hooks::{self, Kind};

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  convert::uri_to_path,
  ide::{
    self,
    FieldInfo,
    cursor::{At, slice},
    describe,
    evaluated,
  },
};

pub(crate) struct Hover;

impl Handler for Hover {
  type Request = lsp::HoverRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.hover_provider = Some(lsp::HoverProvider::Bool(true));
  }

  fn handle(snapshot: Snapshot, params: lsp::HoverParams) -> Result<Option<lsp::Hover>, Error> {
    let Some(At {
      document,
      analysis,
      lines,
      offset,
    }) = At::of(&snapshot, &params.text_document_position_params)?
    else {
      return Ok(None);
    };
    if let Some(word) = hooks::cursor_at(
      &snapshot.db,
      document.file,
      &analysis.parsed,
      &analysis.map,
      offset,
    ) && (matches!(word.kind, Kind::Command | Kind::Variable | Kind::Hook)
      || word.wrapper.is_some())
      && !word.text.is_empty()
    {
      let mut text = Text::default();
      if let Some(pos) = word
        .wrapper
        .filter(|p| p.signature.name == word.text && p.active.is_none())
      {
        text
          .line(format!("`{}`", pos.signature.label()))
          .line(pos.signature.doc);
      } else if word.kind == Kind::Hook {
        if let Some(phase) = word.phase.body()
          && let Some(index) = word
            .build
            .body_hooks(phase)
            .iter()
            .position(|&k| k == word.text)
        {
          let when = if index == 0 { "Before" } else { "After" };
          text.line(format!("{when} `{}`", phase.name()));
          let stage = word.build.stage(word.build.dispatch(phase));
          let (switch, required) = stage.phase.gate();
          let switch = stage.control.as_deref().unwrap_or(switch);
          match stage.enabled() {
            nib_lint::build::Flag::Explicit(false) => {
              text.line(format!("Skipped by `{switch} = {}`", !required));
            },
            nib_lint::build::Flag::Default(false) => {
              text.line(format!("Disabled by default. Set `{switch} = {required}`"));
            },
            _ => {},
          }
        }
      } else if let Some(&local) = word.locals.get(word.text) {
        let label = if word.kind == Kind::Variable {
          "Variable"
        } else {
          "Function"
        };
        text.line(format!(
          "{label} `{}` on line {}",
          word.text,
          lines.range(local).start.line + 1
        ));
      } else {
        let model = word.build.hooks();
        if word.kind == Kind::Variable {
          let vars = model.variables(word.build.drv);
          if vars.outputs.iter().any(|s| s == word.text) {
            text.line(format!("Derivation output `${}`", word.text));
          } else if vars.names.contains(word.text) {
            text.line(format!("Build variable `${}`", word.text));
          }
        } else if let Some(f) = model.functions().find(|f| f.name == word.text) {
          text.line(format!(
            "`{}` in `{}`",
            f.name,
            snapshot.display(f.file.path(&snapshot.db))
          ));
          let registrations = f.registrations().map(str::to_owned).collect();
          for (label, names) in [
            ("Runs", &f.usage.hooks),
            ("Registered in", &registrations),
            ("Reads", &f.usage.reads),
          ] {
            let names = names
              .iter()
              .filter(|n| label != "Reads" || nib_analysis::callee::argument_kind(n).is_some())
              .take(12)
              .map(|n| format!("`{n}`"))
              .collect::<Vec<_>>();
            if !names.is_empty() {
              text.line(format!("{label} {}", names.join(", ")));
            }
          }
        } else if let Some(paths) = model
          .environment
          .as_ref()
          .and_then(|env| env.tools.get(word.text))
        {
          for path in paths.iter().take(6) {
            text.line(format!("Build command `{}`", path.display()));
          }
        }
      }
      if !text.parts.is_empty() {
        let md = snapshot.client.hover_markdown;
        return Ok(Some(lsp::Hover {
          contents: lsp::Contents::MarkupContent(lsp::MarkupContent {
            kind:  if md {
              lsp::MarkupKind::Markdown
            } else {
              lsp::MarkupKind::PlainText
            },
            value: text.render(md),
          }),
          range:    Some(lines.range(word.range)),
        }));
      }
    }
    let dir = uri_to_path(&document.uri).and_then(|path| path.parent().map(Path::to_owned));
    let token = match analysis.parsed.token_at_offset(offset) {
      TokenAtOffset::Single(token) => Some(token),
      TokenAtOffset::Between(left, right) => {
        Some(if hoverable(right.kind()) { right } else { left })
      },
      TokenAtOffset::None => None,
    };
    let Some(token) = token.filter(|token| hoverable(token.kind())) else {
      return Ok(None);
    };
    let input = Input {
      snapshot: &snapshot,
      db:       &snapshot.db,
      file:     document.file,
      dir:      dir.as_deref(),
      parsed:   &analysis.parsed,
      map:      &analysis.map,
      builtins: &snapshot.builtins,
    };
    let found = if token.kind() == SyntaxKind::Path {
      dir.as_deref().and_then(|dir| path_hover(token, dir))
    } else {
      name_hover(&input, token)
    };
    let mut found = found;
    if matches!(token.text(), "pname" | "name")
      && let Some(id) =
        nib_analysis::packages::at(input.db, input.file, input.parsed, token.range())
      && !id.registrations.is_empty()
    {
      let text = &mut found
        .get_or_insert_with(|| {
          Found {
            range: token.range(),
            text:  Text::default(),
          }
        })
        .text;
      if let Some(env) = document.file.environment(input.db)
        && let Some(drv) = nib_analysis::packages::returned(input.db, input.file, input.parsed)
        && nib_analysis::packages::fingerprint(input.parsed.text(), drv) == env.fingerprint
      {
        text.line(format!(
          "`{}` ({} local commands, {} setup hooks){}",
          env.package,
          env.tools.len(),
          env.hooks.len(),
          if env.partial { " (partial)" } else { "" }
        ));
      }
      for (kind, entries) in [("Package", &id.registrations), ("Related", &id.related)] {
        if !entries.is_empty() {
          text.line(format!(
            "{kind} {}",
            entries
              .iter()
              .map(|r| format!("`pkgs.{}`", r.path.join(".")))
              .collect::<Vec<_>>()
              .join(", ")
          ));
        }
      }
    }
    let Some(found) = found else {
      return Ok(None);
    };
    let markdown = snapshot.client.hover_markdown;
    Ok(Some(lsp::Hover {
      contents: lsp::Contents::MarkupContent(lsp::MarkupContent {
        kind:  if markdown {
          lsp::MarkupKind::Markdown
        } else {
          lsp::MarkupKind::PlainText
        },
        value: found.text.render(markdown),
      }),
      range:    Some(lines.range(found.range)),
    }))
  }
}

const fn hoverable(kind: SyntaxKind) -> bool {
  matches!(
    kind,
    SyntaxKind::Identifier | SyntaxKind::Path | SyntaxKind::OrKeyword
  )
}

struct Input<'a> {
  snapshot: &'a Snapshot,
  db:       &'a Database,
  file:     SourceFile,
  dir:      Option<&'a Path>,
  parsed:   &'a Parsed,
  map:      &'a ScopeMap,
  builtins: &'a Builtins,
}

impl Input<'_> {
  /// Returns how `path` is shown: relative to the document's directory
  /// when it is below it.
  fn show_path(&self, path: &Path) -> String {
    self
      .dir
      .and_then(|dir| path.strip_prefix(dir).ok())
      .unwrap_or(path)
      .display()
      .to_string()
  }
}

struct Found {
  range: TextRange,
  text:  Text,
}

/// Hover text as parts, rendered as Markdown or plain text.
#[derive(Default)]
struct Text {
  parts: Vec<Part>,
}

enum Part {
  Line(String),
  Code(String),
  Markdown(String),
  Type(String),
}

impl Text {
  fn line(&mut self, line: impl Into<String>) -> &mut Self {
    self.parts.push(Part::Line(line.into()));
    self
  }

  fn code(&mut self, code: impl Into<String>) -> &mut Self {
    self.parts.push(Part::Code(code.into()));
    self
  }

  fn markdown(&mut self, markdown: impl Into<String>) -> &mut Self {
    self.parts.push(Part::Markdown(markdown.into()));
    self
  }

  fn has_markdown(&self, markdown: &str) -> bool {
    self
      .parts
      .iter()
      .any(|part| matches!(part, Part::Markdown(known) if known == markdown))
  }

  /// Keep a single type annotation above the documentation.
  fn set_type(&mut self, ty: String) {
    if let Some(part) = self
      .parts
      .iter_mut()
      .find(|part| matches!(part, Part::Type(_)))
    {
      *part = Part::Type(ty);
      return;
    }
    let index = self
      .parts
      .iter()
      .position(|part| matches!(part, Part::Markdown(_)))
      .unwrap_or(self.parts.len());
    self.parts.insert(index, Part::Type(ty));
  }

  fn render(&self, markdown: bool) -> String {
    let parts = self.parts.iter().map(|part| {
      match part {
        Part::Line(line) if markdown => line.clone(),
        // Plain text drops the backticks, which only mark code.
        Part::Line(line) => line.replace('`', ""),
        Part::Type(ty) if markdown => format!("type: `{ty}`"),
        Part::Type(ty) => format!("type: {ty}"),
        Part::Code(code) if markdown => format!("```nix\n{code}\n```"),
        Part::Code(code) | Part::Markdown(code) => code.clone(),
      }
    });
    let mut output = String::new();
    for part in parts {
      if !output.is_empty() {
        output.push_str("\n\n");
      }
      output.push_str(&part);
    }
    output
  }
}

fn name_hover(input: &Input<'_>, token: TokenNode<'_, '_>) -> Option<Found> {
  let known = known_name(input, token);
  let Some((root, path)) = evaluated::value_at(input.db, input.file, input.map, token) else {
    return known;
  };
  let detail = input.snapshot.value(root, &path);
  let lines = evaluated::value_lines(detail.as_ref().map(|detail| &*detail.value));
  let site = eval::value_site(input.db, root, path);
  let doc = site.and_then(|site| site.doc_comment(input.db));
  if lines.is_empty() && doc.is_none() {
    return known;
  }
  // Without knowing the type of the enclosing set, we can't type the attribute
  // itself. :(
  let mut found = known.unwrap_or_else(|| {
    let mut text = Text::default();
    text.line(format!("attribute `{}`", token.text()));
    Found {
      range: token.range(),
      text,
    }
  });
  if let Some(Doc::Text(doc)) = doc
    && !found.text.has_markdown(&doc)
  {
    found.text.markdown(&*doc);
  }
  for line in lines {
    found.text.markdown(line);
  }
  Some(found)
}

fn known_name(input: &Input<'_>, token: TokenNode<'_, '_>) -> Option<Found> {
  let range = token.range();
  let map = input.map;
  if let Some(reference) = map
    .reference_at(range.start())
    .filter(|reference| reference.range == range)
  {
    let mut text = match &reference.resolution {
      Resolution::Definition(id) => definition_text(input, map.definition(*id), false),
      Resolution::Global => global_text(input.db, input.builtins, &reference.name),
      Resolution::With(withs) => with_text(input, &reference.name, withs),
      Resolution::Unresolved => return None,
    };
    // The type where it is used: inside an applied function, or of a
    // parameter, it may say more than the definition.
    if !matches!(reference.resolution, Resolution::Global)
      && let Some(ty) = ide::show_type(input.db, &type_of(input.db, input.file, reference.element))
    {
      text.set_type(ty);
    }
    return Some(Found { range, text });
  }
  if let Some(definition) = map
    .definition_at(range.start())
    .filter(|definition| definition.sites.iter().any(|site| site.name_range == range))
  {
    return Some(Found {
      range,
      text: definition_text(input, definition, true),
    });
  }
  path_name(input, token, false)
    .or_else(|| argument_key(input, token))
    .or_else(|| option_key(input, token))
    .or_else(|| path_name(input, token, true))
}

fn argument_key(input: &Input<'_>, token: TokenNode<'_, '_>) -> Option<Found> {
  let field = &ide::parameter_for_key(input.snapshot, input.file, token)?;
  let info = FieldInfo::of(input.db, field);
  let mut text = Text::default();
  let mut header = format!("parameter `{}`", token.text());
  if let Some(default) = ide::parameter_default(input.db, field) {
    let _ = write!(header, ", default `{default}`");
  } else if field.optional {
    header.push_str(", optional");
  }
  text.line(header);
  if let Some(excerpt) = info.excerpt {
    text.code(excerpt);
  }
  if let Some(ty) = info.ty {
    text.set_type(ty);
  }
  if !info.path.as_os_str().is_empty() && &info.path != input.file.path(input.db) {
    text.line(format!("in `{}`", input.show_path(&info.path)));
  }
  if let Some(doc) = info.doc {
    text.markdown(doc);
  }
  Some(Found {
    range: token.range(),
    text,
  })
}

/// Hovering a definition's own name shows the type of its bound value.
fn definition_text(input: &Input<'_>, definition: &Definition, at_site: bool) -> Text {
  let document = input.parsed.document();
  let element = |id| {
    document
      .element(id)
      .and_then(nib_analysis::nixon::Element::as_node)
  };
  let mut text = Text::default();
  let site = definition.first_site();
  let mut header = format!("{} `{}`", describe::kind_label(definition), definition.name);
  if let SiteKind::NamedParameter { default: Some(_) } = site.kind
    && let Some(default) = element(site.node).and_then(describe::parameter_default)
  {
    let _ = write!(header, ", default `{default}`");
  }
  text.line(header);
  if let Some(node) = element(site.node) {
    text.code(describe::excerpt(node));
  }
  if at_site
    && let Some(ty) = ide::show_type(
      input.db,
      &definition_type(input.db, input.file, definition.id),
    )
  {
    text.set_type(ty);
  }
  if let Some(doc) = describe::definition_doc(definition, &element) {
    text.markdown(doc);
  }
  text
}

fn global_text(db: &Database, builtins: &Builtins, name: &str) -> Text {
  ide::builtin_of_global(builtins, name).map_or_else(
    || {
      let mut text = Text::default();
      text.line(format!("global `{name}`"));
      text
    },
    |builtin| builtin_text(db, name, builtin),
  )
}

fn builtin_text(db: &Database, name: &str, builtin: &Builtin) -> Text {
  let mut text = Text::default();
  text.code(ide::builtin_signature(name, builtin));
  text.line(ide::builtin_detail(builtin));
  let attribute = name.strip_prefix("builtins.").unwrap_or(name);
  let ty = nib_analysis::types::builtins::builtin_type(attribute).or_else(|| {
    attribute
      .strip_prefix("__")
      .and_then(nib_analysis::types::builtins::builtin_type)
  });
  if let Some(ty) = ty.and_then(|ty| ide::show_type(db, &ty)) {
    text.set_type(ty);
  }
  for note in ide::builtin_notes(builtin) {
    text.line(note);
  }
  if let Some(doc) = &builtin.doc {
    text.markdown(doc.trim());
  }
  text
}

fn with_text(input: &Input<'_>, name: &str, withs: &[nib_analysis::scope::WithId]) -> Text {
  let source = |with: nib_analysis::scope::WithId| {
    slice(input.parsed.text(), input.map.with_scope(with).namespace)
  };
  let mut all_known = true;
  for with in withs {
    let namespace = ide::with_namespace(input.db, input.file, input.map, *with);
    if let Some(field) = namespace.field(name) {
      let mut text = field_text(input, name, field);
      text.line(format!("from `with {};`", source(*with)));
      return text;
    }
    // An unknown or open namespace may provide the name; the outer ones
    // too.
    if !namespace.lacks(name) {
      all_known = false;
      break;
    }
  }
  let mut text = Text::default();
  let sources = withs
    .iter()
    .map(|with| format!("`with {};`", source(*with)))
    .collect::<Vec<_>>();
  if all_known {
    text.line(format!(
      "`{name}`: not an attribute of {}",
      sources.join(" or ")
    ));
  } else {
    text.line(format!("`{name}`, from one of {}", sources.join(", ")));
  }
  text
}

/// Describes an attribute: a builtin as such, anything else from its
/// first site and type.
fn field_text(input: &Input<'_>, name: &str, field: &Field) -> Text {
  if let Some(builtin) =
    ide::builtin_field(field).and_then(|builtin| ide::builtin(input.builtins, builtin))
  {
    return builtin_text(input.db, &format!("builtins.{name}"), builtin);
  }
  let mut text = Text::default();
  text.line(format!("attribute `{name}`"));
  let info = FieldInfo::of(input.db, field);
  if let Some(excerpt) = info.excerpt {
    text.code(excerpt);
  }
  if let Some(ty) = info.ty {
    text.set_type(ty);
  }
  if !info.path.as_os_str().is_empty() && info.path != *input.file.path(input.db) {
    text.line(format!("in `{}`", input.show_path(&info.path)));
  }
  if let Some(doc) = info.doc {
    text.markdown(doc);
  }
  if let Some((root, path)) = field.eval_path(input.db)
    && let Some(root) = root.scope()
  {
    for line in evaluated::hover_lines(input.snapshot, input.file, root, &path) {
      text.markdown(line);
    }
  }
  text
}

fn option_key(input: &Input<'_>, token: TokenNode<'_, '_>) -> Option<Found> {
  let (_, root, path) = evaluated::option_key(input.db, input.file, token)?;
  let (name, parent) = path.split_last()?;
  let field = eval::type_at(input.db, root, parent.into())
    .field(name)
    .cloned()?;
  Some(Found {
    range: token.range(),
    text:  field_text(input, name, &field),
  })
}

/// Hovers a name after `.` in a selection or `?`, or with `key` a key of a
/// binding in a set literal, `{ a.b = 1; }`, with the type of the
/// attribute it defines.
fn path_name(input: &Input<'_>, token: TokenNode<'_, '_>, key: bool) -> Option<Found> {
  let path = AttributePath::cast(token.parent())?;
  let found = ide::path_attribute(input.db, input.file, path, token.range())?;
  if found.key != key {
    return None;
  }
  let field = found.field()?;
  let range = if !key && ide::builtin_field(field).is_some() {
    TextRange::new(trimmed_range(found.base).start(), token.range().end())
  } else {
    token.range()
  };
  Some(Found {
    range,
    text: field_text(input, &found.name, field),
  })
}

fn path_hover(token: TokenNode<'_, '_>, dir: &Path) -> Option<Found> {
  // Only a whole literal; a path with `${}` has no single target.
  if token.parent().kind() != SyntaxKind::Literal {
    return None;
  }
  let resolved = resolve_literal(token.text(), dir)?;
  let state = match std::fs::metadata(&resolved) {
    Ok(metadata) if metadata.is_dir() => "an existing directory",
    Ok(_) => "an existing file",
    Err(_) => "does not exist",
  };
  let mut text = Text::default();
  text.line(format!("`{}`", resolved.display()));
  text.line(state);
  Some(Found {
    range: token.range(),
    text,
  })
}
