//! Workspace requests against local flakes and a stand-in Nix binary.

#![expect(
  clippy::tests_outside_test_module,
  reason = "integration tests are their own crate"
)]
#![expect(clippy::panic, reason = "a test fails by panicking")]

use std::{
  collections::BTreeMap,
  fs,
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use gen_lsp_types as lsp;
use lsp_server::ErrorCode;
use nib_eval::{Discovery, InputSource, LookupEntry, NixUse, Reason, Unresolved};
use nib_lsp::{InputsSource, ServerOptions, convert};
use nib_test::{
  Scratch,
  lsp::{ClientOptions, TestClient, apply_edits, at as lsp_at},
};

fn client(folder: &Path, discovery: Option<Discovery>) -> TestClient {
  let defaults = ClientOptions::default();
  let inputs = discovery.map_or(InputsSource::None, |discovery| {
    InputsSource::Given(Box::new(discovery))
  });
  TestClient::start(&ClientOptions {
    encodings: vec![lsp::PositionEncodingKind::UTF8],
    folders: vec![folder.to_owned()],
    watch_files: true,
    server: ServerOptions {
      inputs,
      user_config: vec![folder.join("user.toml")],
      ..defaults.server.clone()
    },
    ..defaults
  })
  .unwrap_or_else(|error| panic!("starting the client: {error}"))
}

// Both inputs are locked. Only `foo` is in the store.
fn discovery(root: &Path, pinned: &Path) -> Discovery {
  Discovery {
    flake:       None,
    source:      InputSource::Flake,
    inputs:      BTreeMap::from([
      ("self".to_owned(), root.to_owned()),
      ("foo".to_owned(), pinned.to_owned()),
    ]),
    nested:      BTreeMap::new(),
    tack:        None,
    lookup_path: vec![LookupEntry {
      prefix: "foo".to_owned(),
      path:   pinned.to_owned(),
    }],
    unresolved:  vec![Unresolved {
      name:   "bar".to_owned(),
      reason: Reason::NotFetched {
        store_path: PathBuf::from("/nix/store/0000-source"),
      },
    }],
    warnings:    vec!["a warning from discovery".to_owned()],
    nix:         NixUse::Disabled,
  }
}

fn wait_for_inputs(client: &mut TestClient) -> String {
  client
    .wait_for_inputs()
    .unwrap_or_else(|error| panic!("{error}"))
    .message
}

const fn position(line: u32, character: u32) -> lsp::Position {
  lsp::Position { line, character }
}

fn changed(client: &TestClient, path: &Path, kind: lsp::FileChangeType) {
  client.notify::<lsp::DidChangeWatchedFilesNotification>(lsp::DidChangeWatchedFilesParams {
    changes: vec![lsp::FileEvent {
      uri: convert::path_to_uri(path),
      kind,
    }],
  });
}

fn definition_targets(client: &mut TestClient, uri: &lsp::Uri, at: lsp::Position) -> Vec<lsp::Uri> {
  let response = client
    .request_json::<lsp::DefinitionRequest>(lsp_at(uri, at))
    .unwrap_or_else(|error| panic!("{error:?}"));
  match response {
    Some(lsp::DefinitionResponse::DefinitionLinkList(links)) => {
      links.into_iter().map(|link| link.target_uri).collect()
    },
    Some(lsp::DefinitionResponse::Definition(lsp::Definition::LocationList(locations))) => {
      locations.into_iter().map(|location| location.uri).collect()
    },
    _ => Vec::new(),
  }
}

#[test]
fn discovered_inputs_reach_the_analysis() {
  let scratch = Scratch::new();
  let pinned = scratch.path().join("store/foo");
  scratch.write("store/foo/default.nix", "{ fromFoo = true; }\n");
  let main = scratch.write("main.nix", "(import <foo>).fromFoo\n");
  let flake = scratch.write(
    "flake.nix",
    "{\n  inputs.bar.url = \"github:example/bar\";\n  outputs = { self, foo, ... }: { x = (import \
     foo).fromFoo; };\n}\n",
  );
  let mut client = client(scratch.path(), Some(discovery(scratch.path(), &pinned)));
  let logged = wait_for_inputs(&mut client);
  assert!(logged.contains("foo") && logged.contains("bar"), "{logged}");
  let main_uri = client.open(&main).unwrap_or_else(|error| panic!("{error}"));
  let target = convert::path_to_uri(&pinned.join("default.nix"));
  assert_eq!(
    definition_targets(&mut client, &main_uri, position(0, 17)),
    std::slice::from_ref(&target)
  );
  // Hints computed before discovery lack the types the inputs give.
  assert!(
    client
      .received
      .iter()
      .any(|request| request.method == "workspace/inlayHint/refresh"),
    "no hint refresh: {:?}",
    client.received
  );
  let flake_uri = client
    .open(&flake)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(
    definition_targets(&mut client, &flake_uri, position(2, 52)),
    [target]
  );
  let actions = client
    .code_actions(
      &flake_uri,
      lsp::Range {
        start: position(1, 10),
        end:   position(1, 10),
      },
      None,
    )
    .unwrap_or_else(|error| panic!("{error:?}"));
  let fetch = actions
    .iter()
    .find_map(|action| action.command.as_ref())
    .unwrap_or_else(|| panic!("no fetch action: {actions:?}"));
  assert_eq!(fetch.command, "nib.fetchInput");
  // Rediscovery after a lock change must not repeat the warning.
  changed(
    &client,
    &scratch.path().join("flake.lock"),
    lsp::FileChangeType::Changed,
  );
  wait_for_inputs(&mut client);
  let warnings = client
    .take_notifications::<lsp::ShowMessageNotification>()
    .into_iter()
    .filter(|message| message.message.contains("a warning from discovery"))
    .count();
  assert_eq!(warnings, 1);
  assert_eq!(client.shutdown(), Ok(()));
}

#[test]
fn changed_functions_refresh_inlay_hints() {
  let scratch = Scratch::new();
  let main = scratch.write("main.nix", "(import ./lib.nix) 1 2");
  let lib = scratch.write("lib.nix", "left: right: left");
  let mut client = client(scratch.path(), None);
  client.open(&main).unwrap_or_else(|error| panic!("{error}"));
  let lib_uri = client.open(&lib).unwrap_or_else(|error| panic!("{error}"));
  client
    .wait_for_index()
    .unwrap_or_else(|error| panic!("{error}"));
  let refreshes = |client: &mut TestClient| {
    // The server handles the change before it answers.
    client
      .hover(&lib_uri, position(0, 0))
      .unwrap_or_else(|error| panic!("{error:?}"));
    std::mem::take(&mut client.received)
      .iter()
      .filter(|request| request.method == "workspace/inlayHint/refresh")
      .count()
  };
  refreshes(&mut client);

  changed(&client, &lib, lsp::FileChangeType::Changed);
  assert_eq!(refreshes(&mut client), 1, "after a watcher event");

  client.notify::<lsp::DidSaveTextDocumentNotification>(lsp::DidSaveTextDocumentParams {
    text_document: lsp::TextDocumentIdentifier {
      uri: lib_uri.clone(),
    },
    text:          None,
  });
  assert_eq!(refreshes(&mut client), 1, "after a save");
  assert_eq!(client.shutdown(), Ok(()));
}

// SHA-256 of the empty string, reported by the fake nix-build.
#[cfg(unix)]
const EMPTY_HASH: &str = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";

// Log arguments in bin/calls. The PID and delay let tests shut down
// mid-fetch. Builds report a hash mismatch so the server can extract the hash.
#[cfg(unix)]
fn fake_nix(scratch: &Scratch, delay: u32) -> PathBuf {
  let script = format!(
    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"${{0%/*}}/calls\"\ncase \"$1\" in\n  --version) echo \
     'nix (Nix) 2.36.0' ;;\n  --no-out-link) echo $$ > \"${{0%/*}}/pid\"; sleep {delay}; printf \
     'error: hash mismatch in fixed-output derivation \\047/nix/store/x.drv\\047:\\n  specified: \
     sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\\n     got:    {EMPTY_HASH}\\n' >&2; \
     exit 1 ;;\n  *) echo $$ > \"${{0%/*}}/pid\"; sleep {delay}; echo \
     '\"/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source\"' ;;\nesac\n"
  );
  scratch.programs("bin", &["nix", "nix-instantiate", "nix-build"], &script)
}

const LOCK: &str = r#"{
  "nodes": {
    "bar": {
      "locked": {
        "dir": "sub",
        "lastModified": 1700000000,
        "narHash": "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        "owner": "example",
        "repo": "bar",
        "rev": "0123456789abcdef0123456789abcdef01234567",
        "type": "github"
      },
      "original": { "owner": "example", "repo": "bar", "type": "github" }
    },
    "root": { "inputs": { "bar": "bar" } }
  },
  "root": "root",
  "version": 7
}
"#;

#[cfg(unix)]
fn fetch_workspace(delay: u32) -> (Scratch, PathBuf) {
  let scratch = Scratch::new();
  let nix = fake_nix(&scratch, delay);
  let bin = scratch.path().join("bin");
  scratch.write(
    "user.toml",
    &format!("[eval]\nbinary = \"{}\"\n", nix.display()),
  );
  scratch.write("flake.lock", LOCK);
  scratch.write(
    "flake.nix",
    "{ inputs.bar.url = \"github:example/bar\"; }\n",
  );
  (scratch, bin)
}

fn fetch_params(dir: &Path) -> lsp::ExecuteCommandParams {
  lsp::ExecuteCommandParams {
    command:                   "nib.fetchInput".to_owned(),
    arguments:                 Some(vec![
      serde_json::Value::String(dir.display().to_string()),
      serde_json::Value::String("bar".to_owned()),
    ]),
    work_done_progress_params: lsp::WorkDoneProgressParams::default(),
  }
}

#[cfg(unix)]
#[test]
fn fetch_command_runs_nix_and_discovers_again() {
  let (scratch, bin) = fetch_workspace(0);
  let pinned = scratch.path().join("store/foo");
  let mut client = client(scratch.path(), Some(discovery(scratch.path(), &pinned)));
  wait_for_inputs(&mut client);
  let result = client
    .request::<lsp::ExecuteCommandRequest>(fetch_params(scratch.path()))
    .unwrap_or_else(|error| panic!("{error:?}"));
  assert_eq!(
    result,
    Some(serde_json::json!([
      "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-source"
    ]))
  );
  let calls = fs::read_to_string(bin.join("calls")).unwrap_or_default();
  let fetch = calls
    .lines()
    .find(|line| line.contains("fetchTree"))
    .unwrap_or_else(|| panic!("no fetch: {calls}"));
  assert!(
    fetch.starts_with("--read-write-mode --extra-experimental-features flakes --eval --json"),
    "{fetch}"
  );
  assert!(
    fetch.contains(r#"\"rev\":\"0123456789abcdef0123456789abcdef01234567\""#),
    "{fetch}"
  );
  assert!(!fetch.contains(r#"\"dir\""#), "{fetch}");
  assert!(
    client
      .received
      .iter()
      .any(|request| request.method == "window/workDoneProgress/create"),
    "{:?}",
    client.received
  );
  let progress = client.take_notifications::<lsp::ProgressNotification>();
  let kinds = progress
    .iter()
    .filter_map(|params| params.value.get("kind")?.as_str().map(str::to_owned))
    .collect::<Vec<_>>();
  assert_eq!(kinds, ["begin", "end"]);
  wait_for_inputs(&mut client);
  assert_eq!(client.shutdown(), Ok(()));
}

fn questions(client: &TestClient) -> Vec<lsp::ShowMessageRequestParams> {
  client
    .received
    .iter()
    .filter(|request| request.method == "window/showMessageRequest")
    .filter_map(|request| serde_json::from_value(request.params.clone()).ok())
    .collect()
}

#[cfg(unix)]
#[test]
fn unfetched_inputs_are_offered_once() {
  let (scratch, bin) = fetch_workspace(0);
  let pinned = scratch.path().join("store/foo");
  let given = Discovery {
    nix: NixUse::Asked,
    ..discovery(scratch.path(), &pinned)
  };
  let mut client = client(scratch.path(), Some(given));
  client.answers.insert(
    "window/showMessageRequest".to_owned(),
    serde_json::json!({ "title": "Fetch inputs" }),
  );
  wait_for_inputs(&mut client);
  let token = lsp::ProgressToken::String("nib-run-1".to_owned());
  let end = |params: &lsp::ProgressParams| {
    params.token == token
      && params.value.get("kind").and_then(serde_json::Value::as_str) == Some("end")
  };
  client
    .next_notification::<lsp::ProgressNotification>(end)
    .unwrap_or_else(|error| panic!("the fetch did not end: {error}"));
  let asked = questions(&client);
  assert_eq!(asked.len(), 1, "{asked:?}");
  assert!(
    asked[0]
      .message
      .ends_with("missing flake input in the Nix store: bar"),
    "{}",
    asked[0].message
  );
  let calls = fs::read_to_string(bin.join("calls")).unwrap_or_default();
  assert!(calls.contains("fetchTree"), "{calls}");
  let begin = client
    .take_notifications::<lsp::ProgressNotification>()
    .into_iter()
    .find(|params| params.token == token)
    .unwrap_or_else(|| panic!("no progress on {token:?}"));
  assert_eq!(
    begin.value.get("cancellable"),
    Some(&serde_json::json!(true))
  );
  // Neither rediscovery after the fetch nor a lock change should prompt again.
  wait_for_inputs(&mut client);
  changed(
    &client,
    &scratch.path().join("flake.lock"),
    lsp::FileChangeType::Changed,
  );
  wait_for_inputs(&mut client);
  // The response arrives after any prompt.
  let _ = client.request::<lsp::ExecuteCommandRequest>(lsp::ExecuteCommandParams {
    command:                   "nib.none".to_owned(),
    arguments:                 None,
    work_done_progress_params: lsp::WorkDoneProgressParams::default(),
  });
  assert_eq!(questions(&client).len(), 1);
  assert_eq!(client.shutdown(), Ok(()));
}

// Outstanding requests must receive replies before the shutdown response.
#[cfg(unix)]
#[test]
fn shutdown_answers_running_requests() {
  let (scratch, bin) = fetch_workspace(10);
  let mut client = client(scratch.path(), None);
  let running = client.send_request::<lsp::ExecuteCommandRequest>(fetch_params(scratch.path()));
  let started = Instant::now();
  while !fs::read_to_string(bin.join("calls")).is_ok_and(|calls| calls.contains("fetchTree")) {
    assert!(
      started.elapsed() < Duration::from_secs(30),
      "the fetch never started"
    );
    std::thread::sleep(Duration::from_millis(10));
  }
  let shutdown = client.send_request::<lsp::ShutdownRequest>(());
  let answer = client
    .response(&shutdown)
    .unwrap_or_else(|error| panic!("{error}"));
  assert!(answer.response_result.is_ok(), "{answer:?}");
  let order = client.answered.clone();
  let position = |id| order.iter().position(|answered| *answered == id);
  assert!(
    position(running.clone()) < position(shutdown.clone()) && position(running.clone()).is_some(),
    "{order:?}"
  );
  let cancelled = client
    .response(&running)
    .unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(
    cancelled.response_result.err().map(|error| error.code),
    Some(ErrorCode::RequestCanceled as i32)
  );
  let pid = fs::read_to_string(bin.join("pid")).unwrap_or_default();
  let started = Instant::now();
  while std::process::Command::new("kill")
    .args(["-0", pid.trim()])
    .stderr(std::process::Stdio::null())
    .status()
    .is_ok_and(|status| status.success())
  {
    assert!(
      started.elapsed() < Duration::from_secs(5),
      "the fetch outlived the shutdown"
    );
    std::thread::sleep(Duration::from_millis(10));
  }
  assert_eq!(client.exit(), Ok(()));
}

// A local fetcher keeps the build independent of nixpkgs.
const LOCAL_FETCH: &str = "let\n  fetchLocal =\n    { url, hash }:\n    \
                           derivation {\n      name = \"source\";\n      \
                           system = \"builtin\";\n      builder = \
                           \"builtin:fetchurl\";\n      inherit url;\n      \
                           outputHash = hash;\n      outputHashMode = \
                           \"flat\";\n    };\nin\nfetchLocal {\n  url = \
                           \"https://example.org/a\";\n  hash = \"\";\n}\n";

fn fill_command(client: &mut TestClient, uri: &lsp::Uri) -> lsp::Command {
  let cursor = lsp::Range {
    start: position(13, 2),
    end:   position(13, 2),
  };
  let actions = client
    .code_actions(uri, cursor, None)
    .unwrap_or_else(|error| panic!("{error:?}"));
  actions
    .iter()
    .find_map(|action| {
      action
        .command
        .as_ref()
        .filter(|command| command.command == "nib.fillHash")
    })
    .cloned()
    .unwrap_or_else(|| panic!("no hash action: {actions:?}"))
}

fn execute(command: lsp::Command) -> lsp::ExecuteCommandParams {
  lsp::ExecuteCommandParams {
    command:                   command.command,
    arguments:                 command.arguments,
    work_done_progress_params: lsp::WorkDoneProgressParams::default(),
  }
}

// Each edit must target the version used to compute the action.
fn applied(client: &TestClient, uri: &lsp::Uri, version: i32, text: &str) -> String {
  let mut text = text.to_owned();
  for request in client
    .received
    .iter()
    .filter(|request| request.method == "workspace/applyEdit")
  {
    let params = serde_json::from_value::<lsp::ApplyWorkspaceEditParams>(request.params.clone())
      .unwrap_or_else(|error| panic!("{error}"));
    for change in params.edit.document_changes.unwrap_or_default() {
      let lsp::DocumentChange::TextDocumentEdit(edit) = change else {
        panic!("not a text edit: {change:?}");
      };
      assert_eq!(edit.text_document.text_document_identifier.uri, *uri);
      assert_eq!(edit.text_document.version, Some(version));
      let edits = edit
        .edits
        .into_iter()
        .map(|edit| {
          match edit {
            lsp::Edit::TextEdit(edit) => edit,
            other => panic!("not a plain edit: {other:?}"),
          }
        })
        .collect::<Vec<_>>();
      text = apply_edits(&text, &edits, client.encoding).unwrap_or_else(|error| panic!("{error}"));
    }
  }
  text
}

#[cfg(unix)]
#[test]
fn fill_hash_command_writes_the_hash() {
  let (scratch, bin) = fetch_workspace(0);
  let text = LOCAL_FETCH;
  let main = scratch.write("main.nix", text);
  let mut client = client(scratch.path(), None);
  let uri = client.open(&main).unwrap_or_else(|error| panic!("{error}"));
  let command = fill_command(&mut client, &uri);
  let result = client
    .request::<lsp::ExecuteCommandRequest>(execute(command.clone()))
    .unwrap_or_else(|error| panic!("{error:?}"));
  assert_eq!(
    result,
    Some(serde_json::Value::String(EMPTY_HASH.to_owned()))
  );
  let calls = fs::read_to_string(bin.join("calls")).unwrap_or_default();
  // The logged expression spans multiple lines.
  let build = calls
    .split("--no-out-link")
    .nth(1)
    .unwrap_or_else(|| panic!("no build: {calls}"));
  assert!(
    build.contains("-E let\n  fetchLocal = { url, hash }:\n    derivation {\n      name")
      && build.contains("hash = \"sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=\""),
    "{build}"
  );
  assert_eq!(
    applied(&client, &uri, 1, text),
    text.replace("hash = \"\"", &format!("hash = \"{EMPTY_HASH}\""))
  );
  let progress = client.take_notifications::<lsp::ProgressNotification>();
  assert_eq!(progress.len(), 2, "{progress:?}");
  // Editing the document invalidates the old action.
  client.change(
    &uri,
    2,
    lsp::Range {
      start: position(0, 0),
      end:   position(0, 0),
    },
    "# changed\n",
  );
  let stale = client.request::<lsp::ExecuteCommandRequest>(execute(command));
  assert_eq!(
    stale.err().map(|error| error.code),
    Some(ErrorCode::ContentModified as i32)
  );
  assert_eq!(client.shutdown(), Ok(()));
}

#[test]
fn renamed_file_keeps_cross_file_answers() {
  let scratch = Scratch::new();
  let lib = scratch.write("lib.nix", "{ greet = 1; }\n");
  let main_text = "(import ./lib.nix).greet\n";
  let main = scratch.write("main.nix", main_text);
  let mut client = client(scratch.path(), None);
  let new = scratch.path().join("core/lib.nix");
  let edit = client
    .request::<lsp::WillRenameFilesRequest>(lsp::RenameFilesParams {
      files: vec![lsp::FileRename {
        old_uri: convert::path_to_uri(&lib),
        new_uri: convert::path_to_uri(&new),
      }],
    })
    .unwrap_or_else(|error| panic!("{error:?}"));
  let changes = edit.and_then(|edit| edit.changes).unwrap_or_default();
  let edits = changes
    .get(&convert::path_to_uri(&main))
    .unwrap_or_else(|| panic!("main.nix is not edited: {changes:?}"));
  let edited =
    apply_edits(main_text, edits, client.encoding).unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(edited, "(import ./core/lib.nix).greet\n");
  assert!(fs::write(&main, &edited).is_ok());
  assert!(fs::create_dir_all(scratch.path().join("core")).is_ok());
  assert!(fs::rename(&lib, &new).is_ok());
  changed(&client, &lib, lsp::FileChangeType::Deleted);
  changed(&client, &new, lsp::FileChangeType::Created);
  changed(&client, &main, lsp::FileChangeType::Changed);
  let uri = client.open(&new).unwrap_or_else(|error| panic!("{error}"));
  let mut params = lsp_at(&uri, position(0, 3));
  params["context"] = serde_json::json!({ "includeDeclaration": false });
  let found = client
    .request_json::<lsp::ReferencesRequest>(params)
    .unwrap_or_else(|error| panic!("{error:?}"))
    .unwrap_or_default();
  assert_eq!(
    found
      .iter()
      .map(|location| location.uri.clone())
      .collect::<Vec<_>>(),
    [convert::path_to_uri(&main)]
  );
  assert_eq!(client.shutdown(), Ok(()));
}
