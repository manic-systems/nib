use std::collections::BTreeMap;

use nib_analysis::{
  Db,
  Parsed,
  ScopeMap,
  SourceFile,
  callee::{self, Derivation},
  nixon::{
    SyntaxKind,
    TextRange,
    TextSize,
    ast::{Apply, AstNode as _, BinaryOperator, Binding, Expression, StringExpression},
  },
  origin,
  phase::{self, PhaseBinding},
  resolve::unparenthesise,
};
use tree_sitter::Node;

use crate::{bash, shell::Script};

/// What the shell expects at the cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
  /// Command name, including a partial word.
  Command,
  /// Name inside a parameter expansion.
  Variable,
  /// First argument to stdenv's `runHook`.
  Hook,
  /// A literal operand that may name a source file.
  Argument,
  /// A dash-prefixed argument before the end of options.
  Option,
}

/// A word in a literal derivation phase.
pub struct Cursor<'a> {
  /// Enclosing derivation.
  pub build:   crate::build::Build<'a>,
  /// Enclosing phase or hook.
  pub phase:   PhaseBinding<'a>,
  /// Syntactic role in Bash.
  pub kind:    Kind,
  /// Nix replacement range, excluding quotes and expansion delimiters.
  pub range:   TextRange,
  /// Original word at that range.
  pub text:    &'a str,
  /// Part of the literal word before the cursor.
  pub prefix:  &'a str,
  /// Wrapper command or option accepting the current word.
  pub wrapper: Option<crate::wrapper::Position>,
  /// Visible phase functions or variables and their declaration sites.
  pub locals:  BTreeMap<&'a str, TextRange>,
}

fn slice(parsed: &Parsed, range: TextRange) -> &str {
  &parsed.text()[range.start().as_usize()..range.end().as_usize()]
}

/// Classifies a Bash word at a Nix byte offset.
///
/// Returns `None` outside a recognised phase or when the word cannot
/// be mapped to contiguous literal source.
#[must_use]
pub fn cursor_at<'a>(
  db: &'a dyn Db,
  file: SourceFile,
  parsed: &'a Parsed,
  scopes: &'a ScopeMap,
  offset: TextSize,
) -> Option<Cursor<'a>> {
  let (drv, phase, mut script) = phase_at(db, file, parsed, scopes, offset)?;
  let cursor = script.cursor(offset)?;
  let text = &mut script.text;
  // Give an empty command or lone dollar sign a node in the temporary tree.
  text.insert(cursor, 'x');
  // Complete an unfinished braced expansion without consuming the rest
  // of the phase. This closing brace only exists in the parser input.
  let identifier = |c: char| c.is_ascii_alphanumeric() || c == '_';
  if text[..cursor].trim_end_matches(identifier).ends_with("${") {
    let rest = text[cursor..].trim_start_matches(identifier);
    if rest.is_empty() || rest.starts_with(['"', ' ', '\t', '\n']) {
      text.insert(text.len() - rest.len(), '}');
    }
  }
  let tree = bash::parse(text)?;
  let root = tree.root_node();
  let leaf = root.named_descendant_for_byte_range(cursor, cursor + 1)?;
  let (kind, span) = classify(text, leaf, cursor)?;
  // Remove the inserted letter. Any synthetic closing brace is after the
  // variable name and does not affect this range or earlier declarations.
  if !span.contains(&cursor) {
    return None;
  }
  let original = span.start..span.end - 1;
  let range = if original.is_empty() {
    TextRange::new(offset, offset)
  } else {
    script.source_range(original)?
  };
  let word = slice(parsed, range);
  // After indentation stripping the preceding newline may touch a word
  // that starts *after* the actual Nix cursor. Never edit across that gap.
  let prefix = word.get(..offset.as_usize().checked_sub(range.start().as_usize())?)?;
  let mut locals = BTreeMap::new();
  if matches!(kind, Kind::Variable | Kind::Command) {
    let variable = kind == Kind::Variable;
    let visible = |n: Node<'_>| {
      !matches!(
        n.kind(),
        "function_definition" | "subshell" | "command_substitution" | "process_substitution"
      ) || n.byte_range().contains(&cursor)
    };
    for node in bash::nodes(root, visible).take_while(|node| node.start_byte() < cursor) {
      let name = match (variable, node.kind()) {
        (false, "function_definition") => node.child_by_field_name("name"),
        (true, "variable_assignment") if node.parent().is_none_or(|p| p.kind() != "command") => {
          node.child_by_field_name("name")
        },
        (true, "for_statement") => node.child_by_field_name("variable"),
        (true, "variable_name")
          if node
            .parent()
            .is_some_and(|p| p.kind() == "declaration_command") =>
        {
          Some(node)
        },
        _ => None,
      };
      if let Some(name) = name.filter(|n| n.end_byte() <= cursor)
        && let Some(range) = script.source_range(name.byte_range())
      {
        locals.insert(slice(parsed, range), range);
      }
    }
  }
  let build = crate::build::Build::new(db, file, parsed, scopes, drv);
  let wrapper = (|| {
    if kind == Kind::Command {
      if locals.contains_key(word) {
        return None;
      }
      return crate::wrapper::Position::new(&build, word);
    }
    if !matches!(kind, Kind::Argument | Kind::Option) {
      return None;
    }
    let node = std::iter::successors(Some(leaf), Node::parent).find(|n| n.kind() == "command")?;
    let command = bash::Command::read(&script.text, node)?;
    let mut pos = crate::wrapper::Position::new(&build, script.static_text(&command.name)?)?;
    let i = command
      .args
      .iter()
      .position(|w| w.range.contains(&cursor))?;
    pos.consume(&build, &script, &command.args[..i]).ok()?;
    if pos.option {
      pos.select(word, i);
    }
    Some(pos)
  })();
  Some(Cursor {
    build,
    wrapper,
    phase,
    kind,
    range,
    text: word,
    prefix,
    locals,
  })
}

// A quoted word may have a string_content leaf. Check the entire argument
// for expansions and escapes before stripping the surrounding quotes.
fn classify(text: &str, leaf: Node<'_>, cursor: usize) -> Option<(Kind, std::ops::Range<usize>)> {
  if leaf.kind() == "variable_name"
    && matches!(leaf.parent()?.kind(), "simple_expansion" | "expansion")
  {
    return Some((Kind::Variable, leaf.byte_range()));
  }
  let word = if leaf.kind() == "string_content" {
    leaf.parent()?
  } else {
    leaf
  };
  let literal = bash::literal(text, word)?;
  let start = word.start_byte() + usize::from(matches!(word.kind(), "string" | "raw_string"));
  let span = start..start + literal.len();
  let parent = word.parent()?;
  if parent.kind() == "command_name" {
    return Some((Kind::Command, span));
  }
  if parent.kind() == "command" {
    let mut options = true;
    for (index, arg) in parent
      .children_by_field_name("argument", &mut parent.walk())
      .enumerate()
    {
      if arg == word {
        if index == 0 && bash::literal(text, parent.child_by_field_name("name")?) == Some("runHook")
        {
          return Some((Kind::Hook, span));
        }
        // Ignore the temporary letter even when pointing at the first dash.
        let first = start + usize::from(start == cursor);
        let flag = options && text.as_bytes().get(first) == Some(&b'-');
        return Some((if flag { Kind::Option } else { Kind::Argument }, span));
      }
      if bash::literal(text, arg) == Some("--") {
        options = false;
      }
    }
  }
  None
}

fn phase_at<'a>(
  db: &dyn Db,
  file: SourceFile,
  parsed: &'a Parsed,
  scopes: &ScopeMap,
  offset: TextSize,
) -> Option<(Derivation<'a>, PhaseBinding<'a>, Script)> {
  use nib_analysis::nixon::TokenAtOffset;
  let token = match parsed.token_at_offset(offset) {
    TokenAtOffset::Single(t) => t,
    TokenAtOffset::Between(l, r) => {
      if l.kind() == SyntaxKind::StringFragment {
        l
      } else {
        r
      }
    },
    TokenAtOffset::None => return None,
  };
  let string = StringExpression::cast(token.parent())?;
  let binding = phase_binding(parsed, scopes, string)?;
  let set = callee::set_of(binding)?;
  let call = set.syntax().ancestors().find_map(Apply::cast)?;
  let drv = Derivation::for_phase(db, file, call, scopes, parsed)?;
  if drv.attrs.syntax() != set.syntax() {
    return None;
  }
  let phase = phase::scripts(drv).find(|s| s.binding.syntax() == binding.syntax())?;
  Some((drv, phase, Script::project(string)?))
}

// Follow only expressions that pass the string through to the phase.
// Project the active fragment alone, without assuming a branch is taken.
pub(crate) fn phase_binding<'a>(
  parsed: &'a Parsed,
  scopes: &ScopeMap,
  string: StringExpression<'a, 'a>,
) -> Option<Binding<'a, 'a>> {
  let mut node = string.syntax();
  loop {
    let parent = node.parent()?;
    if let Some(binding) = Binding::cast(parent) {
      return (binding.value()?.syntax() == node).then_some(binding);
    }
    match Expression::cast(parent)? {
      Expression::Parenthesized(_) => {},
      Expression::Binary(op) if op.operator() == Some(BinaryOperator::Add) => {},
      Expression::IfThenElse(branch) if branch.condition()?.syntax() != node => {},
      Expression::LetIn(expr) if expr.body()?.syntax() == node => {},
      Expression::With(expr) if expr.body()?.syntax() == node => {},
      Expression::Apply(call) if call.argument()?.syntax() == node => {
        let inner = Apply::cast(unparenthesise(call.function()?.syntax()))?;
        let function = origin::resolve(scopes, parsed.document(), inner.function()?.syntax());
        if !function.library("strings", "optionalString") {
          return None;
        }
      },
      _ => return None,
    }
    node = parent;
  }
}
