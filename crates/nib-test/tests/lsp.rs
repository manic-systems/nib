//! Exercise the language server through an in-process client.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]
#![expect(clippy::panic, reason = "a test fails by panicking")]

use std::{
  fs,
  path::{Path, PathBuf},
};

use gen_lsp_types as lsp;
use lsp_server::ErrorCode;
use nib_analysis::nixon::{TextRange, TextSize};
use nib_lint::{FixSafety, Severity, fix_is_well_formed, rule_meta};
use nib_lsp::{
  BuiltinsSource,
  EvaluationSource,
  FIX_ALL,
  GivenBuiltins,
  Lines,
  ServerOptions,
  convert,
};
use nib_test::{
  Case,
  CaseFile,
  Options,
  Outcome,
  Scratch,
  Skip,
  carets,
  case_only,
  discover,
  fixtures_root,
  is_lint_group,
  lint_case,
  lsp::{ClientOptions, TestClient, action_edits, apply_edits, at, find_position},
};

#[derive(Debug, Eq, PartialEq)]
struct Entry {
  rule:     String,
  severity: Option<lsp::DiagnosticSeverity>,
  message:  String,
  range:    lsp::Range,
}

const fn severity(severity: Severity) -> lsp::DiagnosticSeverity {
  match severity {
    Severity::Error => lsp::DiagnosticSeverity::Error,
    Severity::Warning => lsp::DiagnosticSeverity::Warning,
    Severity::Hint => lsp::DiagnosticSeverity::Hint,
  }
}

fn entry(diagnostic: &lsp::Diagnostic) -> Entry {
  Entry {
    rule:     match &diagnostic.code {
      Some(lsp::Code::String(code)) => code.clone(),
      other => format!("{other:?}"),
    },
    severity: diagnostic.severity,
    message:  match &diagnostic.message {
      lsp::Message::String(message) => message.clone(),
      lsp::Message::MarkupContent(markup) => markup.value.clone(),
    },
    range:    diagnostic.range,
  }
}

fn check_file(client: &mut TestClient, uri: &lsp::Uri, file: &CaseFile) -> Result<(), String> {
  let lines = client.lines(&file.text);
  let actual = client.diagnostics(uri, 1)?;
  let expected = file
    .diagnostics
    .iter()
    .map(|diagnostic| {
      Entry {
        rule:     diagnostic.rule.to_owned(),
        severity: Some(severity(diagnostic.severity)),
        message:  diagnostic.message.clone(),
        range:    lines.range(diagnostic.range),
      }
    })
    .collect::<Vec<_>>();
  let entries = actual.iter().map(entry).collect::<Vec<_>>();
  if entries != expected {
    return Err(format!(
      "diagnostics differ\n  lsp:     {entries:?}\n  library: {expected:?}"
    ));
  }
  let mut failures = Vec::new();
  for (diagnostic, converted) in file.diagnostics.iter().zip(&actual) {
    if let Err(failure) = check_actions(client, uri, &lines, diagnostic, converted) {
      failures.push(failure);
    }
  }
  if let Err(failure) = check_fix_all(client, uri, &lines, file) {
    failures.push(failure);
  }
  if failures.is_empty() {
    Ok(())
  } else {
    Err(failures.join("\n"))
  }
}

// Only suppressible rules should offer suppression actions.
fn check_actions(
  client: &mut TestClient,
  uri: &lsp::Uri,
  lines: &Lines,
  diagnostic: &nib_lint::Diagnostic,
  converted: &lsp::Diagnostic,
) -> Result<(), String> {
  let actions = client
    .code_actions(uri, converted.range, Some(&[lsp::CodeActionKind::QuickFix]))
    .map_err(|error| format!("codeAction failed: {}", error.message))?;
  let ours = actions
    .iter()
    .filter(|action| action.diagnostics.as_deref() == Some(std::slice::from_ref(converted)))
    .collect::<Vec<_>>();
  let fixes = ours
    .iter()
    .filter(|action| !action.title.starts_with("Suppress `"))
    .map(|action| (action.title.clone(), action_edits(action, uri)))
    .collect::<Vec<_>>();
  let expected = diagnostic
    .fixes
    .iter()
    .filter(|fix| fix_is_well_formed(lines.text(), fix))
    .map(|fix| {
      let title = match fix.safety {
        FixSafety::Safe => fix.title.clone(),
        FixSafety::Unsafe => format!("{} (unsafe)", fix.title),
      };
      (
        title,
        fix.edits.iter().map(|edit| lines.edit(edit)).collect(),
      )
    })
    .collect::<Vec<_>>();
  if fixes != expected {
    return Err(format!(
      "{} at {:?}: quick fixes differ\n  lsp:     {fixes:?}\n  library: {expected:?}",
      diagnostic.rule, converted.range
    ));
  }
  let syntax = rule_meta(diagnostic.rule).is_some_and(nib_lint::RuleMeta::is_syntax);
  let suppressions = actions
    .iter()
    .filter(|action| {
      action
        .title
        .starts_with(&format!("Suppress `{}`", diagnostic.rule))
    })
    .count();
  match (syntax, suppressions) {
    (true, 0) | (false, 1..) => Ok(()),
    (true, _) => {
      Err(format!(
        "{}: a syntax rule is offered suppression",
        diagnostic.rule
      ))
    },
    (false, 0) => Err(format!("{}: no suppression offered", diagnostic.rule)),
  }
}

// Fix-all must reach the same safe fixpoint as the library.
fn check_fix_all(
  client: &mut TestClient,
  uri: &lsp::Uri,
  lines: &Lines,
  file: &CaseFile,
) -> Result<(), String> {
  let whole = lines.range(TextRange::new(
    TextSize::new(0),
    convert::text_size(file.text.len()),
  ));
  let actions = client
    .code_actions(uri, whole, Some(&[lsp::CodeActionKind::SourceFixAll]))
    .map_err(|error| format!("fixAll failed: {}", error.message))?;
  let fixed = match actions.as_slice() {
    [] => file.text.clone(),
    [action] if action.kind == Some(FIX_ALL) => {
      apply_edits(&file.text, &action_edits(action, uri), client.encoding)?
    },
    other => return Err(format!("unexpected fixAll actions: {other:?}")),
  };
  if fixed == file.fixed_safe {
    Ok(())
  } else {
    Err(format!(
      "{}: source.fixAll.nib differs\n--- library\n{}\n--- lsp\n{fixed}",
      file.relative, file.fixed_safe
    ))
  }
}

fn check_case(
  case: &Case,
  files: &[CaseFile],
  encoding: lsp::PositionEncodingKind,
  pull: bool,
) -> Result<(), String> {
  let mut client = TestClient::start(&ClientOptions {
    encodings: vec![encoding],
    pull_diagnostics: pull,
    folders: vec![case.dir.clone()],
    server: ServerOptions {
      only: case_only(case),
      evaluation: nib_test::evaluated::load(&case.dir)?
        .map_or(EvaluationSource::Off, EvaluationSource::Given),
      ..ClientOptions::default().server
    },
    ..ClientOptions::default()
  })?;
  client.wait_for_index()?;
  // Open every file first so both sides see the same workspace.
  let uris = files
    .iter()
    .map(|file| client.open(&file.path))
    .collect::<Result<Vec<_>, _>>()?;
  let mut failures = Vec::new();
  for (file, uri) in files.iter().zip(&uris) {
    if let Err(failure) = check_file(&mut client, uri, file) {
      failures.push(format!("{}: {failure}", file.relative));
    }
  }
  client.shutdown()?;
  if failures.is_empty() {
    Ok(())
  } else {
    Err(failures.join("\n"))
  }
}

// Compare pulled UTF-8 and published UTF-16 diagnostics and fixes with the
// library.
#[test]
fn lsp_matches_library() {
  let fixtures = discover(&fixtures_root(), is_lint_group)
    .unwrap_or_else(|error| panic!("reading fixtures: {error}"));
  let mut failures = Vec::new();
  let mut checked = 0;
  for case in &fixtures.cases {
    let files = match lint_case(case) {
      Ok(files) => files,
      Err(Skip::Pending(_)) => continue,
      Err(Skip::Broken(reason)) => {
        failures.push(format!("{}: harness cannot run: {reason}", case.id()));
        continue;
      },
    };
    checked += 1;
    for (encoding, pull) in [
      (lsp::PositionEncodingKind::UTF8, true),
      (lsp::PositionEncodingKind::UTF16, false),
    ] {
      let label = String::from(encoding.clone());
      if let Err(failure) = check_case(case, &files, encoding, pull) {
        failures.push(format!("{} ({label}): {failure}", case.id()));
      }
    }
  }
  println!("lsp parity: {checked} cases checked");
  assert!(checked > 0, "no fixture cases found");
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn caret_fixtures() {
  let summary = nib_test::run_all(
    &fixtures_root().join(nib_test::LSP_FIXTURES),
    |_| true,
    Options::from_env(),
    carets::render_case,
  );
  for (case, outcome) in &summary.cases {
    if let Outcome::Pending(reason) = outcome {
      println!("pending: lsp/{} ({reason})", case.id());
    }
  }
  assert!(!summary.cases.is_empty(), "no caret fixtures found");
  let failures = summary.failures();
  assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

fn client(folder: &Path, encodings: Vec<lsp::PositionEncodingKind>) -> TestClient {
  client_with(folder, encodings, ClientOptions::default().server)
}

fn client_with(
  folder: &Path,
  encodings: Vec<lsp::PositionEncodingKind>,
  server: ServerOptions,
) -> TestClient {
  TestClient::start(&ClientOptions {
    encodings,
    folders: vec![folder.to_owned()],
    watch_files: true,
    server,
    ..ClientOptions::default()
  })
  .unwrap_or_else(|error| panic!("starting the client: {error}"))
}

fn rules(diagnostics: &[lsp::Diagnostic]) -> Vec<String> {
  diagnostics
    .iter()
    .map(|diagnostic| entry(diagnostic).rule)
    .collect()
}

#[test]
fn handshake_negotiates_encoding() {
  use lsp::PositionEncodingKind::{UTF8, UTF16, UTF32};
  let scratch = Scratch::new();
  for (offered, chosen) in [
    (vec![UTF16, UTF8], UTF8),
    (vec![UTF32, UTF16], UTF32),
    (vec![UTF16], UTF16),
    (vec![], UTF16),
  ] {
    let client = client(scratch.path(), offered);
    assert_eq!(
      client.initialized.capabilities.position_encoding,
      Some(chosen)
    );
    assert_eq!(client.shutdown(), Ok(()));
  }
}

#[test]
fn registers_config_watcher() {
  let scratch = Scratch::new();
  let path = scratch.write("main.nix", "1\n");
  let mut client = client(scratch.path(), vec![]);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  // Receiving diagnostics guarantees the earlier registration has arrived.
  let _ = client.diagnostics(&uri, 1);
  let registered = client
    .received
    .iter()
    .any(|request| request.method == "client/registerCapability");
  assert!(registered, "no watcher registration: {:?}", client.received);
  assert_eq!(client.shutdown(), Ok(()));
}

/// Returns the registered user-config watchers as (base, pattern).
fn user_watchers(scratch: &Scratch, user_config: Vec<PathBuf>) -> Vec<(PathBuf, String)> {
  let path = scratch.write("main.nix", "1\n");
  let server = ServerOptions {
    user_config,
    ..ClientOptions::default().server
  };

  let mut client = client_with(scratch.path(), vec![], server);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let _ = client.diagnostics(&uri, 1);

  let registrations = client
    .received
    .iter()
    .filter(|request| request.method == "client/registerCapability")
    .flat_map(|request| {
      request.params["registrations"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    })
    .collect::<Vec<_>>();
  assert!(
    !registrations.is_empty(),
    "no watcher registration: {:?}",
    client.received
  );
  assert_eq!(client.shutdown(), Ok(()));

  registrations
    .iter()
    .flat_map(|registration| {
      registration["registerOptions"]["watchers"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    })
    .filter_map(|watcher| {
      let glob = &watcher["globPattern"];
      let base = glob["baseUri"]
        .as_str()
        .or_else(|| glob["baseUri"]["uri"].as_str())?;
      let uri = lsp::Uri(base.to_owned());
      let base = convert::uri_to_path(&uri).unwrap_or_else(|| panic!("{base}"));
      Some((base, glob["pattern"].as_str()?.to_owned()))
    })
    .collect()
}

#[test]
fn user_config_watcher_anchors_at_existing_dir() {
  let scratch = Scratch::new();

  let missing = scratch.path().join("missing/nib/nib.toml");
  let watchers = user_watchers(&scratch, vec![missing]);
  assert_eq!(watchers.len(), 2, "{watchers:?}");

  // A missing parent directory anchors each watcher at the nearest existing
  // ancestor.
  let (base, pattern) = &watchers[0];
  assert!(base.is_dir(), "watch base {} must exist", base.display());
  assert_eq!(pattern, "missing/nib/nib.toml");
  let (ctx_base, ctx_pattern) = &watchers[1];
  assert_eq!(ctx_base, base);
  assert_eq!(ctx_pattern, "missing/nib/context.nix");

  // An existing parent directory is the base, leaving only the file name.
  let existing = scratch.path().join("present");
  fs::create_dir_all(existing.join("nib")).unwrap_or_else(|error| panic!("{error}"));
  let watchers = user_watchers(&scratch, vec![existing.join("nib/nib.toml")]);
  assert_eq!(watchers.len(), 2, "{watchers:?}");
  let (base, pattern) = &watchers[0];
  assert_eq!(base, &existing.join("nib"));
  assert_eq!(pattern, "nib.toml");
  let (ctx_base, ctx_pattern) = &watchers[1];
  assert_eq!(ctx_base, &existing.join("nib"));
  assert_eq!(ctx_pattern, "context.nix");
}

#[test]
fn incremental_edits_match_fresh_open() {
  let scratch = Scratch::new();
  let original = "let\n  x = \"ü😀\";\n  a = 1;\nin\na\n";
  for encoding in [
    lsp::PositionEncodingKind::UTF8,
    lsp::PositionEncodingKind::UTF16,
  ] {
    let mut edited = client(scratch.path(), vec![encoding.clone()]);
    let uri = convert::path_to_uri(&scratch.path().join("edited.nix"));
    edited.open_text(&uri, original, 1);
    let first = edited
      .diagnostics(&uri, 1)
      .unwrap_or_else(|error| panic!("{error}"));
    assert!(!first.is_empty(), "expected an unused binding");
    // Append to the string after the emoji, rename `a`, then delete the
    // line of `x`.
    let lines = edited.lines(original);
    let after_emoji = original.find("\";").unwrap_or(0);
    let at = lines.position(convert::text_size(after_emoji + 1));
    edited.change(
      &uri,
      2,
      lsp::Range {
        start: at,
        end:   at,
      },
      " + \"x\"",
    );
    let text = original.replacen("😀\"", "😀\" + \"x\"", 1);
    let lines = edited.lines(&text);
    let a = text.find("a = 1").unwrap_or(0);
    let start = lines.position(convert::text_size(a));
    let end = lines.position(convert::text_size(a + 1));
    edited.change(&uri, 3, lsp::Range { start, end }, "b");
    let text = text.replacen("a = 1", "b = 1", 1);
    let lines = edited.lines(&text);
    let line = text.find("  x").unwrap_or(0);
    let next = text.find("  b").unwrap_or(0);
    let range = lines.range(TextRange::new(
      convert::text_size(line),
      convert::text_size(next),
    ));
    edited.change(&uri, 4, range, "");
    let text = text.replacen("  x = \"ü😀\" + \"x\";\n", "", 1);
    let incremental = edited
      .diagnostics(&uri, 4)
      .unwrap_or_else(|error| panic!("{error}"));

    let mut fresh = client(scratch.path(), vec![encoding]);
    fresh.open_text(&uri, &text, 1);
    let expected = fresh
      .diagnostics(&uri, 1)
      .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(incremental, expected);
    assert_eq!(rules(&expected), vec![
      "unused-binding".to_owned(),
      "undefined-variable".to_owned()
    ]);
    assert_eq!(edited.shutdown(), Ok(()));
    assert_eq!(fresh.shutdown(), Ok(()));
  }
}

#[test]
fn close_clears_diagnostics() {
  let scratch = Scratch::new();
  let path = scratch.write("main.nix", "let a = 1; in 2\n");
  let mut client = client(scratch.path(), vec![]);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let opened = client
    .diagnostics(&uri, 1)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_ne!(opened, Vec::new());
  client.close(&uri);
  let cleared = client
    .next_publish(&uri)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(cleared.version, None);
  assert_eq!(cleared.diagnostics, Vec::new());
  assert_eq!(client.shutdown(), Ok(()));
}

fn config_changed(client: &TestClient, path: &Path) {
  client.notify::<lsp::DidChangeWatchedFilesNotification>(lsp::DidChangeWatchedFilesParams {
    changes: vec![lsp::FileEvent {
      uri:  convert::path_to_uri(path),
      kind: lsp::FileChangeType::Changed,
    }],
  });
}

// Invalid configuration should warn once and restore the defaults.
#[test]
fn config_reload_changes_diagnostics() {
  let scratch = Scratch::new();
  let config = scratch.write(".nib.toml", "");
  let path = scratch.write("main.nix", "let a = 1; in 2\n");
  let mut client = client(scratch.path(), vec![]);
  // Indexing publishes diagnostics too. Let it finish before isolating config
  // changes.
  client
    .wait_for_index()
    .unwrap_or_else(|error| panic!("{error}"));
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let before = client
    .diagnostics(&uri, 1)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(rules(&before).contains(&"unused-binding".to_owned()));

  fs::write(&config, "[lint]\nignore = [\"unused-binding\"]\n").unwrap_or_default();
  config_changed(&client, &config);
  let after = client
    .next_publish(&uri)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(!rules(&after.diagnostics).contains(&"unused-binding".to_owned()));

  fs::write(&config, "[lint\n").unwrap_or_default();
  config_changed(&client, &config);
  let broken = client
    .next_publish(&uri)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(rules(&broken.diagnostics), rules(&before));
  config_changed(&client, &config);
  let _ = client.next_publish(&uri);
  let shown = client.take_notifications::<lsp::ShowMessageNotification>();
  assert_eq!(shown.len(), 1, "{shown:?}");
  assert!(shown[0].message.contains("nib.toml"), "{shown:?}");
  assert_eq!(client.shutdown(), Ok(()));
}

#[test]
fn cancellation_does_not_deadlock() {
  let scratch = Scratch::new();
  let text = "let a = 1; in 2\n";
  let path = scratch.write("main.nix", text);
  let mut client = client(scratch.path(), vec![]);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let whole = client.lines(text).range(TextRange::new(
    TextSize::new(0),
    convert::text_size(text.len()),
  ));
  let params = || {
    lsp::CodeActionParams {
      text_document:             lsp::TextDocumentIdentifier { uri: uri.clone() },
      range:                     whole,
      context:                   lsp::CodeActionContext::default(),
      work_done_progress_params: lsp::WorkDoneProgressParams::default(),
      partial_result_params:     lsp::PartialResultParams::default(),
    }
  };
  for round in 0..20 {
    let id = client.send_request::<lsp::CodeActionRequest>(params());
    if round % 2 == 0 {
      let raw = serde_json::to_value(&id).unwrap_or_default();
      let id = serde_json::from_value::<lsp::Id>(raw).unwrap_or_else(|error| panic!("{error}"));
      client.notify::<lsp::CancelNotification>(lsp::CancelParams { id });
    } else {
      let version = round + 1;
      client.change(&uri, version, lsp::Range::default(), "");
    }
    let response = client
      .response(&id)
      .unwrap_or_else(|error| panic!("{error}"));
    if let Err(error) = response.response_result {
      assert!(
        [
          ErrorCode::RequestCanceled as i32,
          ErrorCode::ContentModified as i32
        ]
        .contains(&error.code),
        "{error:?}"
      );
    }
  }
  let latest = client
    .diagnostics(&uri, 20)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_ne!(latest, Vec::new());
  assert_eq!(client.shutdown(), Ok(()));
}

fn client_with_builtins(folder: &Path, given: GivenBuiltins) -> TestClient {
  let server = ServerOptions {
    builtins: BuiltinsSource::Given(given),
    ..ClientOptions::default().server
  };
  client_with(folder, Vec::new(), server)
}

#[test]
fn resolved_builtins_replace_the_static_list() {
  let scratch = Scratch::new();
  let path = scratch.write("main.nix", "nibProbe\n");
  let mut builtins = nib_eval::static_builtins();
  builtins.globals.push("nibProbe".to_owned());
  let (release, gate) = crossbeam_channel::bounded::<()>(0);
  let mut given = GivenBuiltins::detected(builtins);
  given.release = Some(gate);
  let mut client = client_with_builtins(scratch.path(), given);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let before = client
    .diagnostics(&uri, 1)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(
    rules(&before).contains(&"undefined-variable".to_owned()),
    "{before:?}"
  );
  drop(release);
  client
    .wait_for_builtins()
    .unwrap_or_else(|error| panic!("{error}"));
  // Discard publications from before the builtins changed.
  client.take_notifications::<lsp::PublishDiagnosticsNotification>();
  let after = client
    .next_publish(&uri)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(
    !rules(&after.diagnostics).contains(&"undefined-variable".to_owned()),
    "{after:?}"
  );
  assert_eq!(client.shutdown(), Ok(()));
}

// The probe can disable pipes even when the builtin names stay unchanged.
#[test]
fn pipe_operators_follow_the_probe() {
  let scratch = Scratch::new();
  let path = scratch.write("main.nix", "1 |> (x: x)\n");
  let (release, gate) = crossbeam_channel::bounded::<()>(0);
  let given = GivenBuiltins {
    resolution: nib_eval::Resolution {
      builtins:       nib_eval::static_builtins(),
      origin:         nib_eval::Origin::Fallback,
      warning:        None,
      pipe_operators: Some(false),
    },
    release:    Some(gate),
  };
  let mut client = client_with_builtins(scratch.path(), given);
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let before = client
    .diagnostics(&uri, 1)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(
    !rules(&before).contains(&"pipe-operator-disabled".to_owned()),
    "{before:?}"
  );
  drop(release);
  client
    .wait_for_builtins()
    .unwrap_or_else(|error| panic!("{error}"));
  // Earlier publications still use the provisional syntax settings.
  client.take_notifications::<lsp::PublishDiagnosticsNotification>();
  let after = client
    .next_publish(&uri)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(
    rules(&after.diagnostics).contains(&"pipe-operator-disabled".to_owned()),
    "{after:?}"
  );
  assert_eq!(client.shutdown(), Ok(()));
}

#[test]
fn fallback_warning_is_shown_once() {
  let scratch = Scratch::new();
  let config = scratch.write(".nib.toml", "");
  let given = GivenBuiltins {
    resolution: nib_eval::Resolution {
      builtins:       nib_eval::static_builtins(),
      origin:         nib_eval::Origin::Fallback,
      warning:        Some("could not read the builtins of `nix`".to_owned()),
      pipe_operators: None,
    },
    release:    None,
  };
  let mut client = client_with_builtins(scratch.path(), given);
  client
    .wait_for_builtins()
    .unwrap_or_else(|error| panic!("{error}"));
  fs::write(&config, "[eval]\npipe-operators = true\n").unwrap_or_default();
  config_changed(&client, &config);
  client
    .wait_for_builtins()
    .unwrap_or_else(|error| panic!("{error}"));
  let shown = client.take_notifications::<lsp::ShowMessageNotification>();
  assert_eq!(shown.len(), 1, "{shown:?}");
  assert_eq!(shown[0].kind, lsp::MessageType::Warning);
  assert!(shown[0].message.contains("could not read"), "{shown:?}");
  assert_eq!(client.shutdown(), Ok(()));
}

fn labels(client: &mut TestClient, uri: &lsp::Uri, position: lsp::Position) -> Vec<String> {
  client
    .completion(uri, position)
    .unwrap_or_else(|error| panic!("completion: {error:?}"))
    .into_iter()
    .map(|item| item.label)
    .collect()
}

#[test]
fn open_import_overrides_disk() {
  let scratch = Scratch::new();
  let main = scratch.write("main.nix", "(import ./lib.nix).\n");
  let lib = scratch.write("lib.nix", "{ onDisk = 1; }\n");
  let mut client = client(scratch.path(), vec![]);
  let main_uri = client.open(&main).unwrap_or_else(|error| panic!("{error}"));
  let end = lsp::Position {
    line:      0,
    character: 19,
  };
  assert_eq!(labels(&mut client, &main_uri, end), ["onDisk"]);
  let lib_uri = convert::path_to_uri(&lib);
  client.open_text(&lib_uri, "{ unsaved = 1; }\n", 1);
  assert_eq!(labels(&mut client, &main_uri, end), ["unsaved"]);
  client.close(&lib_uri);
  assert_eq!(labels(&mut client, &main_uri, end), ["onDisk"]);
  assert_eq!(client.shutdown(), Ok(()));
}

#[test]
fn watched_change_invalidates_imports() {
  let scratch = Scratch::new();
  let main = scratch.write("main.nix", "(import ./lib.nix).\n");
  let lib = scratch.write("lib.nix", "{ before = 1; }\n");
  let mut client = client(scratch.path(), vec![]);
  let uri = client.open(&main).unwrap_or_else(|error| panic!("{error}"));
  let end = lsp::Position {
    line:      0,
    character: 19,
  };
  assert_eq!(labels(&mut client, &uri, end), ["before"]);
  let watches_nix = client.received.iter().any(|request| {
    request.method == "client/registerCapability" && request.params.to_string().contains("**/*.nix")
  });
  assert!(watches_nix, "no .nix watcher: {:?}", client.received);
  let _ = fs::write(&lib, "{ after = 1; }\n");
  // Without the notification the server keeps what it read.
  assert_eq!(labels(&mut client, &uri, end), ["before"]);
  config_changed(&client, &lib);
  assert_eq!(labels(&mut client, &uri, end), ["after"]);
  // Creating a missing import must invalidate the cached lookup too.
  client.change(
    &uri,
    2,
    lsp::Range {
      start: lsp::Position::default(),
      end,
    },
    "(import ./later.nix).",
  );
  let end = lsp::Position {
    line:      0,
    character: 21,
  };
  assert_eq!(labels(&mut client, &uri, end), Vec::<String>::new());
  let later = scratch.write("later.nix", "{ appeared = 1; }\n");
  config_changed(&client, &later);
  assert_eq!(labels(&mut client, &uri, end), ["appeared"]);
  assert_eq!(client.shutdown(), Ok(()));
}

// Peak and current resident memory in MiB.
fn memory() -> (u64, u64) {
  let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
  let field = |name: &str| {
    status
      .lines()
      .find_map(|line| line.strip_prefix(name))
      .and_then(|rest| {
        rest
          .trim()
          .trim_end_matches("kB")
          .trim()
          .parse::<u64>()
          .ok()
      })
      .map_or(0, |kib| kib / 1024)
  };
  (field("VmHWM:"), field("VmRSS:"))
}

// Measure lazy loading and request latency while indexing nixpkgs.
// NIB_NIXPKGS=~/nixpkgs cargo test --release -p nib-test --test lsp --
// --ignored --nocapture nixpkgs
#[test]
#[ignore = "needs a nixpkgs checkout in NIB_NIXPKGS"]
fn nixpkgs_performance() {
  use std::time::{Duration, Instant};

  use nib_analysis::{
    Database,
    Db as _,
    ImportKind,
    imports,
    types::{callee_type, parameter_of},
  };

  let Some(root) = nib_test::nixpkgs() else {
    return;
  };
  let path = root.join("pkgs/top-level/all-packages.nix");
  let text = fs::read_to_string(&path).unwrap_or_else(|error| panic!("{error}"));

  // Count files loaded by the library for a single call.
  let mut db = Database::new();
  let file = db.set_file(path.clone(), text.as_str());
  let started = Instant::now();
  let edges = imports(&db, file);
  println!(
    "imports(all-packages.nix): {} edges in {:?}; {} files loaded",
    edges.len(),
    started.elapsed(),
    db.loaded_files().len()
  );
  let call = edges
    .iter()
    .find(|edge| edge.kind == ImportKind::CallPackage)
    .unwrap_or_else(|| panic!("no callPackage"));
  let started = Instant::now();
  let callee = callee_type(&db, file, call.node);
  println!(
    "callee of the first callPackage: {} parameters in {:?}; {} files loaded",
    callee
      .as_function()
      .map_or(0, |function| parameter_of(&db, function).fields().len()),
    started.elapsed(),
    db.loaded_files().len()
  );
  drop(db);

  let mut client = TestClient::start(&ClientOptions {
    encodings: vec![lsp::PositionEncodingKind::UTF8],
    folders: vec![root.clone()],
    watch_files: true,
    ..ClientOptions::default()
  })
  .unwrap_or_else(|error| panic!("{error}"));
  let opened = Instant::now();
  let uri = client.open(&path).unwrap_or_else(|error| panic!("{error}"));
  let arguments = find_position(&text, "{ ", 2, &["= callPackage ../", "{ }"])
    .unwrap_or_else(|| panic!("no `callPackage ... {{ }}` line"));
  // Find a call such as `x = callPackage ../x.nix { key = value; };`.
  let key = text
    .lines()
    .enumerate()
    .find_map(|(index, line)| {
      let call = line.find("= callPackage ../")?;
      let braces = call + line[call..].find("{ ")? + 2;
      line[braces..]
        .starts_with(|character: char| character.is_ascii_alphabetic())
        .then_some(lsp::Position {
          line:      u32::try_from(index).ok()?,
          character: u32::try_from(braces).ok()?,
        })
    })
    .unwrap_or_else(|| panic!("no `callPackage ... {{ key = ... }}` line"));
  let time = |client: &mut TestClient, what: &str| {
    let started = Instant::now();
    let count = if what == "completion" {
      client
        .completion(&uri, arguments)
        .unwrap_or_else(|error| panic!("{error:?}"))
        .len()
    } else {
      let response = client
        .request_json::<lsp::DefinitionRequest>(at(&uri, key))
        .unwrap_or_else(|error| panic!("{error:?}"));
      usize::from(response.is_some())
    };
    (started.elapsed(), count)
  };
  let cold = time(&mut client, "completion");
  let warm = (0..5)
    .map(|_| time(&mut client, "completion"))
    .collect::<Vec<_>>();
  println!(
    "completion at {}:{}: cold {:?} ({} items), warm {:?}",
    arguments.line + 1,
    arguments.character + 1,
    cold.0,
    cold.1,
    warm.iter().map(|(elapsed, _)| *elapsed).collect::<Vec<_>>()
  );
  let cold = time(&mut client, "definition");
  let warm = (0..5)
    .map(|_| time(&mut client, "definition"))
    .collect::<Vec<_>>();
  println!(
    "definition at {}:{}: cold {:?} (found: {}), warm {:?}",
    key.line + 1,
    key.character + 1,
    cold.0,
    cold.1,
    warm.iter().map(|(elapsed, _)| *elapsed).collect::<Vec<_>>()
  );
  let mut slowest = Duration::ZERO;
  let mut asked = 0;
  let indexed = loop {
    let found = client
      .take_notifications::<lsp::LogMessageNotification>()
      .into_iter()
      .find(|message| message.message.contains("indexed"));
    if let Some(found) = found {
      break found.message;
    }
    assert!(
      opened.elapsed() < Duration::from_secs(55),
      "indexing too slow"
    );
    let (elapsed, _) = time(&mut client, "completion");
    slowest = slowest.max(elapsed);
    asked += 1;
    std::thread::sleep(Duration::from_millis(100));
  };
  let (peak, current) = memory();
  println!(
    "{indexed}; {asked} completions meanwhile, slowest {slowest:?}; memory: peak {peak} MiB, now \
     {current} MiB"
  );
  let after_index = (0..5)
    .map(|_| time(&mut client, "completion").0)
    .collect::<Vec<_>>();
  println!("completion after indexing: {after_index:?}");
  for query in ["mkOption", "hello", "mkdrv"] {
    let started = Instant::now();
    let found = client
      .request_json::<lsp::WorkspaceSymbolRequest>(serde_json::json!({ "query": query }))
      .unwrap_or_else(|error| panic!("{error:?}"));
    let count = match found {
      Some(lsp::WorkspaceSymbolResponse::WorkspaceSymbolList(list)) => list.len(),
      Some(lsp::WorkspaceSymbolResponse::SymbolInformationList(list)) => list.len(),
      None => 0,
    };
    println!(
      "workspace symbols `{query}`: {count} in {:?}",
      started.elapsed()
    );
  }
  // `mkOption` has references throughout the tree.
  let options = root.join("lib/options.nix");
  let options_text = fs::read_to_string(&options).unwrap_or_else(|error| panic!("{error}"));
  let definition = find_position(&options_text, "mkOption =", 0, &[])
    .unwrap_or_else(|| panic!("no `mkOption =` in lib/options.nix"));
  let options_uri = client
    .open(&options)
    .unwrap_or_else(|error| panic!("{error}"));
  for round in 0..2 {
    let started = Instant::now();
    let mut params = at(&options_uri, definition);
    params["context"] = serde_json::json!({ "includeDeclaration": false });
    let found = client
      .request_json::<lsp::ReferencesRequest>(params)
      .unwrap_or_else(|error| panic!("{error:?}"))
      .unwrap_or_default();
    println!(
      "references to mkOption (round {round}): {} in {:?}",
      found.len(),
      started.elapsed()
    );
  }
  assert_eq!(client.shutdown(), Ok(()));

  // Measure reverse imports using the same sharded index as the server.
  let db = Database::new();
  db.set_workspace(nib_analysis::workspace::nix_files(&root).flatten());
  let started = Instant::now();
  let files = nib_analysis::index::workspace_index(&db)
    .iter()
    .map(|shard| shard.files.len())
    .sum::<usize>();
  println!("index of {files} files built in {:?}", started.elapsed());
  for (name, target) in [
    ("all-packages.nix", path),
    ("lib/default.nix", root.join("lib/default.nix")),
  ] {
    let target = db.load(&target);
    for round in 0..2 {
      let started = Instant::now();
      let found = nib_analysis::importers(&db, target);
      println!(
        "importers of {name} (round {round}): {} in {:?}",
        found.len(),
        started.elapsed()
      );
    }
  }
}

fn wait_for_rules(
  client: &mut TestClient,
  uri: &lsp::Uri,
  wanted: impl Fn(&[String]) -> bool,
) -> Vec<String> {
  loop {
    match client.next_publish(uri) {
      Ok(published) => {
        let found = rules(&published.diagnostics);
        if wanted(&found) {
          return found;
        }
      },
      Err(error) => panic!("waiting for diagnostics: {error}"),
    }
  }
}

// NIB_TEST_EVAL=1 enables real Nix evaluation of the standalone fixture.
#[test]
fn evaluation_reaches_the_editor() {
  if std::env::var_os("NIB_TEST_EVAL").is_none_or(|value| value != "1") {
    return;
  }
  let scratch = Scratch::new();
  let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../nib-eval/tests/fixtures/eval");
  assert!(scratch.copy_from(&fixture).is_ok());
  let mut client = TestClient::start(&ClientOptions {
    folders: vec![scratch.path().to_owned()],
    server: ServerOptions {
      inputs: nib_lsp::InputsSource::Discover,
      evaluation: EvaluationSource::Evaluate,
      ..ClientOptions::default().server
    },
    ..ClientOptions::default()
  })
  .unwrap_or_else(|error| panic!("starting the client: {error}"));
  let path = scratch.path().join("configuration.nix");
  let uri = client
    .open(&path)
    .unwrap_or_else(|error| panic!("opening: {error}"));
  wait_for_rules(&mut client, &uri, |rules| {
    rules.iter().any(|rule| rule == "unknown-option")
      && rules.iter().any(|rule| rule == "unknown-package")
  });
  client.notify::<lsp::DidSaveTextDocumentNotification>(lsp::DidSaveTextDocumentParams {
    text_document: lsp::TextDocumentIdentifier { uri: uri.clone() },
    text:          None,
  });
  wait_for_rules(&mut client, &uri, |rules| {
    rules.iter().any(|rule| rule == "evaluation-warning")
  });
  // The first hover triggers the package detail lookup for `pkgs.curl`.
  let position = lsp::Position {
    line:      6,
    character: 10,
  };
  let mut shown = String::new();
  for _ in 0..100 {
    shown = match client.hover(&uri, position) {
      Ok(Some(hover)) => {
        match hover.contents {
          lsp::Contents::MarkupContent(content) => content.value,
          other => format!("{other:?}"),
        }
      },
      other => format!("{other:?}"),
    };
    if shown.contains("curl-8.0") {
      break;
    }
    std::thread::sleep(std::time::Duration::from_millis(100));
  }
  assert!(shown.contains("The curl package."), "{shown}");
  assert_eq!(client.shutdown(), Ok(()));
}
