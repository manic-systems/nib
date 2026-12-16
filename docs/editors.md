# Editors

[Install nib](/README.md#install) and restart your editor.
The examples assume your editor can find `nib` on `PATH`. If you ran
`nix build` instead, use the absolute path to `result/bin/nib`.

[Zed](#zed) | [VS Code](#vs-code) | [Helix](#helix) | [Neovim](#neovim) | [Emacs](#emacs)

## Zed

[Install the nib extension](/editors/zed/README.md), then enable it
in `settings.json`.

```json
{
  "languages": {
    "Nix": {
      "language_servers": ["nib", "!nil", "!nixd", "..."],
      "formatter": "language_server",
      "format_on_save": "on"
    }
  }
}
```

If Zed cannot find `nib`, set `lsp.nib.binary.path` to the absolute
path of `result/bin/nib`. Restart the language server after rebuilding.

To pass [editor settings](configuration.md#editor-settings), set
`lsp.nib.settings` or `lsp.nib.initialization_options` in `settings.json`:

```json
{
  "lsp": {
    "nib": {
      "settings": {
        "configuration": { "lint": { "ignore": ["unused-with"] } }
      }
    }
  }
}
```

To use the Nix extension alone, point its `nil` entry at nib.
Zed will list the server as `nil`.

```json
{
  "languages": { "Nix": { "language_servers": ["nil", "!nixd", "..."] } },
  "lsp": {
    "nil": {
      "binary": { "path": "/path/to/result/bin/nib", "arguments": ["lsp"] }
    }
  }
}
```

## VS Code

[Install the extension](/editors/vscode/README.md) and open a Nix file.
Set `nib.server.path` if `nib` is outside `PATH`. The extension passes
`nib.configuration` and `nib.configurationPreference` to the server, see
[Editor settings](configuration.md#editor-settings). Untrusted workspaces
ignore workspace settings and `nib.toml` files.

## Helix

Add this to `~/.config/helix/languages.toml` or `.helix/languages.toml`.
If `nib` is outside `PATH`, set `command` to its absolute path.

```toml
[language-server.nib]
command = "nib"
args = ["lsp"]

[[language]]
name = "nix"
language-servers = ["nib"]
auto-format = true
```

To pass [editor settings](configuration.md#editor-settings), add a
`config` table under `[language-server.nib]`, such as
`config.configuration.lint.ignore = ["unused-with"]`.

If your Helix version supports `code-actions-on-save`, set it to
`["source.fixAll.nib"]` under `[[language]]`.

## Neovim

Add this to `init.lua` on Neovim 0.11 or newer.

```lua
vim.lsp.config('nib', {
  cmd = { 'nib', 'lsp' },
  filetypes = { 'nix' },
  root_markers = { 'nib.toml', 'flake.nix', '.git' },
  -- Optional, see the editor settings in configuration.md.
  settings = {
    nib = {
      configuration = { lint = { ignore = { 'unused-with' } } },
    },
  },
})
vim.lsp.enable('nib')
```

Run `:echo exepath('nib')` in Neovim. If it prints nothing, replace
`'nib'` in `cmd` with the absolute path to the executable.

## Emacs

Run `M-: (executable-find "nib")`. If it returns `nil`, replace the
executable name in the command below with its absolute path.

With Eglot on Emacs 29 or newer, add this to `init.el`.

```elisp
(with-eval-after-load 'eglot
  (add-to-list 'eglot-server-programs
               '((nix-mode nix-ts-mode) . ("nib" "lsp"))))

(add-hook 'nix-mode-hook #'eglot-ensure)
(add-hook 'nix-ts-mode-hook #'eglot-ensure)
```

For `lsp-mode`, register nib instead.

```elisp
(with-eval-after-load 'lsp-mode
  (add-to-list 'lsp-language-id-configuration '(nix-mode . "nix"))
  (add-to-list 'lsp-language-id-configuration '(nix-ts-mode . "nix"))
  (lsp-register-client
   (make-lsp-client
    :new-connection (lsp-stdio-connection '("nib" "lsp"))
    :activation-fn (lsp-activate-on "nix")
    :server-id 'nib
    :priority 1)))

(add-hook 'nix-mode-hook #'lsp-deferred)
(add-hook 'nix-ts-mode-hook #'lsp-deferred)
```
