//! Prefer the innermost call. In `f { a = 1;
//!  }` show accepted keys.
//! In `f a b` select the current argument or the next one after whitespace.

use gen_lsp_types as lsp;
use nib_analysis::{
  Database,
  SourceFile,
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextSize,
    ast::{Apply, AstNode as _, Binding, Expression, Lambda, Select},
  },
  parse,
  scope::Resolution,
  scopes,
  syntax::{previous_significant, trimmed_range},
  types::{Field, Function, Limits, Type, parameter_of, show, type_of},
};
use nib_eval::Builtins;

use crate::{
  Client,
  Error,
  Handler,
  Snapshot,
  ide::{self, FieldInfo, cursor::At, describe},
};

pub(crate) struct SignatureHelp;

impl Handler for SignatureHelp {
  type Request = lsp::SignatureHelpRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.signature_help_provider = Some(lsp::SignatureHelpOptions {
      trigger_characters: Some(vec![" ".to_owned(), "{".to_owned()]),
      retrigger_characters: Some(vec![";".to_owned()]),
      ..lsp::SignatureHelpOptions::default()
    });
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::SignatureHelpParams,
  ) -> Result<Option<lsp::SignatureHelp>, Error> {
    let Some(at) = At::of(&snapshot, &params.text_document_position_params)? else {
      return Ok(None);
    };
    if let Some(site) = nib_lint::hooks::cursor_at(
      &snapshot.db,
      at.document.file,
      &at.analysis.parsed,
      &at.analysis.map,
      at.offset,
    ) && let Some(pos) = site.wrapper
    {
      let sig = pos.signature;
      let shown = Shown {
        label:      sig.label(),
        parameters: sig.args.iter().map(|s| ((*s).to_owned(), None)).collect(),
        doc:        Some(sig.doc.to_owned()),
        active:     pos.active,
      };
      return Ok(Some(shown.to_lsp(snapshot.client.hover_markdown)));
    }
    let input = Input {
      snapshot: &snapshot,
      db:       &snapshot.db,
      file:     at.document.file,
      builtins: &snapshot.builtins,
      offset:   at.offset,
    };
    let Some(shown) = signature_at(&input) else {
      return Ok(None);
    };
    Ok(Some(shown.to_lsp(snapshot.client.hover_markdown)))
  }
}

struct Input<'a> {
  snapshot: &'a Snapshot,
  db:       &'a Database,
  file:     SourceFile,
  builtins: &'a Builtins,
  offset:   TextSize,
}

#[derive(Debug, Default)]
struct Shown {
  label:      String,
  parameters: Vec<(String, Option<String>)>,
  doc:        Option<String>,
  active:     Option<usize>,
}

impl Shown {
  fn to_lsp(&self, markdown: bool) -> lsp::SignatureHelp {
    let documentation = |text: &String| ide::documentation(text.clone(), markdown);
    let active = self
      .active
      .and_then(|active| u32::try_from(active).ok())
      .map_or(lsp::ActiveParameter::Null, lsp::ActiveParameter::Int);
    let signature = lsp::SignatureInformation {
      label:            self.label.clone(),
      documentation:    self.doc.as_ref().map(documentation),
      parameters:       Some(
        self
          .parameters
          .iter()
          .map(|(label, doc)| {
            lsp::ParameterInformation {
              label:         lsp::ParameterInformationLabel::String(label.clone()),
              documentation: doc.as_ref().map(documentation),
            }
          })
          .collect(),
      ),
      active_parameter: Some(active),
    };
    lsp::SignatureHelp {
      signatures:       vec![signature],
      active_signature: Some(0),
      active_parameter: Some(active),
    }
  }
}

fn signature_at(input: &Input<'_>) -> Option<Shown> {
  let parsed = parse(input.db, input.file);
  let offset = input.offset;
  // The token before the cursor decides; a cursor right after `{` or a
  // space is inside the call.
  let token = parsed.token_at_offset(offset).left_biased()?;
  if matches!(
    token.kind(),
    SyntaxKind::LineComment
      | SyntaxKind::BlockComment
      | SyntaxKind::DocComment
      | SyntaxKind::StringFragment
  ) {
    return None;
  }
  let start = token.parent();
  for node in std::iter::once(start).chain(start.ancestors()) {
    if node.kind() == SyntaxKind::AttributeSet && trimmed_range(node).start() < offset {
      // A set no field of is known shows the call as curried.
      if let Some(shown) = formals_call(input, node) {
        return Some(shown);
      }
    }
    if let Some(apply) = Apply::cast(node) {
      let in_function = apply
        .function()
        .is_some_and(|function| trimmed_range(function.syntax()).end() >= offset);
      if !in_function {
        return curried_call(input, apply);
      }
    }
  }
  // `f |`: a function followed by a space, before its first argument, or
  // a call followed by one.
  let before = previous_significant(token)
    .filter(|_| token.kind() == SyntaxKind::Whitespace && token.range().start() < offset);
  let head = before
    .or_else(|| (token.kind() != SyntaxKind::Whitespace).then_some(token))
    .filter(|token| token.range().end() < offset)?;
  let mut expression = head.parent();
  while let Some(parent) = expression.parent()
    && Expression::cast(parent).is_some()
    && trimmed_range(parent).end() == head.range().end()
  {
    expression = parent;
  }
  // `f a |`: after the last argument, the next one.
  if let Some(apply) = Apply::cast(expression) {
    return curried_call(input, apply);
  }
  Expression::cast(expression)?;
  let ty = type_of(input.db, input.file, expression.id());
  let function = ty.as_function()?;
  curried(input, expression, function, 0)
}

fn formals_call(input: &Input<'_>, set: Node<'_, '_>) -> Option<Shown> {
  let (call, args) = ide::arguments(input.snapshot, input.file, set)?;
  let mut fields = args.parameter.fields().into_iter().collect::<Vec<_>>();
  if args.package {
    fields.sort_by_key(|(_, field)| field.optional);
  }
  if fields.is_empty() {
    return None;
  }
  let head = call.function()?;
  let mut shown = Shown {
    doc: documentation(input, head.syntax()),
    ..Shown::default()
  };
  let mut parts = Vec::new();
  for (name, field) in &fields {
    let info = FieldInfo::of(input.db, field);
    let default = ide::argument_default(input.db, field);
    let label = match (default, field.optional) {
      (Some(default), _) => format!("{name} ? {default}"),
      (None, true) => format!("{name} ? …"),
      (None, false) => (*name).to_owned(),
    };
    parts.push(label.clone());
    let doc = match (info.doc, info.short) {
      (Some(doc), _) => Some(doc),
      (None, Some(ty)) => Some(format!("`{ty}`")),
      (None, None) => None,
    };
    shown.parameters.push((label, doc));
  }
  if !args.parameter.is_closed() {
    parts.push("...".to_owned());
  }
  shown.label = format!("{} {{ {} }}", head_text(head.syntax()), parts.join(", "));
  // The key under the cursor, if it is one of the parameters.
  let key = set
    .child_nodes()
    .filter_map(Binding::cast)
    .find_map(|binding| {
      let range = binding.syntax().range();
      if range.start() > input.offset || range.end() < input.offset {
        return None;
      }
      binding.path()?.components().next()?.static_name()
    });
  shown.active = key.and_then(|key| fields.iter().position(|(name, _)| *name == key));
  Some(shown)
}

fn curried_call(input: &Input<'_>, apply: Apply<'_, '_>) -> Option<Shown> {
  // Climb to the top of the chain: `f a b` is `(f a) b`.
  let mut top = apply;
  while let Some(parent) = top.syntax().parent().and_then(Apply::cast)
    && parent
      .function()
      .is_some_and(|function| function.syntax() == top.syntax())
  {
    top = parent;
  }
  let mut arguments = Vec::new();
  let mut head = top.syntax();
  while let Some(call) = Apply::cast(head) {
    arguments.push(call.argument()?.syntax());
    head = call.function()?.syntax();
  }
  arguments.reverse();
  let offset = input.offset;
  let active = arguments
    .iter()
    .position(|argument| trimmed_range(*argument).contains_inclusive(offset))
    .unwrap_or(arguments.len());
  let ty = type_of(input.db, input.file, head.id());
  let function = ty.as_function()?;
  curried(input, head, function, active)
}

/// Returns the curried parameters of `function` unless `active` is past the
/// last one.
fn curried(
  input: &Input<'_>,
  head: Node<'_, '_>,
  function: &Function,
  active: usize,
) -> Option<Shown> {
  let mut shown = Shown {
    doc: documentation(input, head),
    active: Some(active),
    ..Shown::default()
  };
  let names = builtin_of(input, head).map_or_else(Vec::new, |builtin| builtin.args.clone());
  let mut labels = Vec::new();
  if let Some(signature) = &function.signature {
    let lambdas = function
      .closure
      .as_ref()
      .map_or_else(Vec::new, |closure| lambda_chain(input.db, closure.lambda));
    let view = parameter_types(input.db, function, signature.parameters.len());
    for (index, ty) in view.iter().enumerate() {
      let ty = show(input.db, ty, Limits::SHORT);
      let name = names
        .get(index)
        .cloned()
        .or_else(|| lambdas.get(index).map(|lambda| lambda.0.clone()));
      labels.push(name.map_or_else(|| ty.clone(), |name| format!("{name} :: {ty}")));
    }
  } else if let Some(closure) = &function.closure {
    for (label, doc) in lambda_chain(input.db, closure.lambda) {
      labels.push(label);
      shown.parameters.push((String::new(), doc));
    }
  }
  if shown.parameters.len() < labels.len() {
    shown.parameters.resize(labels.len(), (String::new(), None));
  }
  for (parameter, label) in shown.parameters.iter_mut().zip(&labels) {
    parameter.0.clone_from(label);
  }
  shown.label = std::iter::once(head_text(head))
    .chain(labels.iter().map(|label| {
      if label.contains(' ') && !label.starts_with('{') {
        format!("({label})")
      } else {
        label.clone()
      }
    }))
    .collect::<Vec<_>>()
    .join(" ");
  (active < labels.len()).then_some(shown)
}

fn parameter_types(db: &Database, function: &Function, count: usize) -> Vec<Type> {
  let mut types = Vec::new();
  let mut current = Type::Function(std::sync::Arc::new(function.clone()));
  for _ in 0..count {
    let Some(function) = current.as_function() else {
      break;
    };
    if function.signature.is_none() {
      break;
    }
    types.push(parameter_of(db, function));
    current = nib_analysis::types::result_of(db, function);
  }
  types
}

/// The parameters of a lambda and the lambdas its body is: a name, or the
/// formals as written, each with the doc comment above it.
fn lambda_chain(db: &Database, lambda: nib_analysis::types::Expr) -> Vec<(String, Option<String>)> {
  let parsed = parse(db, lambda.file);
  let mut current = parsed
    .document()
    .element(lambda.node)
    .and_then(Element::as_node)
    .and_then(Lambda::cast);
  let mut chain = Vec::new();
  while let Some(lambda) = current {
    let label = lambda.formal_set().map_or_else(
      || {
        lambda
          .argument()
          .map_or_else(|| "_".to_owned(), |name| name.text().to_owned())
      },
      |set| {
        let mut formals = set
          .formals()
          .filter_map(|formal| {
            let name = formal.name()?.text().to_owned();
            Some(
              describe::formal_default(formal.syntax())
                .map_or_else(|| name.clone(), |default| format!("{name} ? {default}")),
            )
          })
          .collect::<Vec<_>>();
        if set.has_ellipsis() {
          formals.push("...".to_owned());
        }
        format!("{{ {} }}", formals.join(", "))
      },
    );
    chain.push((label, None));
    current = lambda.body().and_then(|body| {
      match body {
        Expression::Lambda(lambda) => Some(lambda),
        _ => None,
      }
    });
    if chain.len() >= 16 {
      break;
    }
  }
  chain
}

/// The text a call names its function by, cut short.
fn head_text(head: Node<'_, '_>) -> String {
  ide::short_text(head.text().trim())
}

/// The builtin `head` names: `map`, `builtins.map`, or a name from `with
/// builtins;`.
fn builtin_of<'a>(input: &Input<'a>, head: Node<'_, '_>) -> Option<&'a nib_eval::Builtin> {
  let field = head_field(input, head);
  if let Some(name) = field.as_ref().and_then(ide::builtin_field) {
    return ide::builtin(input.builtins, name);
  }
  let map = scopes(input.db, input.file);
  let reference = map.reference_by_element(head.id())?;
  matches!(reference.resolution, Resolution::Global)
    .then(|| ide::builtin_of_global(input.builtins, &reference.name))
    .flatten()
}

/// The attribute `head` selects or reads through `with`, if it does.
fn head_field(input: &Input<'_>, head: Node<'_, '_>) -> Option<Field> {
  if let Some(select) = Select::cast(head) {
    let path = select.path()?;
    let last = path.components().last()?.range();
    return ide::path_attribute(input.db, input.file, path, last)?
      .field()
      .cloned();
  }
  let map = scopes(input.db, input.file);
  let reference = map.reference_by_element(head.id())?;
  let Resolution::With(withs) = &reference.resolution else {
    return None;
  };
  withs.iter().find_map(|with| {
    ide::with_namespace(input.db, input.file, &map, *with)
      .field(&reference.name)
      .cloned()
  })
}

fn documentation(input: &Input<'_>, head: Node<'_, '_>) -> Option<String> {
  if let Some(builtin) = builtin_of(input, head) {
    return builtin.doc.as_ref().map(|doc| doc.trim().to_owned());
  }
  if let Some(field) = head_field(input, head) {
    return FieldInfo::of(input.db, &field).doc;
  }
  let map = scopes(input.db, input.file);
  let reference = map.reference_by_element(head.id())?;
  let Resolution::Definition(id) = reference.resolution else {
    return None;
  };
  let parsed = parse(input.db, input.file);
  let element = |id| parsed.document().element(id).and_then(Element::as_node);
  describe::definition_doc(map.definition(id), &element)
}
