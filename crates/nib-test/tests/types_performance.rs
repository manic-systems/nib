//! Measure cold and warm inference on a read-only nixpkgs checkout.
//! File counts catch eager workspace loads when opening a single file.
//!
//! `NIB_NIXPKGS=~/nixpkgs cargo test -p nib-test --test types_performance --
//! --ignored --nocapture`

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]
#![expect(clippy::panic, reason = "a test fails by panicking")]

use std::{
  fs,
  time::{Duration, Instant},
};

use gen_lsp_types as lsp;
use nib_analysis::{
  Database,
  Db as _,
  nixon::ast::AstNode as _,
  parse,
  types::{Limits, file_type, result_of, show, type_at},
};
use nib_test::{
  Scratch,
  lsp::{ClientOptions, TestClient, find_position},
  nixpkgs,
};

// The first run populates the cache for the next five.
fn measure<T>(mut run: impl FnMut() -> T) -> (Duration, Vec<Duration>, T) {
  let started = Instant::now();
  let value = run();
  let cold = started.elapsed();
  let warm = (0..5)
    .map(|_| {
      let started = Instant::now();
      run();
      started.elapsed()
    })
    .collect();
  (cold, warm, value)
}

fn position(text: &str, needle: &str, shift: usize) -> lsp::Position {
  find_position(text, needle, shift, &[]).unwrap_or_else(|| panic!("no `{needle}`"))
}

#[test]
#[ignore = "needs a nixpkgs checkout in NIB_NIXPKGS"]
fn library() {
  let Some(root) = nixpkgs() else {
    return;
  };
  let path = root.join("pkgs/top-level/all-packages.nix");
  let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{error}"));
  let mut db = Database::new();
  let file = db.set_file(path, text.as_str());
  let (cold, warm, shown) = measure(|| {
    let ty = file_type(&db, file);
    let result = ty.as_function().map(|function| result_of(&db, function));
    result.map(|result| show(&db, &result, Limits::SHORT))
  });
  println!(
    "all-packages.nix root type: cold {cold:?}, warm {warm:?}; {} files loaded; {}",
    db.loaded_files().len(),
    shown
      .unwrap_or_default()
      .chars()
      .take(120)
      .collect::<String>()
  );
  let offset = text
    .find("= callPackage ../")
    .unwrap_or_else(|| panic!("no callPackage"));
  let offset = nib_analysis::nixon::TextSize::new(u32::try_from(offset + 2).unwrap_or(0));
  let range = nib_analysis::nixon::TextRange::new(offset, offset);
  let (cold, warm, ty) = measure(|| type_at(&db, file, range));
  println!(
    "first callPackage call: cold {cold:?}, warm {warm:?}; {} files loaded; {}",
    db.loaded_files().len(),
    show(&db, &ty, Limits::SHORT)
  );

  let scratch = root.join("nib-scratch-not-on-disk.nix");
  let source = format!(
    "let lib = import {}; in [ lib.foldr lib.strings.concatMapStringsSep lib.attrsets.mapAttrs' \
     lib.version ]",
    root.join("lib").display()
  );
  let scratch = db.set_file(scratch, source.as_str());
  let (cold, warm, ty) = measure(|| {
    let parsed = parse(&db, scratch);
    let range = parsed.root().range();
    type_at(&db, scratch, range)
  });
  println!(
    "lib functions through lib/default.nix: cold {cold:?}, warm {warm:?}; {} files loaded; {}",
    db.loaded_files().len(),
    show(&db, &ty, Limits::DEFAULT)
  );
  // Completion after `lib.` needs a type for every attribute.
  let lib = nib_analysis::types::file_type(&db, db.load(&root.join("lib/default.nix")));
  let (cold, warm, count) = measure(|| {
    lib
      .fields()
      .iter()
      .map(|(name, field)| {
        if std::env::var_os("NIB_TRACE").is_some() {
          eprintln!("start {name}");
        }
        let started = Instant::now();
        let ty = field.ty(&db);
        let forced = started.elapsed();
        let shown = show(&db, &ty, Limits::SHORT);
        if std::env::var_os("NIB_TRACE").is_some() {
          eprintln!("{name}: {forced:?} {:?}", started.elapsed());
        }
        shown
      })
      .count()
  });
  println!(
    "lib. completion details: {count} attributes, cold {cold:?}, warm {warm:?}; {} files loaded",
    db.loaded_files().len()
  );

  // Approximate hovering over every expression in a large file.
  for relative in [
    "lib/attrsets.nix",
    "lib/lists.nix",
    "lib/strings.nix",
    "lib/modules.nix",
    "pkgs/top-level/all-packages.nix",
  ] {
    let file = db.load(&root.join(relative));
    let parsed = parse(&db, file);
    let nodes = parsed
      .root()
      .descendants()
      .filter_map(nib_analysis::nixon::Element::as_node)
      .filter(|node| nib_analysis::nixon::ast::Expression::cast(*node).is_some())
      .map(nib_analysis::nixon::Node::id)
      .collect::<Vec<_>>();
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    for node in &nodes {
      let one = Instant::now();
      let ty = nib_analysis::types::type_of(&db, file, *node);
      let _ = show(&db, &ty, Limits::SHORT);
      slowest = slowest.max(one.elapsed());
    }
    println!(
      "{relative}: {} expressions typed in {:?}, slowest {slowest:?}",
      nodes.len(),
      started.elapsed()
    );
  }
}

#[test]
#[ignore = "needs a nixpkgs checkout in NIB_NIXPKGS"]
fn server() {
  let Some(root) = nixpkgs() else {
    return;
  };
  let path = root.join("pkgs/top-level/all-packages.nix");
  let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{error}"));
  let mut client = TestClient::start(&ClientOptions {
    encodings: vec![lsp::PositionEncodingKind::UTF8],
    ..ClientOptions::default()
  })
  .unwrap_or_else(|error| panic!("{error}"));
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  // The name bound to the first `callPackage` call.
  let hover = position(&text, "= callPackage ../", 0);
  let hover = lsp::Position {
    character: 2,
    ..hover
  };
  let (cold, warm, found) = measure(|| client.hover(&uri, hover).ok().flatten().is_some());
  println!("all-packages.nix hover: cold {cold:?}, warm {warm:?}, found {found}");
  // Inside the argument set of the first `callPackage ... { }`.
  let call = position(&text, "{ };", 1);
  let (cold, warm, found) = measure(|| client.signature_help(&uri, call).ok().flatten().is_some());
  println!("all-packages.nix signature help: cold {cold:?}, warm {warm:?}, found {found}");

  // A file using nixpkgs' lib, outside the checkout.
  let dir = Scratch::new();
  let source = format!(
    "let lib = import {}; in [ (lib.foldr (a: b: a) 0 [ ]) lib. ]\n",
    root.join("lib").display()
  );
  let scratch = dir.write("use-lib.nix", &source);
  let uri = client
    .open(&scratch)
    .unwrap_or_else(|error| panic!("{error}"));
  let dot = position(&source, "lib. ]", 4);
  let (cold, warm, items) = measure(|| client.completion(&uri, dot).map_or(0, |items| items.len()));
  println!("lib. completion: cold {cold:?}, warm {warm:?}, {items} items");
  let foldr = position(&source, "foldr", 1);
  let (cold, warm, hover) = measure(|| {
    client
      .hover(&uri, foldr)
      .ok()
      .flatten()
      .map_or_else(String::new, |hover| format!("{:?}", hover.contents))
  });
  let typed = hover
    .lines()
    .find(|line| line.contains("type"))
    .map(str::to_owned);
  println!("lib.foldr hover: cold {cold:?}, warm {warm:?}; {typed:?}");
  let argument = position(&source, "0 [ ]", 0);
  let (cold, warm, found) = measure(|| {
    client
      .signature_help(&uri, argument)
      .ok()
      .flatten()
      .map(|help| {
        help
          .signatures
          .first()
          .map(|signature| signature.label.clone())
      })
  });
  println!("lib.foldr signature help: cold {cold:?}, warm {warm:?}; {found:?}");
  assert_eq!(client.shutdown(), Ok(()));
}

// Start cold for each access path. The flake extends the library fixed
// point twice before completion can list its attributes.
#[test]
#[ignore = "needs a nixpkgs checkout in NIB_NIXPKGS"]
fn flake_lib_completion() {
  let Some(root) = nixpkgs() else {
    return;
  };
  let scratch = Scratch::new();
  let dir = scratch.path().to_owned();
  let source = format!(
    "{{\n  inputs.nixpkgs.url = \"github:NixOS/nixpkgs\";\n  outputs = {{ \
     nixpkgs, ... }}: {{\n    plain = nixpkgs.lib. ;\n    extended = \
     (nixpkgs.lib.extend (self: super: {{ nvim = {{ }}; }})). ;\n    imported \
     = (import {}). ;\n  }};\n}}\n",
    root.join("lib").display()
  );
  let flake = scratch.write("flake.nix", &source);
  let inputs = std::iter::once(("nixpkgs".to_owned(), root)).collect();
  let defaults = ClientOptions::default();
  let mut client = TestClient::start(&ClientOptions {
    encodings: vec![lsp::PositionEncodingKind::UTF8],
    folders: vec![dir.clone()],
    server: nib_lsp::ServerOptions {
      inputs: nib_lsp::InputsSource::Given(Box::new(nib_test::carets::flake_inputs(&dir, &inputs))),
      ..defaults.server.clone()
    },
    ..defaults
  })
  .unwrap_or_else(|error| panic!("{error}"));
  client
    .wait_for_inputs()
    .unwrap_or_else(|error| panic!("{error}"));
  let uri = client
    .open(&flake)
    .unwrap_or_else(|error| panic!("{error}"));
  let known = [
    "mkOption",
    "mkEnableOption",
    "mkIf",
    "mkMerge",
    "mkDefault",
    "mkForce",
    "types",
    "options",
    "modules",
    "trivial",
    "strings",
    "lists",
    "attrsets",
    "mapAttrs",
    "mapAttrs'",
    "filterAttrs",
    "genAttrs",
    "optionalAttrs",
    "optionals",
    "optionalString",
    "concatStringsSep",
    "concatMapStrings",
    "foldl'",
    "foldr",
    "id",
    "const",
    "flip",
    "pipe",
    "fix",
    "extends",
    "makeExtensible",
    "extend",
    "systems",
    "licenses",
    "maintainers",
    "version",
    "recursiveUpdate",
    "attrByPath",
    "hasPrefix",
    "removePrefix",
  ];
  for (needle, extra) in [
    ("nixpkgs.lib. ;", ["nixosSystem"].as_slice()),
    ("})). ;", ["nixosSystem", "nvim"].as_slice()),
    ("lib\"). ;", [].as_slice()),
    ("lib). ;", [].as_slice()),
  ] {
    if !source.contains(needle) {
      continue;
    }
    let dot = position(&source, needle, needle.find(". ;").unwrap_or(0) + 1);
    let started = Instant::now();
    let items = client
      .completion(&uri, dot)
      .unwrap_or_else(|error| panic!("{error:?}"));
    let cold = started.elapsed();
    println!("{needle}: {} items, cold {cold:?}", items.len());
    let labels = items
      .iter()
      .map(|item| item.label.as_str())
      .collect::<std::collections::BTreeSet<_>>();
    for name in known.iter().chain(extra) {
      assert!(labels.contains(name), "{needle}: no `{name}`");
    }
    assert!(cold < Duration::from_secs(5), "{needle}: took {cold:?}");
  }
  assert_eq!(client.shutdown(), Ok(()));
}
