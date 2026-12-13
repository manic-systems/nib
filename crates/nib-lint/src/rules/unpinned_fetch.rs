use nib_analysis::{
  callee::has_entry,
  nixon::{
    Node,
    ast::{
      Apply,
      AstNode as _,
      AttributeComponent,
      AttributeEntry,
      AttributeSet,
      Expression,
      StringExpression,
      StringPart,
    },
  },
  origin::{self, Origin},
};

use crate::{Context, edit::trimmed_range};

define_rule! {
  UNPINNED_FETCH {
    name: "unpinned-fetch",
    summary: "Unpinned builtin fetch",
    category: Correctness,
    default: On(Warning),
    check: nodes(Apply => check),
  }
}

// Any one of these attributes pins the fetch.
fn pins(name: &str) -> Option<&'static [&'static str]> {
  match name {
    "fetchTarball" | "fetchurl" => Some(&["sha256"]),
    "fetchGit" | "fetchMercurial" => Some(&["rev"]),
    "fetchTree" => Some(&["rev", "narHash"]),
    _ => None,
  }
}

fn check<'a>(context: &mut Context<'a>, node: Node<'a, 'a>) {
  let Some(apply) = Apply::cast(node) else {
    return;
  };
  let (Some(function), Some(argument)) = (apply.function(), apply.argument()) else {
    return;
  };
  let Origin::Builtin(name) = origin::of(context.db(), context.file(), function.syntax().id())
  else {
    return;
  };
  let Some(pinning) = pins(&name) else {
    return;
  };
  let mut argument = argument;
  while let Expression::Parenthesized(inner) = argument {
    let Some(next) = inner.expression() else {
      return;
    };
    argument = next;
  }
  let missing = pinning.join("` or `");
  let range = trimmed_range(function.syntax());
  match argument {
    Expression::String(string) => {
      if names_commit(string) {
        return;
      }
      context.report(
        range,
        format!("pin `{name}` with a set containing `url` and `{missing}`"),
      );
    },
    Expression::AttributeSet(set) => {
      if !is_literal_set(set) || is_local_tree(&name, set) {
        return;
      }
      if pinning.iter().any(|attribute| has_entry(set, attribute)) {
        return;
      }
      if url_names_commit(set) {
        return;
      }
      context.report(range, format!("pin `{name}` with `{missing}`"));
    },
    _ => {},
  }
}

// A dynamic key could supply the missing pin.
fn is_literal_set(set: AttributeSet<'_, '_>) -> bool {
  set.entries().all(|entry| {
    match entry {
      AttributeEntry::Binding(binding) => {
        binding.path().is_some_and(|path| {
          path
            .components()
            .all(|component| component.static_name().is_some())
        })
      },
      // `inherit (src) rev;` and the like name their attributes statically.
      AttributeEntry::Inherit(inherit) => {
        inherit
          .attributes()
          .all(|component| !matches!(component, AttributeComponent::Interpolation(_)))
      },
    }
  })
}

fn is_local_tree(name: &str, set: AttributeSet<'_, '_>) -> bool {
  name == "fetchTree"
    && nib_analysis::callee::sibling_string(set, "type").as_deref() == Some("path")
}

fn url_names_commit(set: AttributeSet<'_, '_>) -> bool {
  set.entries().any(|entry| {
    let AttributeEntry::Binding(binding) = entry else {
      return false;
    };
    let is_url = binding
      .path()
      .and_then(|path| {
        let mut components = path.components();
        let first = components.next()?;
        components.next().is_none().then(|| first.static_name())?
      })
      .is_some_and(|name| name == "url");
    is_url
      && match binding.value() {
        Some(Expression::String(string)) => names_commit(string),
        _ => false,
      }
  })
}

fn names_commit(string: StringExpression<'_, '_>) -> bool {
  string.parts().any(|part| {
    match part {
      StringPart::Fragment(token) => has_commit(token.text()),
      StringPart::Interpolation(_) => false,
    }
  })
}

fn has_commit(text: &str) -> bool {
  text
    .split(|character: char| !character.is_ascii_alphanumeric())
    .any(|word| word.len() == 40 && word.bytes().all(|byte| byte.is_ascii_hexdigit()))
}
