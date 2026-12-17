//! Zed runs `nib lsp` by default. Binary and argument overrides are
//! independent.

use zed_extension_api::{self as zed, serde_json, settings::LspSettings, LanguageServerId, Result};

struct NibExtension;

fn lsp_settings(
  language_server_id: &LanguageServerId,
  worktree: &zed::Worktree,
) -> Option<LspSettings> {
  LspSettings::for_worktree(language_server_id.as_ref(), worktree).ok()
}

impl zed::Extension for NibExtension {
  fn new() -> Self {
    Self
  }

  fn language_server_command(
    &mut self,
    language_server_id: &LanguageServerId,
    worktree: &zed::Worktree,
  ) -> Result<zed::Command> {
    let binary = lsp_settings(language_server_id, worktree).and_then(|settings| settings.binary);
    let args = binary
      .as_ref()
      .and_then(|binary| binary.arguments.clone())
      .unwrap_or_else(|| vec!["lsp".to_owned()]);
    let path = binary
      .and_then(|binary| binary.path)
      .or_else(|| worktree.which("nib"))
      .ok_or("Install nib on PATH or set `lsp.nib.binary.path` in Zed.")?;

    Ok(zed::Command {
      command: path,
      args,
      env: worktree.shell_env(),
    })
  }

  fn language_server_initialization_options(
    &mut self,
    language_server_id: &LanguageServerId,
    worktree: &zed::Worktree,
  ) -> Result<Option<serde_json::Value>> {
    Ok(
      lsp_settings(language_server_id, worktree)
        .and_then(|settings| settings.initialization_options),
    )
  }

  fn language_server_workspace_configuration(
    &mut self,
    language_server_id: &LanguageServerId,
    worktree: &zed::Worktree,
  ) -> Result<Option<serde_json::Value>> {
    Ok(lsp_settings(language_server_id, worktree).and_then(|settings| settings.settings))
  }
}

zed::register_extension!(NibExtension);
