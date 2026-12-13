//! Exercise `nib lsp` over stdio, from the handshake through process exit.
#![expect(clippy::tests_outside_test_module, reason = "integration test")]

use std::process::Command;

use gen_lsp_types as lsp;
use nib_test::{
  Scratch,
  lsp::{ClientOptions, TestClient, action_edits, apply_edits},
};

// A non-BMP character before the edit gives different UTF-8 and UTF-16 columns.
#[test]
fn edit_fix_and_reopen() -> Result<(), String> {
  for (encoding, pull) in [
    (lsp::PositionEncodingKind::UTF8, true),
    (lsp::PositionEncodingKind::UTF16, false),
  ] {
    let root = Scratch::new();
    let text = r#"["😀" (let unused = 1; in 2)]"#;
    let path = root.write("main.nix", text);
    let options = ClientOptions {
      folders: vec![root.path().to_owned()],
      encodings: vec![encoding],
      pull_diagnostics: pull,
      ..ClientOptions::default()
    };
    let mut client = TestClient::stdio(
      &options,
      Command::new(env!("CARGO_BIN_EXE_nib"))
        .arg("lsp")
        .current_dir(root.path())
        .env(nib_eval::DISABLE_VARIABLE, "0")
        .env(nib_analysis::config::USER_VARIABLE, ""),
    )?;
    client.wait_for_index()?;
    let uri = client.open(&path)?;
    let original = client.diagnostics(&uri, 1)?;
    let diagnostic = original
      .iter()
      .find(|d| d.code == Some(lsp::Code::String("unused-binding".into())))
      .ok_or_else(|| format!("expected unused-binding, got {original:?}"))?;
    let actions = client
      .code_actions(
        &uri,
        diagnostic.range,
        Some(&[lsp::CodeActionKind::QuickFix]),
      )
      .map_err(|e| e.message)?;
    let action = actions
      .iter()
      .find(|a| a.title == "Remove unused `let`")
      .ok_or_else(|| format!("missing quick fix: {actions:?}"))?;
    let edits = action_edits(action, &uri);
    let fixed = apply_edits(text, &edits, client.encoding)?;
    assert_eq!(fixed, r#"["😀" (2)]"#);
    let mut version = 1;
    let mut edits = edits;
    edits.sort_by_key(|e| std::cmp::Reverse((e.range.start.line, e.range.start.character)));
    for edit in edits {
      version += 1;
      client.change(&uri, version, edit.range, &edit.new_text);
    }
    let after = client.diagnostics(&uri, version)?;
    assert!(after.iter().all(|d| d.code != diagnostic.code));
    client.close(&uri);
    if !pull {
      assert_eq!(
        client.next_publish(&uri)?.diagnostics,
        Vec::<lsp::Diagnostic>::new()
      );
    }
    client.open_text(&uri, text, version + 1);
    assert_eq!(client.diagnostics(&uri, version + 1)?, original);
    client.shutdown()?;
  }
  Ok(())
}
