//! Nixpkgs signature syntax for declarations and displayed types.
//!
//! ```text
//! type   := union [ "->" type ]               right associative
//! union  := prefix { "|" prefix }
//! prefix := ("AttrsOf" | "AttrSetOf" | "ListOf" | "List") atom | atom
//! atom   := "(" type ")" | "[" type "]" | "{" row "}" | Name | var
//! row    := { entry (";" | ",") } [ entry ]
//! entry  := name ["?"] "::" type | "[String]" "::" type | "..."
//! ```
//!
//! Lowercase names are type variables. Unmodelled capitalised names
//! become `Any`. In a row, `name?` marks an optional field, `[String]`
//! types all other fields and `...` leaves the set open.

use std::{collections::BTreeMap, fmt::Write as _, sync::Arc};

use super::{
  apply::{parameter_of, result_of},
  bounds::MAX_SIGNATURE_LENGTH,
  model::{Attrs, Field, Function, Lazy, Rest, Type},
};
use crate::Db;

const MAX_CHAIN: usize = 16;

/// Parses a bare type or a signature such as `lib.map :: (a -> b) -> [a] ->
/// [b]`. Accepts a single colon and trailing semicolons. Returns `None` on
/// invalid syntax or more than [`MAX_SIGNATURE_LENGTH`] bytes after trimming.
#[must_use]
pub fn parse_signature(text: &str) -> Option<Type> {
  let text = text.trim().trim_end_matches(';').trim_end();
  if text.len() > MAX_SIGNATURE_LENGTH {
    return None;
  }
  parse_type(strip_name(text))
}

fn strip_name(text: &str) -> &str {
  for separator in ["::", ":"] {
    if let Some((name, rest)) = text.split_once(separator) {
      let name = name.trim();
      let plain = !name.is_empty()
        && name
          .chars()
          .all(|c| c.is_alphanumeric() || matches!(c, '_' | '\'' | '-' | '.'));
      if plain {
        return rest;
      }
    }
  }
  text
}

/// Parses a complete bare type. Returns `None` on invalid syntax,
/// trailing tokens or more than 32 nested type levels.
#[must_use]
pub fn parse_type(text: &str) -> Option<Type> {
  let tokens = tokenise(text.trim())?;
  let mut parser = Parser {
    tokens: &tokens,
    index:  0,
    depth:  0,
  };
  let ty = parser.ty()?;
  (parser.index == tokens.len()).then_some(ty)
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Token {
  Name(String),
  Colons,
  Arrow,
  Bar,
  Question,
  Ellipsis,
  Open(char),
  Close(char),
  Separator,
}

fn tokenise(text: &str) -> Option<Vec<Token>> {
  let mut tokens = Vec::new();
  let mut chars = text.char_indices().peekable();
  while let Some((start, character)) = chars.next() {
    let token = match character {
      c if c.is_whitespace() => continue,
      ':' if chars.next_if(|(_, c)| *c == ':').is_some() => Token::Colons,
      '-' if chars.next_if(|(_, c)| *c == '>').is_some() => Token::Arrow,
      '|' => Token::Bar,
      '?' => Token::Question,
      '.' => {
        chars.next_if(|(_, c)| *c == '.')?;
        chars.next_if(|(_, c)| *c == '.')?;
        Token::Ellipsis
      },
      '(' | '[' | '{' => Token::Open(character),
      ')' | ']' | '}' => Token::Close(character),
      ';' | ',' => Token::Separator,
      '"' => {
        let mut name = String::new();
        loop {
          match chars.next()? {
            (_, '"') => break,
            (_, '\\') => name.push(chars.next()?.1),
            (_, c) => name.push(c),
          }
        }
        Token::Name(name)
      },
      c if c.is_alphabetic() || c == '_' => {
        let mut end = start + c.len_utf8();
        while let Some((index, c)) =
          chars.next_if(|(_, c)| c.is_alphanumeric() || matches!(c, '_' | '\'' | '-'))
        {
          end = index + c.len_utf8();
        }
        Token::Name(text[start..end].to_owned())
      },
      _ => return None,
    };
    tokens.push(token);
  }
  Some(tokens)
}

struct Parser<'a> {
  tokens: &'a [Token],
  index:  usize,
  depth:  usize,
}

impl Parser<'_> {
  fn peek(&self) -> Option<&Token> {
    self.tokens.get(self.index)
  }

  fn eat(&mut self, token: &Token) -> bool {
    if self.peek() == Some(token) {
      self.index += 1;
      true
    } else {
      false
    }
  }

  fn ty(&mut self) -> Option<Type> {
    self.depth += 1;
    if self.depth > 32 {
      return None;
    }
    let parameter = self.union()?;
    let ty = if self.eat(&Token::Arrow) {
      Type::function(parameter, self.ty()?)
    } else {
      parameter
    };
    self.depth -= 1;
    Some(ty)
  }

  fn union(&mut self) -> Option<Type> {
    let mut members = vec![self.prefix()?];
    while self.eat(&Token::Bar) {
      members.push(self.prefix()?);
    }
    Some(Type::union(members))
  }

  fn prefix(&mut self) -> Option<Type> {
    if let Some(Token::Name(name)) = self.peek() {
      let attrs = matches!(name.as_str(), "AttrsOf" | "AttrSetOf");
      let list = matches!(name.as_str(), "ListOf" | "List");
      let operand = matches!(
        self.tokens.get(self.index + 1),
        Some(Token::Open('(' | '[' | '{') | Token::Name(_))
      );
      if (attrs || list) && operand {
        self.index += 1;
        let element = self.atom()?;
        return Some(if attrs {
          Type::Attrs(Arc::new(Attrs {
            fields: BTreeMap::new(),
            rest:   Rest::Values(element),
          }))
        } else {
          Type::List(Arc::new(element))
        });
      }
    }
    self.atom()
  }

  fn atom(&mut self) -> Option<Type> {
    let token = self.peek()?.clone();
    self.index += 1;
    match token {
      Token::Open('(') => {
        let ty = self.ty()?;
        self.eat(&Token::Close(')')).then_some(ty)
      },
      Token::Open('[') => {
        let ty = self.ty()?;
        self
          .eat(&Token::Close(']'))
          .then(|| Type::List(Arc::new(ty)))
      },
      Token::Open('{') => self.row(),
      Token::Name(name) => Some(named(&name)),
      _ => None,
    }
  }

  fn row(&mut self) -> Option<Type> {
    let mut attrs = Attrs::default();
    loop {
      if self.eat(&Token::Close('}')) {
        return Some(Type::Attrs(Arc::new(attrs)));
      }
      if self.eat(&Token::Ellipsis) {
        attrs.rest = Rest::Open;
      } else if self.eat(&Token::Open('[')) {
        // `[String] :: T`.
        if self.peek() != Some(&Token::Name("String".to_owned())) {
          return None;
        }
        self.index += 1;
        if !(self.eat(&Token::Close(']')) && self.eat(&Token::Colons)) {
          return None;
        }
        attrs.rest = Rest::Values(self.ty()?);
      } else {
        let Some(Token::Name(name)) = self.peek().cloned() else {
          return None;
        };
        self.index += 1;
        let optional = self.eat(&Token::Question);
        if !self.eat(&Token::Colons) {
          return None;
        }
        let ty = self.ty()?;
        attrs.fields.insert(name, Field {
          optional,
          ..Field::of(Lazy::Type(ty))
        });
      }
      if !self.eat(&Token::Separator) && self.peek() != Some(&Token::Close('}')) {
        return None;
      }
    }
  }
}

fn named(name: &str) -> Type {
  match name {
    "Bool" | "Boolean" => Type::Bool,
    "Int" | "Integer" => Type::Int,
    "Float" => Type::Float,
    "Number" => Type::number(),
    "String" | "StorePath" => Type::String,
    "Path" => Type::Path,
    "Null" => Type::Null,
    "Never" => Type::Never,
    "AttrSet" | "Attrs" | "AttrsSet" | "Set" => Type::any_attrs(),
    "Derivation" => derivation(),
    "List" => Type::List(Arc::new(Type::Unknown)),
    "Function" => Type::function(Type::Unknown, Type::Unknown),
    name if name.starts_with(|c: char| c.is_lowercase()) => Type::Var(name.into()),
    _ => Type::Unknown,
  }
}

/// The attributes every derivation has.
#[must_use]
pub fn derivation() -> Type {
  let string = || Field::of(Lazy::Type(Type::String));
  Type::attrs(
    ["drvPath", "name", "outPath", "outputName", "system", "type"]
      .map(|name| (name.to_owned(), string())),
    true,
  )
}

/// How much of a type [`show`] spells out.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
  /// Levels of nested sets, lists and functions.
  pub depth:  usize,
  /// Attributes per set.
  pub fields: usize,
}

impl Limits {
  /// What hovers and snapshots show.
  pub const DEFAULT: Self = Self {
    depth:  3,
    fields: 12,
  };
  /// One line, for completion details.
  pub const SHORT: Self = Self {
    depth:  1,
    fields: 4,
  };
}

/// Formats `ty`, forcing lazy values within `limits`. Prints at most
/// 16 curried parameters per chain and marks omissions with `…`.
#[must_use]
pub fn show(db: &dyn Db, ty: &Type, limits: Limits) -> String {
  let mut output = String::new();
  write_type(db, ty, limits, limits.depth, Position::Top, &mut output);
  output
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Position {
  Top,
  /// The parameter of a function, or a member of a union.
  Operand,
}

fn write_type(
  db: &dyn Db,
  ty: &Type,
  limits: Limits,
  depth: usize,
  position: Position,
  output: &mut String,
) {
  match ty {
    Type::Unknown => output.push_str("Any"),
    Type::Never => output.push_str("Never"),
    Type::Bool => output.push_str("Bool"),
    Type::Int => output.push_str("Int"),
    Type::Float => output.push_str("Float"),
    Type::String => output.push_str("String"),
    Type::Path => output.push_str("Path"),
    Type::Null => output.push_str("Null"),
    Type::Var(name) => output.push_str(name),
    Type::List(element) => {
      output.push('[');
      // A list of something without structure costs no depth.
      let simple = !matches!(
        **element,
        Type::Attrs(_) | Type::Function(_) | Type::List(_) | Type::Union(_)
      );
      if simple {
        write_type(db, element, limits, depth, Position::Top, output);
      } else if depth == 0 {
        output.push('…');
      } else {
        write_type(db, element, limits, depth - 1, Position::Top, output);
      }
      output.push(']');
    },
    Type::Attrs(attrs) => write_attrs(db, attrs, limits, depth, output),
    Type::Function(function) => {
      if position == Position::Operand {
        output.push('(');
      }
      write_function(db, function, limits, depth, output);
      if position == Position::Operand {
        output.push(')');
      }
    },
    Type::Union(members) => {
      let number = members.contains(&Type::Int) && members.contains(&Type::Float);
      let mut first = true;
      for member in members.iter() {
        let text = match member {
          Type::Int if number => "Number".to_owned(),
          Type::Float if number => continue,
          member => {
            let mut text = String::new();
            write_type(db, member, limits, depth, Position::Operand, &mut text);
            text
          },
        };
        if !first {
          output.push_str(" | ");
        }
        first = false;
        output.push_str(&text);
      }
    },
  }
}

fn write_function(
  db: &dyn Db,
  function: &Function,
  limits: Limits,
  depth: usize,
  output: &mut String,
) {
  if depth == 0 {
    output.push_str("Function");
    return;
  }
  // A curried chain is one level: `a -> b -> c` spells every parameter at
  // the same depth.
  let mut current = function.clone();
  for _ in 0..MAX_CHAIN {
    write_type(
      db,
      &parameter_of(db, &current),
      limits,
      depth - 1,
      Position::Operand,
      output,
    );
    output.push_str(" -> ");
    match result_of(db, &current) {
      Type::Function(next) => current = (*next).clone(),
      result => {
        write_type(db, &result, limits, depth - 1, Position::Top, output);
        return;
      },
    }
  }
  output.push('…');
}

fn write_attrs(db: &dyn Db, attrs: &Attrs, limits: Limits, depth: usize, output: &mut String) {
  let open = matches!(attrs.rest, Rest::Open);
  if attrs.fields.is_empty() && !matches!(attrs.rest, Rest::Values(_)) {
    output.push_str(if open { "{ ... }" } else { "{ }" });
    return;
  }
  if depth == 0 {
    output.push_str("{ … }");
    return;
  }
  output.push('{');
  for (name, field) in attrs.fields.iter().take(limits.fields) {
    let _ = write!(output, " {}", field_name(name));
    if field.optional {
      output.push('?');
    }
    output.push_str(" :: ");
    write_type(db, &field.ty(db), limits, depth - 1, Position::Top, output);
    output.push(';');
  }
  if attrs.fields.len() > limits.fields {
    output.push_str(" …;");
  }
  match &attrs.rest {
    Rest::Closed => {},
    Rest::Open => output.push_str(" ..."),
    Rest::Values(ty) => {
      output.push_str(" [String] :: ");
      write_type(db, ty, limits, depth - 1, Position::Top, output);
      output.push(';');
    },
  }
  output.push_str(" }");
}

fn field_name(name: &str) -> String {
  if crate::syntax::is_identifier(name) {
    name.to_owned()
  } else {
    format!("{name:?}")
  }
}
