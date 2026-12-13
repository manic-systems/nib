//! Merge shared prefixes of dotted keys as Nix does. For clients without
//! nested symbols, preserve the parent name as the container.

use std::collections::HashMap;

use gen_lsp_types as lsp;
use nib_analysis::{
  nixon::{
    Element,
    Node,
    SyntaxKind,
    TextRange,
    ast::{AstNode as _, AttributeComponent, Binding, Inherit},
  },
  syntax::{attribute_text, component_element, component_range, inherit_source, trimmed_range},
};

use crate::{Client, Error, Handler, Lines, Snapshot, ide::cursor::Analysis};

pub(crate) struct DocumentSymbols;

impl Handler for DocumentSymbols {
  type Request = lsp::DocumentSymbolRequest;

  fn capabilities(_client: &Client, capabilities: &mut lsp::ServerCapabilities) {
    capabilities.document_symbol_provider = Some(lsp::DocumentSymbolProvider::Bool(true));
  }

  fn handle(
    snapshot: Snapshot,
    params: lsp::DocumentSymbolParams,
  ) -> Result<Option<lsp::DocumentSymbolResponse>, Error> {
    let document = snapshot.document(&params.text_document.uri)?;
    let Some(analysis) = Analysis::of(&snapshot, document) else {
      return Ok(None);
    };
    let lines = document.lines(snapshot.encoding());
    let tree = Tree::build(&analysis);
    Ok(Some(if snapshot.client.nested_symbols {
      lsp::DocumentSymbolResponse::DocumentSymbolList(tree.nested(&lines))
    } else {
      lsp::DocumentSymbolResponse::SymbolInformationList(tree.flat(&lines, &document.uri))
    }))
  }
}

struct Symbol {
  name:      String,
  detail:    Option<&'static str>,
  kind:      lsp::SymbolKind,
  range:     TextRange,
  selection: TextRange,
  children:  Vec<usize>,
  /// Children by attribute name, so later paths extend earlier ones.
  names:     HashMap<String, usize>,
}

struct Tree {
  symbols: Vec<Symbol>,
  roots:   Vec<usize>,
}

#[derive(Clone, Copy)]
struct Task<'doc, 'src> {
  node:   Node<'doc, 'src>,
  parent: Option<usize>,
}

impl Tree {
  fn build(analysis: &Analysis) -> Self {
    let mut tree = Self {
      symbols: Vec::new(),
      roots:   Vec::new(),
    };
    // An explicit stack because operator chains nest arbitrarily deep.
    let mut stack = vec![Task {
      node:   analysis.parsed.root(),
      parent: None,
    }];
    while let Some(task) = stack.pop() {
      let start = stack.len();
      match task.node.kind() {
        SyntaxKind::AttributeSet | SyntaxKind::LetIn | SyntaxKind::LegacyLet => {
          tree.entries(analysis, task, &mut stack);
        },
        _ => {
          stack.extend(task.node.child_nodes().map(|node| {
            Task {
              node,
              parent: task.parent,
            }
          }));
        },
      }
      // Visit in source order.
      stack[start..].reverse();
    }
    // Values are walked after their containers, so children are sorted
    // back into source order.
    let starts = tree
      .symbols
      .iter()
      .map(|symbol| symbol.selection.start())
      .collect::<Vec<_>>();
    for symbol in &mut tree.symbols {
      symbol.children.sort_by_key(|child| starts[*child]);
    }
    tree.roots.sort_by_key(|root| starts[*root]);
    tree
  }

  fn entries<'doc, 'src>(
    &mut self,
    analysis: &Analysis,
    task: Task<'doc, 'src>,
    stack: &mut Vec<Task<'doc, 'src>>,
  ) {
    let detail = (task.node.kind() != SyntaxKind::AttributeSet).then_some("let");
    // Each container merges its own paths; a set nested in a value is a
    // new container.
    let mut names = HashMap::new();
    for child in task.node.child_nodes() {
      if let Some(binding) = Binding::cast(child) {
        self.binding(analysis, binding, task.parent, detail, &mut names, stack);
      } else if let Some(inherit) = Inherit::cast(child) {
        let range = trimmed_range(child);
        for component in inherit.attributes() {
          let symbol = self.add(task.parent, &mut names, component, range);
          self.symbols[symbol].detail = Some("inherit");
        }
        if let Some(source) = inherit_source(inherit) {
          stack.push(Task {
            node:   source,
            parent: task.parent,
          });
        }
      } else {
        // The `let` body, or recovered syntax.
        stack.push(Task {
          node:   child,
          parent: task.parent,
        });
      }
    }
  }

  fn binding<'doc, 'src>(
    &mut self,
    analysis: &Analysis,
    binding: Binding<'doc, 'src>,
    parent: Option<usize>,
    detail: Option<&'static str>,
    names: &mut HashMap<String, usize>,
    stack: &mut Vec<Task<'doc, 'src>>,
  ) {
    let range = trimmed_range(binding.syntax());
    let value = binding
      .value()
      .map(nib_analysis::nixon::ast::AstNode::syntax);
    let Some(path) = binding.path() else {
      if let Some(value) = value {
        stack.push(Task {
          node: value,
          parent,
        });
      }
      return;
    };
    let mut current = parent;
    let mut fresh = false;
    let components = path.components().collect::<Vec<_>>();
    for (index, component) in components.iter().enumerate() {
      let before = self.symbols.len();
      let symbol = match current {
        None => self.add(None, names, *component, range),
        Some(parent) => {
          let mut own = std::mem::take(&mut self.symbols[parent].names);
          let symbol = self.add(Some(parent), &mut own, *component, range);
          self.symbols[parent].names = own;
          symbol
        },
      };
      fresh = self.symbols.len() > before;
      if index == 0 {
        self.symbols[symbol].detail = detail;
      }
      if index + 1 < components.len() && fresh {
        self.symbols[symbol].kind = lsp::SymbolKind::Object;
      }
      // Interpolated components of the path may hold sets too.
      if let AttributeComponent::Interpolation(interpolation) = component {
        stack.push(Task {
          node:   interpolation.syntax(),
          parent: current,
        });
      }
      current = Some(symbol);
    }
    if let Some(symbol) = current {
      if fresh {
        self.symbols[symbol].kind = kind(analysis, value);
      }
      if let Some(value) = value {
        stack.push(Task {
          node:   value,
          parent: Some(symbol),
        });
      }
    }
  }

  /// Returns the symbol for `component` under `parent`, adding it or
  /// widening an earlier one with the same name.
  fn add(
    &mut self,
    parent: Option<usize>,
    names: &mut HashMap<String, usize>,
    component: AttributeComponent<'_, '_>,
    range: TextRange,
  ) -> usize {
    // A dynamic component is named by its source text.
    let name = component.static_name().map_or_else(
      || {
        match component_element(component) {
          Element::Token(token) => token.text().to_owned(),
          Element::Node(node) => node.text().trim().to_owned(),
        }
      },
      |name| attribute_text(&name),
    );
    if let Some(existing) = names.get(&name) {
      let symbol = &mut self.symbols[*existing];
      symbol.range = symbol.range.cover(range);
      return *existing;
    }
    let index = self.symbols.len();
    self.symbols.push(Symbol {
      name: name.clone(),
      detail: None,
      kind: lsp::SymbolKind::Variable,
      range,
      selection: component_range(component),
      children: Vec::new(),
      names: HashMap::new(),
    });
    names.insert(name, index);
    match parent {
      Some(parent) => {
        self.symbols[parent].children.push(index);
        let widened = self.symbols[parent].range.cover(range);
        self.symbols[parent].range = widened;
      },
      None => self.roots.push(index),
    }
    index
  }

  fn nested(&self, lines: &Lines) -> Vec<lsp::DocumentSymbol> {
    // Built bottom-up: children always come after their parent in the
    // arena, so a reverse pass finds every child already converted.
    let mut converted: Vec<Option<lsp::DocumentSymbol>> =
      self.symbols.iter().map(|_| None).collect();
    for (index, symbol) in self.symbols.iter().enumerate().rev() {
      let children = symbol
        .children
        .iter()
        .filter_map(|child| converted[*child].take())
        .collect::<Vec<_>>();
      #[expect(deprecated, reason = "the field must still be set")]
      let built = lsp::DocumentSymbol {
        name:            symbol.name.clone(),
        detail:          symbol.detail.map(str::to_owned),
        kind:            symbol.kind,
        tags:            None,
        deprecated:      None,
        range:           lines.range(symbol.range),
        selection_range: lines.range(symbol.selection),
        children:        (!children.is_empty()).then_some(children),
      };
      converted[index] = Some(built);
    }
    self
      .roots
      .iter()
      .filter_map(|root| converted[*root].take())
      .collect()
  }

  fn flat(&self, lines: &Lines, uri: &lsp::Uri) -> Vec<lsp::SymbolInformation> {
    let mut containers = vec![None; self.symbols.len()];
    for (index, symbol) in self.symbols.iter().enumerate() {
      for child in &symbol.children {
        containers[*child] = Some(index);
      }
    }
    self
      .symbols
      .iter()
      .zip(containers)
      .map(|(symbol, container)| {
        #[expect(deprecated, reason = "the field must still be set")]
        lsp::SymbolInformation {
          deprecated:              None,
          location:                lsp::Location {
            uri:   uri.clone(),
            range: lines.range(symbol.range),
          },
          base_symbol_information: lsp::BaseSymbolInformation {
            name:           symbol.name.clone(),
            kind:           symbol.kind,
            tags:           None,
            container_name: container.map(|container| self.symbols[container].name.clone()),
          },
        }
      })
      .collect()
  }
}

fn kind(analysis: &Analysis, value: Option<Node<'_, '_>>) -> lsp::SymbolKind {
  let mut node = value;
  while let Some(current) = node {
    return match current.kind() {
      SyntaxKind::Parenthesized => {
        node = current.child_nodes().next();
        continue;
      },
      SyntaxKind::Lambda => lsp::SymbolKind::Function,
      SyntaxKind::AttributeSet => lsp::SymbolKind::Object,
      SyntaxKind::List => lsp::SymbolKind::Array,
      SyntaxKind::String => lsp::SymbolKind::String,
      SyntaxKind::Literal => literal_kind(analysis, current),
      _ => lsp::SymbolKind::Variable,
    };
  }
  lsp::SymbolKind::Variable
}

fn literal_kind(analysis: &Analysis, literal: Node<'_, '_>) -> lsp::SymbolKind {
  let token = literal
    .children()
    .filter_map(Element::as_token)
    .find(|token| !token.kind().is_trivia());
  let Some(token) = token else {
    return lsp::SymbolKind::Variable;
  };
  match token.kind() {
    SyntaxKind::Integer | SyntaxKind::Float => lsp::SymbolKind::Number,
    SyntaxKind::Uri => lsp::SymbolKind::String,
    SyntaxKind::Identifier => {
      // Only the global constants, not a variable that shadows them.
      let global = analysis
        .map
        .reference_by_element(literal.id())
        .is_some_and(|reference| reference.resolution == nib_analysis::scope::Resolution::Global);
      match token.text() {
        "true" | "false" if global => lsp::SymbolKind::Boolean,
        "null" if global => lsp::SymbolKind::Null,
        _ => lsp::SymbolKind::Variable,
      }
    },
    _ => lsp::SymbolKind::Variable,
  }
}
