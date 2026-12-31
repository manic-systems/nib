# nib for VS Code

[Install nib](https://github.com/manic-systems/nib#install), then build
the VS Code extension from the root of your nib checkout.

```sh
nix build .#vscode-extension --print-out-path
code --install-extension '<store path from the above command>'
```

Restart VS Code and open a `.nix` file. The extension starts `nib lsp`
automatically. For syntax highlighting, you can also install
[Nix by bbenoist](https://marketplace.visualstudio.com/items?itemName=bbenoist.Nix).

## Settings

If VS Code can't find `nib` on `PATH`, set `nib.server.path` to the
absolute path of the executable in your user settings.

To fix and format on save, add this to `settings.json`.

```json
{
  "[nix]": {
    "editor.defaultFormatter": "manic-systems.nib",
    "editor.formatOnSave": true,
    "editor.codeActionsOnSave": { "source.fixAll.nib": "explicit" }
  }
}
```

Configure [rules and formatting](https://github.com/manic-systems/nib/blob/main/docs/configuration.md)
in `.nib.toml` or `.nib/config.toml`.
