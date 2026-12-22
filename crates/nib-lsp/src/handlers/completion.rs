//! Incomplete syntax can put the typed word in a recovery node. Infer
//! context from the preceding significant token and its parent. Inspect
//! raw text for unfinished paths such as `./` that do not lex as paths.

mod packages;
mod parameters;
mod shell;

use std::{
  collections::{BTreeMap, HashSet},
  fs,
  path::Path,
};

use gen_lsp_types as lsp;
use nib_analysis::{
  Database,
  Db as _,
  Parsed,
  ScopeMap,
  SourceFile,
  module::segment,
  nixon::{
    Node,
    SyntaxKind,
    TextRange,
    TextSize,
    TokenAtOffset,
    TokenNode,
    ast::{
      AstNode as _,
      AttributePath,
      AttributeSet,
      Binding,
      HasAttribute,
      IfThenElse,
      Inherit,
      Lambda,
      LetIn,
      Select,
    },
  },
  resolve::resolve_literal,
  scope::{DefinitionKind, ScopeId, ScopeKind},
  syntax::{inherit_source, previous_significant},
  types::{Field, Root, Type, eval, type_of, value_of},
};
use nib_eval::{Builtin, Builtins};
use nib_lint::hooks::{self, Kind};
pub(crate) use packages::ByName;

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  convert::{text_size, uri_to_path},
  ide::{
    self,
    FieldInfo,
    cursor::{At, slice},
    describe,
    paths,
  },
};

pub(crate) struct Completion;

impl Handler for Completion {
  type Request = lsp::CompletionRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.completion_provider = Some(lsp::CompletionOptions {
      trigger_characters: Some(vec![
        ".".to_owned(),
        "/".to_owned(),
        "$".to_owned(),
        " ".to_owned(),
      ]),
      ..lsp::CompletionOptions::default()
    });
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::CompletionParams,
  ) -> Result<Option<lsp::CompletionResponse>, Error> {
    // Space is a global LSP trigger. Ignore unrelated spaces before parsing
    // or resolving the document, then verify the command in the Bash tree.
    let position = &params.text_document_position_params;
    let space = params.context.and_then(|c| c.trigger_character).as_deref() == Some(" ");
    if space {
      let doc = snapshot.document(&position.text_document.uri)?;
      let offset = doc.lines(snapshot.encoding()).offset(position.position)?;
      if !doc.text.as_bytes()[..offset.as_usize()].ends_with(b"runHook ") {
        return Ok(None);
      }
    }
    let Some(At {
      document,
      analysis,
      lines,
      offset,
    }) = At::of(&snapshot, position)?
    else {
      return Ok(None);
    };
    let db = &snapshot.db;
    let globals = db.settings().globals(db).clone();
    let dir = uri_to_path(&document.uri).and_then(|path| path.parent().map(Path::to_owned));
    let input = Input {
      snapshot: &snapshot,
      db,
      file: document.file,
      parsed: &analysis.parsed,
      map: &analysis.map,
      builtins: &snapshot.builtins,
      globals: &globals,
      dir: dir.as_deref(),
      offset,
    };
    let Some(found) = complete(&input, space) else {
      return Ok(None);
    };
    let range = lines.range(found.range);
    let client = snapshot.client;
    let items = found
      .items
      .into_iter()
      .map(|item| to_lsp(item, range, client, &lines))
      .collect();
    Ok(Some(lsp::CompletionResponse::CompletionList(
      lsp::CompletionList {
        is_incomplete: found.incomplete,
        items,
        ..lsp::CompletionList::default()
      },
    )))
  }
}

struct Input<'a> {
  snapshot: &'a Snapshot,
  db:       &'a Database,
  file:     SourceFile,
  parsed:   &'a Parsed,
  map:      &'a ScopeMap,
  builtins: &'a Builtins,
  globals:  &'a [String],
  dir:      Option<&'a Path>,
  offset:   TextSize,
}

struct Found {
  range:      TextRange,
  items:      Vec<Item>,
  /// Whether items were left out, so the client asks again as more is
  /// typed.
  incomplete: bool,
}

struct Item {
  additional:    Vec<nib_lint::TextEdit>,
  label:         String,
  kind:          lsp::CompletionItemKind,
  detail:        Option<String>,
  documentation: Option<String>,
  /// What replaces the range: plain text, or a snippet with `snippet`.
  insert:        String,
  /// A snippet form of `insert`, used when the client supports it.
  snippet:       Option<String>,
  /// The sort group: nearer scopes and more specific items first.
  group:         u8,
  depth:         usize,
}

impl Item {
  fn new(label: impl Into<String>, kind: lsp::CompletionItemKind) -> Self {
    let label = label.into();
    Self {
      additional: Vec::new(),
      insert: label.clone(),
      label,
      kind,
      detail: None,
      documentation: None,
      snippet: None,
      group: 0,
      depth: 0,
    }
  }

  fn detail(mut self, detail: impl Into<String>) -> Self {
    self.detail = Some(detail.into());
    self
  }

  const fn sorted(mut self, group: u8, depth: usize) -> Self {
    self.group = group;
    self.depth = depth;
    self
  }
}

fn to_lsp(
  item: Item,
  range: lsp::Range,
  client: Client,
  lines: &crate::Lines,
) -> lsp::CompletionItem {
  let (new_text, format) = match item.snippet {
    Some(snippet) if client.snippets => (snippet, Some(lsp::InsertTextFormat::Snippet)),
    _ => (item.insert, None),
  };
  let filter_text = (new_text != item.label).then(|| item.label.clone());
  let documentation = item
    .documentation
    .map(|value| ide::documentation(value, client.completion_markdown));
  lsp::CompletionItem {
    label_details: (!item.additional.is_empty())
      .then(|| lsp::CompletionItemLabelDetails::new(None, item.detail.clone())),
    additional_text_edits: (!item.additional.is_empty()).then(|| {
      item
        .additional
        .iter()
        .map(|edit| lines.edit(edit))
        .collect()
    }),
    sort_text: Some(format!("{}{:04}{}", item.group, item.depth, item.label)),
    label: item.label,
    kind: Some(item.kind),
    detail: item.detail,
    documentation,
    filter_text,
    insert_text_format: format,
    text_edit: Some(lsp::CompletionItemTextEdit::TextEdit(lsp::TextEdit {
      range,
      new_text,
    })),
    ..lsp::CompletionItem::default()
  }
}

enum Context<'doc> {
  Expression,
  /// After `x.` or `x ?`: the keys of `value` below `path`.
  Attribute {
    value: Node<'doc, 'doc>,
    path:  Option<AttributePath<'doc, 'doc>>,
  },
  /// A new binding in a set or let, and whether `in` may follow.
  Binding {
    set:    Node<'doc, 'doc>,
    in_let: bool,
  },
  /// A name in `inherit`, or in `inherit (source)`.
  Inherit {
    inherit: Inherit<'doc, 'doc>,
  },
  /// A dotted binding name, `a.b.| = ...;`, in the set `set`; `path` is
  /// the attribute path.
  Key {
    set:  Node<'doc, 'doc>,
    path: Node<'doc, 'doc>,
  },
  Parameters {
    lambda: Lambda<'doc, 'doc>,
  },
  /// A position where any name would be new: aliases, after `...`.
  Nothing,
}

fn complete(input: &Input<'_>, space: bool) -> Option<Found> {
  let parsed = input.parsed;
  let offset = input.offset;
  let site = hooks::cursor_at(input.db, input.file, parsed, input.map, offset);
  if let Some(site) = &site
    && let Some(found) = shell::wrapper(site)
  {
    return Some(found);
  }
  if space && !site.as_ref().is_some_and(|s| s.kind == Kind::Hook) {
    return None;
  }
  if let Some(site) = site {
    return match site.kind {
      Kind::Command | Kind::Variable => Some(shell::complete(input, &site)),
      Kind::Hook => Some(shell::hooks(&site)),
      Kind::Argument => {
        let root = nib_analysis::source::Source::root(input.db, input.file, site.build.drv)?;
        let prefix = site.prefix;
        let (base, partial) = prefix.split_at(prefix.rfind('/').map_or(0, |i| i + 1));
        let dir = nib_analysis::source::child(&root, base)?;
        Some(Found {
          range:      site.range,
          items:      directory_items(&dir, partial, Directory::Package(base))?,
          incomplete: true,
        })
      },
      Kind::Option => None,
    };
  }
  if let Some(found) = complete_path(input) {
    return Some(found);
  }
  let at = parsed.token_at_offset(offset);
  let left = match at {
    TokenAtOffset::Single(token) | TokenAtOffset::Between(token, _) => {
      Some(token).filter(|token| token.range().start() < offset)
    },
    TokenAtOffset::None => None,
  };
  if left.is_some_and(|token| in_comment_or_text(token, offset)) {
    return None;
  }
  // The word being typed: an identifier, or a keyword that is a prefix of a
  // longer name, touching the cursor from the left.
  let word =
    left.filter(|token| token.kind() == SyntaxKind::Identifier || ide::is_keyword(token.kind()));
  let (range, prefix) = word.map_or_else(
    || (TextRange::new(offset, offset), ""),
    |word| {
      let start = word.range().start();
      let text = &parsed.text()[start.as_usize()..offset.as_usize()];
      (word.range(), text)
    },
  );
  let before = word.map_or_else(|| significant_before(parsed, offset), previous_significant);
  let context = context(before);
  // Names visible at the word, or right after the token before it when
  // there is no word: a `let` without a body ends at `in`.
  let anchor = word.map_or_else(
    || before.map_or(offset, |token| token.range().end()),
    |word| word.range().start(),
  );
  let mut incomplete = false;
  let mut items = match context {
    Context::Nothing => return None,
    Context::Expression => expression(input, anchor, before),
    Context::Attribute { value, path } => {
      let (items, cut) = attribute(input, value, path, prefix);
      incomplete = cut;
      items
    },
    Context::Binding { set, in_let } => {
      let (mut items, cut) = option_items(input, set, None, range, prefix);
      let (entries, pending) = binding(input, set, in_let, range);
      incomplete = cut || pending;
      items.extend(entries);
      items
    },
    Context::Key { set, path } => {
      let (items, cut) = option_items(input, set, Some(path), range, prefix);
      incomplete = cut;
      items
    },
    Context::Inherit { inherit } => {
      let (items, cut) = inherited(input, inherit, range);
      incomplete = cut;
      items
    },
    Context::Parameters { lambda } => {
      let (items, cut) = parameters::complete(input, lambda, range, prefix);
      incomplete = cut;
      items
    },
  };
  items.retain(|item| matches(prefix, &item.label));
  Some(Found {
    range,
    items,
    incomplete,
  })
}

/// Returns whether `token`, which ends at or after `offset`, puts `offset`
/// inside a comment or the text of a string.
fn in_comment_or_text(token: TokenNode<'_, '_>, offset: TextSize) -> bool {
  match token.kind() {
    SyntaxKind::LineComment => true,
    SyntaxKind::BlockComment | SyntaxKind::DocComment => offset < token.range().end(),
    SyntaxKind::StringFragment => token.parent().kind() == SyntaxKind::String,
    SyntaxKind::Quote | SyntaxKind::IndentedQuote => {
      // The opening quote is the string's first token; after the closing
      // one the cursor is outside.
      let string = token.parent();
      string.kind() == SyntaxKind::String
        && string
          .children()
          .find_map(nib_analysis::nixon::Element::as_token)
          .is_some_and(|first| first.id() == token.id())
    },
    _ => false,
  }
}

fn significant_before(parsed: &Parsed, offset: TextSize) -> Option<TokenNode<'_, '_>> {
  let token = match parsed.token_at_offset(offset) {
    TokenAtOffset::Single(token) if token.range().end() <= offset => token,
    TokenAtOffset::Single(token) | TokenAtOffset::Between(token, _) => {
      if token.range().end() <= offset {
        token
      } else {
        return token.prev_token().and_then(|token| {
          if token.kind().is_trivia() {
            previous_significant(token)
          } else {
            Some(token)
          }
        });
      }
    },
    TokenAtOffset::None => return None,
  };
  if token.kind().is_trivia() {
    previous_significant(token)
  } else {
    Some(token)
  }
}

fn context<'a>(before: Option<TokenNode<'a, 'a>>) -> Context<'a> {
  let Some(token) = before else {
    return Context::Expression;
  };
  let parent = token.parent();
  match token.kind() {
    SyntaxKind::Dot => dot_context(parent),
    SyntaxKind::Question => {
      HasAttribute::cast(parent)
        .and_then(HasAttribute::value)
        .map_or(Context::Expression, |value| {
          Context::Attribute {
            value: value.syntax(),
            path:  None,
          }
        })
    },
    SyntaxKind::InheritKeyword | SyntaxKind::Identifier if parent.kind() == SyntaxKind::Inherit => {
      Inherit::cast(parent).map_or(Context::Nothing, |inherit| Context::Inherit { inherit })
    },
    SyntaxKind::RightParen if parent.kind() == SyntaxKind::Inherit => {
      Inherit::cast(parent).map_or(Context::Nothing, |inherit| Context::Inherit { inherit })
    },
    SyntaxKind::LeftBrace => entry_context(parent),
    SyntaxKind::Semicolon if matches!(parent.kind(), SyntaxKind::Binding | SyntaxKind::Inherit) => {
      parent.parent().map_or(Context::Expression, entry_context)
    },
    SyntaxKind::LetKeyword => {
      Context::Binding {
        set:    parent,
        in_let: true,
      }
    },
    SyntaxKind::Comma if parent.kind() == SyntaxKind::ParameterPattern => parameter_context(parent),
    SyntaxKind::Comma | SyntaxKind::At | SyntaxKind::Ellipsis => Context::Nothing,
    // A parameter name before the lambda's `:`.
    SyntaxKind::Identifier
      if parent.kind() == SyntaxKind::Parameter
        || (parent.kind() == SyntaxKind::Lambda
          && parent
            .token(SyntaxKind::Colon)
            .is_none_or(|colon| token.range().end() <= colon.range().start())) =>
    {
      Context::Nothing
    },
    _ => Context::Expression,
  }
}

fn dot_context<'a>(parent: Node<'a, 'a>) -> Context<'a> {
  let (select, path) = match parent.kind() {
    SyntaxKind::Select | SyntaxKind::HasAttribute => (parent, None),
    SyntaxKind::AttributePath => {
      match parent.parent() {
        Some(grandparent)
          if matches!(
            grandparent.kind(),
            SyntaxKind::Select | SyntaxKind::HasAttribute
          ) =>
        {
          (grandparent, Some(parent))
        },
        // A dotted binding name, `a.b.| = ...;`.
        Some(binding) if binding.kind() == SyntaxKind::Binding => {
          return binding
            .parent()
            .map_or(Context::Nothing, |set| Context::Key { set, path: parent });
        },
        _ => return Context::Nothing,
      }
    },
    _ => return Context::Expression,
  };
  let value = Select::cast(select)
    .and_then(Select::value)
    .or_else(|| HasAttribute::cast(select).and_then(HasAttribute::value));
  let Some(value) = value else {
    return Context::Nothing;
  };
  let path = path.or_else(|| select.child(SyntaxKind::AttributePath));
  Context::Attribute {
    value: value.syntax(),
    path:  path.and_then(AttributePath::cast),
  }
}

/// The context of a new entry in `container`, the node holding the `{` or
/// the entry before the cursor.
fn entry_context<'a>(container: Node<'a, 'a>) -> Context<'a> {
  match container.kind() {
    SyntaxKind::LetIn => {
      Context::Binding {
        set:    container,
        in_let: LetIn::cast(container).is_some_and(|let_in| let_in.in_token().is_none()),
      }
    },
    SyntaxKind::LegacyLet | SyntaxKind::AttributeSet => {
      Context::Binding {
        set:    container,
        in_let: false,
      }
    },
    SyntaxKind::ParameterPattern => parameter_context(container),
    // `with x;`, `assert x;` and recovered syntax.
    _ => Context::Expression,
  }
}

fn parameter_context<'a>(pattern: Node<'a, 'a>) -> Context<'a> {
  pattern
    .parent()
    .and_then(Lambda::cast)
    .map_or(Context::Nothing, |lambda| Context::Parameters { lambda })
}

/// Returns whether the typed `prefix` matches `label`: the first
/// characters agree and the rest appear in order, ignoring case. This is
/// looser than the clients' own filtering, which then narrows the list as
/// more is typed, and keeps lists short after the first character.
fn matches(prefix: &str, label: &str) -> bool {
  let mut label = label.chars().flat_map(char::to_lowercase);
  let mut prefix = prefix.chars().flat_map(char::to_lowercase);
  let Some(first) = prefix.next() else {
    return true;
  };
  label.next() == Some(first) && prefix.all(|wanted| label.any(|character| character == wanted))
}

fn expression(input: &Input<'_>, anchor: TextSize, before: Option<TokenNode<'_, '_>>) -> Vec<Item> {
  let map = input.map;
  let scope = map.scope_at(anchor);
  let mut seen = HashSet::new();
  let mut items = lexical(input, scope, &mut seen);
  let globals = input
    .globals
    .iter()
    .map(String::as_str)
    .collect::<HashSet<_>>();
  // Globals shadow `with`, so a namespace key named like one is not it.
  items.extend(with_items(input, scope, &mut seen, &globals));
  for name in input.globals {
    // `__add` and friends are reachable as `builtins.add`; only offer them
    // to someone typing the underscores.
    if name.starts_with("__") || seen.contains(name) {
      continue;
    }
    items.push(global_item(input.builtins, name).sorted(2, 0));
  }
  items.extend(keywords(input, before));
  items
}

/// The names lexically visible in `scope`, innermost first.
fn lexical(input: &Input<'_>, scope: ScopeId, seen: &mut HashSet<String>) -> Vec<Item> {
  let map = input.map;
  let document = input.parsed.document();
  let mut items = Vec::new();
  let mut depth = 0;
  for scope in map.ancestors(scope) {
    if matches!(scope.kind, ScopeKind::With(_)) {
      continue;
    }
    for id in scope.definitions() {
      let definition = map.definition(id);
      if !seen.insert(definition.name.to_string()) {
        continue;
      }
      let kind = match definition.kind {
        DefinitionKind::Rec => lsp::CompletionItemKind::Field,
        DefinitionKind::Let | DefinitionKind::LegacyLet => lsp::CompletionItemKind::Variable,
        DefinitionKind::LambdaParameter
        | DefinitionKind::LambdaAlias
        | DefinitionKind::NamedParameter => lsp::CompletionItemKind::TypeParameter,
      };
      let mut detail = describe::kind_label(definition).to_owned();
      let site = definition.first_site();
      let site_node = document
        .element(site.node)
        .and_then(nib_analysis::nixon::Element::as_node);
      if let nib_analysis::scope::SiteKind::NamedParameter { default: Some(_) } = site.kind
        && let Some(default) = site_node.and_then(describe::parameter_default)
      {
        detail = format!("{detail}, default `{default}`");
      }
      let mut item = Item::new(&*definition.name, kind).sorted(0, depth);
      item.insert = nib_analysis::syntax::attribute_text(&definition.name);
      item.detail = Some(detail);
      item.documentation = site_node.and_then(describe::doc_comment);
      items.push(item);
    }
    depth += 1;
  }
  items
}

/// The keys of the namespaces of the `with`s around `scope` not `seen`
/// yet nor in `hidden`, innermost first.
fn with_items(
  input: &Input<'_>,
  scope: ScopeId,
  seen: &mut HashSet<String>,
  hidden: &HashSet<&str>,
) -> Vec<Item> {
  let mut items = Vec::new();
  for (depth, with) in input.map.enclosing_withs(scope).into_iter().enumerate() {
    let namespace = ide::with_namespace(input.db, input.file, input.map, with);
    let range = input.map.with_scope(with).namespace;
    let source = ide::short_text(slice(input.parsed.text(), range));
    for (name, item) in namespace_items(input, &namespace, &source) {
      if !hidden.contains(name.as_str()) && seen.insert(name) {
        items.push(item.sorted(1, depth));
      }
    }
  }
  items
}

fn namespace_items(input: &Input<'_>, namespace: &Type, source: &str) -> BTreeMap<String, Item> {
  let mut items = BTreeMap::new();
  for (name, field) in namespace.fields() {
    if !nib_analysis::syntax::is_identifier(name) {
      continue;
    }
    let builtin =
      ide::builtin_field(field).and_then(|builtin| ide::builtin(input.builtins, builtin));
    let item = builtin.map_or_else(
      || {
        let mut item =
          Item::new(name, lsp::CompletionItemKind::Field).detail(format!("from `with {source};`"));
        item.documentation = FieldInfo::of(input.db, field).doc;
        item
      },
      |builtin| {
        let mut item = builtin_item(builtin);
        item.detail = Some(format!(
          "{} (from `with {source};`)",
          item.detail.unwrap_or_default()
        ));
        item
      },
    );
    items.insert(name.to_owned(), item);
  }
  items
}

fn global_item(builtins: &Builtins, name: &str) -> Item {
  ide::builtin_of_global(builtins, name).map_or_else(
    || Item::new(name, lsp::CompletionItemKind::Constant).detail("global"),
    |builtin| {
      let mut item = builtin_item(builtin);
      name.clone_into(&mut item.label);
      name.clone_into(&mut item.insert);
      item
    },
  )
}

fn builtin_item(builtin: &Builtin) -> Item {
  let kind = if builtin.arity.is_some() {
    lsp::CompletionItemKind::Function
  } else {
    lsp::CompletionItemKind::Constant
  };
  let mut item = Item::new(&builtin.name, kind);
  item.insert = nib_analysis::syntax::attribute_text(&builtin.name);
  item.detail = Some(ide::builtin_detail(builtin));
  let notes = ide::builtin_notes(builtin);
  item.documentation = match (&builtin.doc, notes.is_empty()) {
    (None, true) => None,
    (doc, _) => {
      let mut text = notes.join("\n\n");
      if let Some(doc) = doc {
        if !text.is_empty() {
          text.push_str("\n\n");
        }
        text.push_str(doc.trim());
      }
      Some(text)
    },
  };
  item
}

#[expect(
  clippy::literal_string_with_formatting_args,
  reason = "the strings are LSP snippets, not format strings"
)]
fn keywords(input: &Input<'_>, before: Option<TokenNode<'_, '_>>) -> Vec<Item> {
  let mut items = vec![
    keyword("assert", "assert ${1:condition}; $0"),
    keyword("if", "if ${1:condition} then ${2:yes} else ${0:no}"),
    keyword("let", "let ${1:name} = ${2:value}; in $0"),
    keyword("rec", "rec { $0 }"),
    keyword("with", "with ${1:namespace}; $0"),
  ];
  let Some(before) = before else {
    return items;
  };
  let offset = input.offset;
  for node in before.ancestors() {
    if let Some(conditional) = IfThenElse::cast(node) {
      let then = node.token(SyntaxKind::ThenKeyword);
      let other = node.token(SyntaxKind::ElseKeyword);
      if then.is_none() && conditional.condition().is_some() {
        items.push(keyword("then", "then $0"));
      } else if let Some(then) = then
        && other.is_none()
        && then.range().end() <= offset
      {
        items.push(keyword("else", "else $0"));
      }
      break;
    }
  }
  // `a.b or default`: right after a selection without a default.
  let selection = before.ancestors().find_map(Select::cast);
  if let Some(selection) = selection
    && selection.or_token().is_none()
    && selection.syntax().range().end() == before.range().end()
    && before.kind() != SyntaxKind::Dot
  {
    items.push(keyword("or", "or $0"));
  }
  items
}

fn keyword(name: &str, snippet: &str) -> Item {
  let mut item = Item::new(name, lsp::CompletionItemKind::Keyword).sorted(3, 0);
  item.detail = Some("keyword".to_owned());
  if snippet != format!("{name} $0") {
    item.snippet = Some(snippet.to_owned());
  }
  item
}

fn attribute(
  input: &Input<'_>,
  value: Node<'_, '_>,
  path: Option<AttributePath<'_, '_>>,
  prefix: &str,
) -> (Vec<Item>, bool) {
  // The path's components before the dot nearest the cursor; a component
  // being typed starts after it.
  let mut current = type_of(input.db, input.file, value.id());
  let mut names = Some(Vec::new());
  for component in path.into_iter().flat_map(AttributePath::components) {
    if component.range().end() >= input.offset {
      break;
    }
    let name = component.static_name();
    current = name.as_ref().map_or_else(
      || current.dynamic_attribute(input.db),
      |name| current.attribute(input.db, name),
    );
    names = names
      .zip(name)
      .map(|(names, name)| [names, vec![name.into_owned()]].concat());
  }
  let pending = names.is_some_and(|names| request_value(input, value, &names));
  let (items, cut) = member_items(input, &current, prefix);
  (items, cut || pending)
}

/// Lazy probing of `names` beneath `node` if `node` resolves to a
/// `context.nix` value; returns `true` if the result is still pending.
fn request_value(input: &Input<'_>, node: Node<'_, '_>, names: &[String]) -> bool {
  value_of(input.db, input.file, node.id()).is_some_and(|(root, path)| {
    let path = [&path, names].concat();
    input.snapshot.value(root, &path).is_none()
  })
}

/// The most attributes of one value offered at once: `pkgs` has tens of
/// thousands, so beyond this the best matches of the typed prefix are
/// offered and the list is marked incomplete.
const MAX_MEMBERS: usize = 500;

/// The attributes of a value of type `value` matching the typed `prefix`
/// as items, builtins as such and others with their type as detail, and
/// whether some were left out ([`MAX_MEMBERS`]).
fn member_items(input: &Input<'_>, value: &Type, prefix: &str) -> (Vec<Item>, bool) {
  let mut fields = value
    .fields()
    .into_iter()
    .filter(|(name, _)| matches(prefix, name))
    .collect::<Vec<_>>();
  let incomplete = fields.len() > MAX_MEMBERS;
  if incomplete {
    fields.sort_by_key(|(name, _)| ide::fuzzy_score(name, prefix).unwrap_or(usize::MAX));
    fields.truncate(MAX_MEMBERS);
  }
  let items = fields
    .into_iter()
    .map(|(name, field)| {
      if let Some(builtin) =
        ide::builtin_field(field).and_then(|builtin| ide::builtin(input.builtins, builtin))
      {
        return builtin_item(builtin);
      }
      let mut item = Item::new(name, lsp::CompletionItemKind::Field);
      item.insert = nib_analysis::syntax::attribute_text(name);
      let info = FieldInfo::of(input.db, field);
      item.detail = Some(
        info
          .short
          .map_or_else(|| "attribute".to_owned(), |ty| format!("attribute: {ty}")),
      );
      item.documentation = info.doc;
      item
    })
    .collect();
  (items, incomplete)
}

/// The options a binding in the module definitions set `set` can define:
/// below the set's own path, and below the components of `path` before
/// the word when the binding name is dotted.
fn option_items(
  input: &Input<'_>,
  set: Node<'_, '_>,
  path: Option<Node<'_, '_>>,
  word: TextRange,
  prefix: &str,
) -> (Vec<Item>, bool) {
  let Some((scope, start)) = ide::evaluated::option_set(input.db, input.file, set.id()) else {
    return (Vec::new(), false);
  };
  let mut full = start.to_vec();
  if let Some(path) = path.and_then(nib_analysis::nixon::ast::AttributePath::cast) {
    for component in path.components() {
      if component.range().end() > word.start() {
        break;
      }
      full.push(segment(component));
    }
  }
  let Some(full) = eval::resolve(input.db, scope, full.into()) else {
    return (Vec::new(), false);
  };
  let namespace = eval::type_at(input.db, Root::Options(scope), full);
  let (mut items, incomplete) = member_items(input, &namespace, prefix);
  for item in &mut items {
    item.kind = lsp::CompletionItemKind::Property;
  }
  (items, incomplete)
}

fn binding(
  input: &Input<'_>,
  set: Node<'_, '_>,
  in_let: bool,
  word: TextRange,
) -> (Vec<Item>, bool) {
  let mut items = vec![keyword("inherit", "inherit $0;")];
  if in_let {
    items.push(keyword("in", "in $0"));
  }
  let given = given_names(set, word);
  let Some((_, args)) = ide::arguments(input.snapshot, input.file, set) else {
    return (items, false);
  };
  let fields = args.parameter.fields();
  let suffix = input.parsed.text()[word.end().as_usize()..].trim_start();
  let snippet = args.package && !suffix.starts_with(['=', '.', ';']);
  let excludes = |other: &str| {
    args.contract.revision_choice()
      && given.contains(other)
      && AttributeSet::cast(set).is_some_and(|attrs| {
        nib_analysis::arguments::revision_value(input.map, attrs, other) != Some(false)
      })
  };
  for (&name, &field) in &fields {
    if given.contains(name) {
      continue;
    }
    if (name == "tag" && excludes("rev")) || (name == "rev" && excludes("tag")) {
      continue;
    }
    let mut item = parameter_item(input, name, field);
    if args.package {
      item.group = u8::from(field.optional);
      if snippet && nib_analysis::syntax::is_identifier(name) {
        let value = match field.ty(input.db) {
          Type::String => "\"$0\"",
          Type::Bool => "${1|true,false|}",
          Type::List(_) => "[ $0 ]",
          _ => "$0",
        };
        item.snippet = Some(format!("{name} = {value};"));
      }
    }
    items.push(item);
  }
  let mut pending = args.pending;
  if let Some(builder) = args.builder
    && !args.parameter.is_closed()
  {
    // Hundreds of hook-specific variables would drown out the builder's
    // own options. Bring those back once the user starts typing.
    let core_only = args.package && word.is_empty();
    pending |= core_only;
    items.extend(
      nib_analysis::callee::derivation_arguments()
        .iter()
        .filter(|(_, kind)| !core_only || *kind == nib_analysis::callee::ArgumentKind::Core)
        .map(|(name, _)| *name)
        .filter(|name| {
          !given.contains(*name)
            && !fields.contains_key(name)
            && !args.excluded.iter().any(|excluded| excluded == name)
        })
        .map(|name| {
          Item::new(name, lsp::CompletionItemKind::Property)
            .detail(format!("argument of `{builder}`"))
            .sorted(2, 0)
        }),
    );
  }
  if args.package {
    items.sort_by_key(|item| item.group);
  }
  (items, pending)
}

fn parameter_item(input: &Input<'_>, name: &str, field: &Field) -> Item {
  let default = ide::parameter_default(input.db, field);
  let info = FieldInfo::of(input.db, field);
  let detail = match (default, field.optional) {
    (Some(default), _) => format!("optional, default `{default}`"),
    (None, true) => "optional parameter".to_owned(),
    (None, false) => "parameter".to_owned(),
  };
  let detail = info
    .short
    .map_or_else(|| detail.clone(), |ty| format!("{detail}: {ty}"));
  let mut item = Item::new(name, lsp::CompletionItemKind::Property).detail(detail);
  item.documentation = info.doc;
  item
}

fn given_names(set: Node<'_, '_>, word: TextRange) -> HashSet<String> {
  let mut given = HashSet::new();
  for entry in set.child_nodes() {
    if let Some(binding) = Binding::cast(entry) {
      if let Some(component) = binding.path().and_then(|path| path.components().next())
        && !component.range().contains_range(word)
        && let Some(name) = component.static_name()
      {
        given.insert(name.into_owned());
      }
    } else if let Some(inherit) = Inherit::cast(entry) {
      for component in inherit.attributes() {
        if !component.range().contains_range(word)
          && let Some(name) = component.static_name()
        {
          given.insert(name.into_owned());
        }
      }
    }
  }
  given
}

fn inherited(input: &Input<'_>, inherit: Inherit<'_, '_>, word: TextRange) -> (Vec<Item>, bool) {
  let mut listed = HashSet::new();
  for component in inherit.attributes() {
    if !component.range().contains_range(word)
      && let Some(name) = component.static_name()
    {
      listed.insert(name.into_owned());
    }
  }
  let (mut items, incomplete) = inherit_source(inherit).map_or_else(
    || (inherit_scope_items(input, inherit), false),
    |source| {
      let pending = request_value(input, source, &[]);
      let (items, cut) = member_items(input, &type_of(input.db, input.file, source.id()), "");
      (items, cut || pending)
    },
  );
  items.retain(|item| !listed.contains(&item.label));
  (items, incomplete)
}

/// The names a plain `inherit` can read: those of the scope around its
/// set or `let`, and of the `with`s there.
fn inherit_scope_items(input: &Input<'_>, inherit: Inherit<'_, '_>) -> Vec<Item> {
  let container = inherit.syntax().parent();
  let scope = container
    .and_then(|container| input.map.scope_of_node(container.id()))
    .and_then(|scope| input.map.scope(scope).parent)
    .unwrap_or_else(|| input.map.scope_at(inherit.syntax().range().start()));
  let mut seen = HashSet::new();
  let mut items = lexical(input, scope, &mut seen);
  items.extend(with_items(input, scope, &mut seen, &HashSet::new()));
  items
}

/// Completes the entries of the directory a path literal is typed in.
fn complete_path(input: &Input<'_>) -> Option<Found> {
  let text = input.parsed.text();
  let offset = input.offset.as_usize();
  let is_path = paths::is_path_char;
  let start = text[..offset]
    .char_indices()
    .rev()
    .take_while(|(_, c)| is_path(*c))
    .last()
    .map_or(offset, |(index, _)| index);
  let typed = &text[start..offset];
  let rooted = ["./", "../", "/", "~/"]
    .iter()
    .any(|root| typed.starts_with(root));
  if !rooted || text[..start].ends_with(['}', '"', '\'']) {
    return None;
  }
  let token = input.parsed.token_at_offset(input.offset).left_biased();
  if token.is_some_and(|token| {
    in_comment_or_text(token, input.offset) || matches!(token.kind(), SyntaxKind::StringFragment)
  }) {
    return None;
  }
  if typed == "/" && significant_before(input.parsed, text_size(start)).is_some_and(ends_operand) {
    // `a /`: a division being typed, not the root directory.
    return None;
  }
  let slash = typed.rfind('/')?;
  let (dir_text, name_prefix) = typed.split_at(slash + 1);
  let end = text[offset..]
    .char_indices()
    .find(|(_, c)| !is_path(*c) || *c == '/')
    .map_or(text.len(), |(index, _)| offset + index);
  let range = TextRange::new(text_size(start + slash + 1), text_size(end));
  // A path whose directory cannot be listed, or a document without one,
  // still is a path: it gets no items rather than names.
  let items = input
    .dir
    .and_then(|base| resolve_literal(dir_text, base))
    .and_then(|dir| directory_items(&dir, name_prefix, Directory::Nix))
    .unwrap_or_default();
  Some(Found {
    range,
    items,
    incomplete: false,
  })
}

#[derive(Clone, Copy)]
enum Directory<'a> {
  Nix,
  // Bash edits replace the entire word, including the directory prefix.
  Package(&'a str),
}

fn directory_items(dir: &Path, prefix: &str, context: Directory<'_>) -> Option<Vec<Item>> {
  let limit = match context {
    Directory::Nix => usize::MAX,
    Directory::Package(_) => 2048,
  };
  let mut items = Vec::new();
  for entry in fs::read_dir(dir).ok()?.take(limit).flatten() {
    let Ok(name) = entry.file_name().into_string() else {
      continue;
    };
    if !name.starts_with(prefix) || !name.chars().all(paths::is_path_char) {
      continue;
    }
    let kind = entry.file_type().ok();
    let directory = kind.as_ref().is_some_and(fs::FileType::is_dir);
    let suffix = if directory { "/" } else { "" };
    let item_kind = if directory {
      lsp::CompletionItemKind::Folder
    } else {
      lsp::CompletionItemKind::File
    };
    let item = match context {
      Directory::Nix => {
        if name.starts_with('.') && !prefix.starts_with('.') {
          continue;
        }
        Item::new(format!("{name}{suffix}"), item_kind)
      },
      Directory::Package(base) => {
        if name.contains('~') || kind.is_none_or(|k| k.is_symlink()) {
          continue;
        }
        Item::new(format!("{base}{name}{suffix}"), item_kind).detail("Package source")
      },
    };
    items.push(item.sorted(u8::from(!directory), 0));
  }
  items.sort_by(|left, right| left.label.cmp(&right.label));
  Some(items)
}

/// Returns whether `token` can end an operand, so a `/` after it divides.
fn ends_operand(token: TokenNode<'_, '_>) -> bool {
  matches!(
    token.kind(),
    SyntaxKind::Identifier
      | SyntaxKind::Integer
      | SyntaxKind::Float
      | SyntaxKind::Path
      | SyntaxKind::RightParen
      | SyntaxKind::RightBracket
      | SyntaxKind::RightBrace
      | SyntaxKind::Quote
      | SyntaxKind::IndentedQuote
  )
}
