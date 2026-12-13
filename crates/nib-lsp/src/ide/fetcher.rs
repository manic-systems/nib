//! Build the fetcher in isolation with a placeholder hash. Rebind free
//! names transitively in a `let`. Treat top-level parameters as package
//! attributes and overlay arguments (`final: prev:`) as the package set.
//! Approximate `mkDerivation (finalAttrs: { ... })` with its result set
//! so `finalAttrs.version` works. Give up on unresolved function parameters
//! and names supplied by `with`.

use std::{collections::BTreeMap, path::Path};

use nib_analysis::{
  Parsed,
  ScopeMap,
  callee::{Derivation, binding},
  hash::{HashAlgorithm, parse},
  nixon::{
    ElementId,
    Node,
    SyntaxKind,
    TextRange,
    TextSize,
    TokenAtOffset,
    ast::{
      Apply,
      AstNode as _,
      AttributeComponent,
      AttributeEntry,
      AttributeSet,
      Expression,
      Lambda,
    },
  },
  origin::{self, Origin},
  resolve::unparenthesise,
  scope::{DefinitionId, DefinitionKind, ReferenceKind, Resolution, SiteKind},
  syntax::{is_identifier, plain_string, quote, trimmed_range},
};

const HASH_NAMES: [&str; 2] = ["hash", "sha256"];

const OUTPUT_HASH: &str = "outputHash";

/// The placeholders written instead of a hash, which the build reports a
/// mismatch for like any other wrong hash.
const PLACEHOLDERS: [&str; 3] = ["lib.fakeHash", "lib.fakeSha256", "lib.fakeSha512"];

/// What the build uses as the hash: the all-zero SHA-256, `lib.fakeHash`.
/// Every fetcher accepts an SRI hash in any of [`HASH_NAMES`], unlike an
/// empty string, which some take for "no hash given".
const ZERO: &str = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// The name the package set is bound to in the expression, which no Nix
/// file uses.
const PACKAGES: &str = "__nibPackages";

/// Skip standalone builds when extracting the call would require more bindings.
const MAX_BINDINGS: usize = 64;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HashFill {
  /// Name the call when the cursor is outside its hash binding.
  pub callee:     Option<String>,
  /// Whether a real hash is there, which the action updates, rather than
  /// none or a placeholder, which it fills in.
  pub update:     bool,
  /// What the hash replaces: the value of the hash attribute, or an empty
  /// range where a new attribute goes.
  pub range:      TextRange,
  pub before:     String,
  pub after:      String,
  /// The expression to build, evaluating to the call with the placeholder
  /// hash.
  pub expression: String,
}

impl HashFill {
  #[must_use]
  pub(crate) fn text(&self, hash: &str) -> String {
    format!("{}\"{hash}\"{}", self.before, self.after)
  }
}

/// Finds the innermost fetcher around `range` that takes a hash.
/// Skip the action if the call cannot be built in isolation.
#[must_use]
pub(crate) fn hash_fill(
  db: &dyn nib_analysis::Db,
  file: nib_analysis::SourceFile,
  analysis: &super::cursor::Analysis,
  range: TextRange,
  nixpkgs: Option<&Path>,
) -> Option<HashFill> {
  let parsed = &analysis.parsed;
  // A cursor between two tokens, as on the `f` of `(fetchurl`, is in the
  // call on either side, and the right one is what the cursor is before.
  let starts = if range.is_empty() {
    match parsed.token_at_offset(range.start()) {
      TokenAtOffset::Single(token) => vec![token.parent()],
      TokenAtOffset::Between(left, right) => {
        vec![right.parent(), left.parent()]
      },
      TokenAtOffset::None => Vec::new(),
    }
  } else {
    let covering = parsed.document().covering_element(range);
    covering
      .as_node()
      .or_else(|| covering.parent())
      .into_iter()
      .collect()
  };
  starts.into_iter().find_map(|start| {
    std::iter::once(start)
      .chain(start.ancestors())
      .filter_map(Apply::cast)
      .find_map(|call| fill_call(db, file, analysis, call, range, nixpkgs))
  })
}

fn fill_call(
  db: &dyn nib_analysis::Db,
  file: nib_analysis::SourceFile,
  analysis: &super::cursor::Analysis,
  call: Apply<'_, '_>,
  cursor: TextRange,
  nixpkgs: Option<&Path>,
) -> Option<HashFill> {
  let parsed = &analysis.parsed;
  let map = &analysis.map;
  let function = unparenthesise(call.function()?.syntax());
  let (slot, update) = if let Some(drv) = Derivation::resolve(db, file, call, parsed) {
    if drv.customised {
      return None;
    }
    slot(parsed, drv.attrs, false, &[OUTPUT_HASH])?
  } else {
    let origin = origin::resolve(map, parsed.document(), function);
    if !matches!(origin, Origin::Package(_) | Origin::Local(_)) {
      return None;
    }
    let set = AttributeSet::cast(unparenthesise(call.argument()?.syntax()))?;
    slot(parsed, set, origin.fetcher().is_some(), &HASH_NAMES)?
  };
  let call_range = trimmed_range(call.syntax());
  let text = parsed.text();
  let slice = |range: TextRange| &text[range.start().as_usize()..range.end().as_usize()];
  let fill = match slot {
    Slot::Replace { value, binding } => {
      HashFill {
        callee: if binding.contains_range(cursor) {
          None
        } else {
          nib_analysis::syntax::last_name(function)
        },
        update,
        range: value,
        before: String::new(),
        after: String::new(),
        expression: String::new(),
      }
    },
    Slot::Insert { at, before } => {
      HashFill {
        callee: None,
        update,
        range: TextRange::new(at, at),
        before,
        after: ";".to_owned(),
        expression: String::new(),
      }
    },
  };
  let body = format!(
    "{}{}{}",
    slice(TextRange::new(call_range.start(), fill.range.start())),
    fill.text(ZERO),
    slice(TextRange::new(fill.range.end(), call_range.end())),
  );
  let mut closure = Closure::new(parsed, map);
  closure.close(call_range)?;
  let expression = closure.expression(&body, nixpkgs)?;
  Some(HashFill { expression, ..fill })
}

enum Slot {
  Replace {
    value:   TextRange,
    binding: TextRange,
  },
  /// A new attribute goes at `at`, after `before`.
  Insert { at: TextSize, before: String },
}

/// Returns where the hash of the call with argument `set` goes, and
/// whether a real hash is there.
fn slot(
  parsed: &Parsed,
  set: AttributeSet<'_, '_>,
  insert: bool,
  names: &[&str],
) -> Option<(Slot, bool)> {
  if let Some(binding) = names.iter().find_map(|name| binding(set, name)) {
    let value = binding.value()?;
    let update = match value {
      Expression::String(string) => {
        let text = plain_string(string)?;
        !text.is_empty() && parse(&text, HashAlgorithm::Sha256).is_none_or(|hash| !hash.is_zero())
      },
      Expression::Select(_) => {
        let text = value.syntax().text().split_whitespace().collect::<String>();
        if !PLACEHOLDERS.contains(&text.as_str()) {
          return None;
        }
        false
      },
      _ => return None,
    };
    return Some((
      Slot::Replace {
        value:   trimmed_range(value.syntax()),
        binding: trimmed_range(binding.syntax()),
      },
      update,
    ));
  }
  // A hash given by `inherit` is computed elsewhere.
  let inherits_hash = set.entries().any(|entry| {
    matches!(entry, AttributeEntry::Inherit(inherit) if inherit
      .attributes()
      .filter_map(AttributeComponent::static_name)
      .any(|name| names.contains(&name.as_ref())))
  });
  if inherits_hash || !insert {
    return None;
  }
  let last = set
    .entries()
    .filter_map(|entry| {
      match entry {
        AttributeEntry::Binding(binding) => Some(trimmed_range(binding.syntax())),
        AttributeEntry::Inherit(_) => None,
      }
    })
    .last()?;
  let text = parsed.text();
  let set_start = trimmed_range(set.syntax()).start().as_usize();
  let line_start = text[..last.start().as_usize()]
    .rfind('\n')
    .map_or(0, |at| at + 1);
  let before = if line_start <= set_start {
    // The set is on one line, which it stays on.
    " hash = ".to_owned()
  } else {
    let indent = &text[line_start..last.start().as_usize()];
    format!("\n{indent}hash = ")
  };
  Some((
    Slot::Insert {
      at: last.end(),
      before,
    },
    false,
  ))
}

/// The names an expression is closed over, with their text.
struct Closure<'a> {
  parsed:   &'a Parsed,
  map:      &'a ScopeMap,
  /// The functions whose arguments are the package set: the file's
  /// top-level function and the functions it returns directly.
  roots:    Vec<ElementId>,
  /// Each bound name, with the definitions it stands for (several when an
  /// `inherit name;` passes one on) and its text.
  bound:    BTreeMap<String, (Vec<DefinitionId>, String)>,
  /// The names used as globals, which a binding must not shadow.
  globals:  Vec<String>,
  /// Whether some text reads the package set.
  packages: bool,
}

impl<'a> Closure<'a> {
  fn new(parsed: &'a Parsed, map: &'a ScopeMap) -> Self {
    let mut roots = Vec::new();
    let mut node = parsed.root().child_nodes().next().map(unparenthesise);
    while let Some(lambda) = node.and_then(Lambda::cast) {
      roots.push(lambda.syntax().id());
      node = lambda.body().map(|body| unparenthesise(body.syntax()));
    }
    Self {
      parsed,
      map,
      roots,
      bound: BTreeMap::new(),
      globals: Vec::new(),
      packages: false,
    }
  }

  fn slice(&self, range: TextRange) -> &'a str {
    &self.parsed.text()[range.start().as_usize()..range.end().as_usize()]
  }

  /// Binds every name used in `range` but defined outside it.
  fn close(&mut self, range: TextRange) -> Option<()> {
    for reference in self.map.references_in(range) {
      match &reference.resolution {
        Resolution::Global => self.globals.push(reference.name.to_string()),
        Resolution::Unresolved => return None,
        Resolution::With(withs) => {
          // Only a `with` that comes along gives the name a value.
          let innermost = self.map.with_scope(*withs.first()?);
          if !range.contains_range(innermost.range) {
            return None;
          }
        },
        Resolution::Definition(id) => {
          let inside = self
            .map
            .definition(*id)
            .sites
            .iter()
            .all(|site| range.contains_range(site.name_range));
          if !inside {
            self.bind(*id)?;
          }
        },
      }
    }
    Some(())
  }

  fn bind(&mut self, id: DefinitionId) -> Option<()> {
    let definition = self.map.definition(id);
    let name = definition.name.to_string();
    if let Some((ids, _)) = self.bound.get(&name) {
      // Two definitions of one name cannot share the `let`.
      return ids.contains(&id).then_some(());
    }
    if self.bound.len() >= MAX_BINDINGS || !is_identifier(&name) {
      return None;
    }
    let function = self.map.scope(definition.scope).node;
    let insert = |closure: &mut Self, text: String| {
      closure.bound.insert(name.clone(), (vec![id], text));
    };
    match definition.kind {
      DefinitionKind::NamedParameter if self.roots.contains(&function) => {
        self.packages = true;
        insert(self, format!("{PACKAGES}.{name}"));
        Some(())
      },
      DefinitionKind::LambdaParameter | DefinitionKind::LambdaAlias
        if self.roots.contains(&function) =>
      {
        self.packages = true;
        insert(self, PACKAGES.to_owned());
        Some(())
      },
      DefinitionKind::LambdaParameter => {
        let body = self.fixpoint_body(function)?;
        insert(self, self.slice(body).to_owned());
        self.close(body)
      },
      DefinitionKind::Let | DefinitionKind::Rec | DefinitionKind::LegacyLet => {
        let [site] = definition.sites.as_slice() else {
          return None;
        };
        match site.kind {
          SiteKind::Binding {
            value: Some(value),
            dotted: false,
          } => {
            let value = trimmed_range(self.node(value)?);
            insert(self, self.slice(value).to_owned());
            self.close(value)
          },
          SiteKind::Inherit {
            source: Some(source),
          } => {
            let source = trimmed_range(self.node(source)?);
            insert(self, format!("({}).{name}", self.slice(source)));
            self.close(source)
          },
          SiteKind::Inherit { source: None } => {
            // `inherit name;` passes on the name from further out.
            let reference = self.map.reference_at(site.name_range.start())?;
            if reference.kind != ReferenceKind::Inherit {
              return None;
            }
            match reference.resolution {
              Resolution::Definition(outer) => {
                self.bind(outer)?;
                if let Some((ids, _)) = self.bound.get_mut(&name) {
                  ids.push(id);
                }
                Some(())
              },
              Resolution::Global => {
                self.globals.push(name);
                Some(())
              },
              _ => None,
            }
          },
          _ => None,
        }
      },
      _ => None,
    }
  }

  /// Returns the body of the function `function` when it is passed
  /// straight to a call and returns an attribute set: the fixed point of
  /// `mkDerivation (finalAttrs: { ... })` and its kin.
  fn fixpoint_body(&self, function: ElementId) -> Option<TextRange> {
    let lambda = Lambda::cast(self.node(function)?)?;
    let mut outer = lambda.syntax();
    while let Some(parent) = outer.parent()
      && parent.kind() == SyntaxKind::Parenthesized
    {
      outer = parent;
    }
    let call = Apply::cast(outer.parent()?)?;
    if call.argument()?.syntax() != outer {
      return None;
    }
    let body = unparenthesise(lambda.body()?.syntax());
    AttributeSet::cast(body).map(|set| trimmed_range(set.syntax()))
  }

  fn node(&self, id: ElementId) -> Option<Node<'a, 'a>> {
    self.parsed.document().element(id)?.as_node()
  }

  /// Returns `body` inside a `let` binding every bound name, with the
  /// package set imported from `nixpkgs` when a binding reads it.
  fn expression(&self, body: &str, nixpkgs: Option<&Path>) -> Option<String> {
    if self
      .globals
      .iter()
      .any(|name| self.bound.contains_key(name))
    {
      return None;
    }
    let mut bindings = Vec::new();
    if self.packages {
      let path = nixpkgs?.display().to_string();
      bindings.push(format!("{PACKAGES} = import {} {{ }};", quote(&path)));
    }
    for (name, (_, text)) in &self.bound {
      bindings.push(format!("{name} = {text};"));
    }
    if bindings.is_empty() {
      return Some(body.to_owned());
    }
    Some(format!("let\n  {}\nin\n{body}", bindings.join("\n  ")))
  }
}
