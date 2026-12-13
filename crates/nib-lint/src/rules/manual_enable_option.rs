use nib_analysis::{
  callee::{global_name, single_name},
  nixon::{
    Node,
    SyntaxKind,
    ast::{Apply, AstNode as _, AttributeEntry, AttributeSet, Expression, StringExpression},
  },
  origin::{self, Origin},
  scope::Resolution,
  syntax::has_comment,
};

use crate::{Context, Fix, TextEdit, edit::trimmed_range};

define_rule! {
  MANUAL_ENABLE_OPTION {
    name: "manual-enable-option",
    summary: "Boolean option suited to `mkEnableOption`",
    category: Style,
    default: On(Warning),
    check: nodes(Apply => check),
  }
}

// Bare names may be supplied directly by function parameters or a with.
fn library(context: &Context<'_>, node: Node<'_, '_>, module: &str, name: &str) -> bool {
  let origin = origin::of(context.db(), context.file(), node.id());
  if origin.library(module, name) {
    return true;
  }
  matches!(origin, Origin::Package(path) | Origin::Parameter(path)
    if path==[module,name] || path==[name])
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(apply) = Apply::cast(node) else {
    return;
  };
  let (Some(function), Some(Expression::AttributeSet(set))) = (apply.function(), apply.argument())
  else {
    return;
  };
  let Some(callee) = Callee::of(context, function) else {
    return;
  };
  let Some(declared) = Declared::of(context, set) else {
    return;
  };
  let range = trimmed_range(node);
  let replacement = callee.replacement(context, node);
  let diagnostic = context.report(range, format!("use `mkEnableOption \"{}\"`", declared.name));
  let Some(replacement) = replacement else {
    return;
  };
  if has_comment(node) {
    return;
  }
  let text = format!("{replacement} \"{}\"", declared.name);
  let title = if declared.has_example {
    format!("Use `{replacement}`")
  } else {
    format!("Use `{replacement}` (adds `example = true`)")
  };
  diagnostic.fix(Fix::unsafe_(title, vec![TextEdit::replace(range, text)]));
}

enum Callee<'a> {
  // Preserve the qualifier when replacing `mkOption`.
  Selected { function: Node<'a, 'a> },
  Bare { function: Node<'a, 'a> },
}

impl<'a> Callee<'a> {
  fn of(context: &Context<'_>, expr: Expression<'a, 'a>) -> Option<Self> {
    let function = expr.syntax();
    if !library(context, function, "options", "mkOption") {
      return None;
    }
    match expr {
      Expression::Select(_) => Some(Self::Selected { function }),
      Expression::Literal(_) => Some(Self::Bare { function }),
      _ => None,
    }
  }

  fn replacement(&self, context: &Context<'a>, node: Node<'a, 'a>) -> Option<String> {
    match self {
      Self::Selected { function } => {
        let range = trimmed_range(*function);
        let text = &context.text()[range.start().as_usize()..range.end().as_usize()];
        let kept = text.strip_suffix("mkOption")?;
        Some(format!("{kept}mkEnableOption"))
      },
      Self::Bare { function } => {
        let reference = context.scopes().reference_by_element(function.id())?;
        let scope = context.scopes().scope_at(trimmed_range(node).start());
        let sibling = context.scopes().lookup(scope, "mkEnableOption");
        match &reference.resolution {
          // Bound in the same group of bindings, such as the parameters of one
          // function, so the two names travel together.
          Resolution::Definition(id)
            if sibling.is_some_and(|other| {
              context.scopes().definition(other).scope == context.scopes().definition(*id).scope
            }) =>
          {
            Some("mkEnableOption".to_owned())
          },
          Resolution::With(_) if sibling.is_none() => Some("mkEnableOption".to_owned()),
          _ => crate::rules::support::lib_function(context, node, "mkEnableOption"),
        }
      },
    }
  }
}

struct Declared {
  // Source between the quotes, including escapes.
  name:        String,
  has_example: bool,
}

impl Declared {
  fn of(context: &Context<'_>, set: AttributeSet<'_, '_>) -> Option<Self> {
    if set.is_recursive() {
      return None;
    }
    let mut type_seen = false;
    let mut default_seen = false;
    let mut has_example = false;
    let mut name = None;
    for entry in set.entries() {
      let AttributeEntry::Binding(binding) = entry else {
        return None;
      };
      let (attribute, _) = single_name(binding)?;
      let value = binding.value()?;
      match attribute.as_ref() {
        "type" if !type_seen => {
          library(context, value.syntax(), "types", "bool").then_some(())?;
          type_seen = true;
        },
        "default" if !default_seen => {
          (global_name(context.scopes(), value.syntax()) == Some("false")).then_some(())?;
          default_seen = true;
        },
        "example" if !has_example => {
          (global_name(context.scopes(), value.syntax()) == Some("true")).then_some(())?;
          has_example = true;
        },
        "description" if name.is_none() => {
          let Expression::String(string) = value else {
            return None;
          };
          name = Some(enable_name(string)?);
        },
        _ => return None,
      }
    }
    (type_seen && default_seen).then_some(())?;
    Some(Self {
      name: name?,
      has_example,
    })
  }
}

fn enable_name(string: StringExpression<'_, '_>) -> Option<String> {
  const PREFIX: &str = "Whether to enable ";
  let children: Vec<_> = string
    .syntax()
    .children()
    .filter(|element| !element.kind().is_trivia())
    .collect();
  // Opening quote, parts, closing quote.
  let (first, rest) = children.split_first()?;
  let (last, parts) = rest.split_last()?;
  if first.kind() != SyntaxKind::Quote || last.kind() != SyntaxKind::Quote {
    return None;
  }
  let source = string.syntax().text();
  let open = source.find('"')?;
  let close = source.rfind('"')?;
  if parts.is_empty() || close <= open {
    return None;
  }
  let body = &source[open + 1..close];
  let name = body.strip_prefix(PREFIX)?.strip_suffix('.')?;
  // `\.` is an escaped dot: the value would not end in a plain dot.
  if name.ends_with('\\') {
    return None;
  }
  Some(name.to_owned())
}
