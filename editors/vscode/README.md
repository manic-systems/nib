# nib for VS Code

[Install nib](https://github.com/manic-systems/nib#install), then build
the VS Code extension from the root of your nib checkout.

```sh
nix develop
cd editors/vscode
npm ci
npm run package
code --install-extension nib-0.1.0.vsix
```

Restart VS Code and open a `.nix` file. The extension starts `nib lsp`
automatically. For syntax highlighting, you can also install
[Nix by bbenoist](https://marketplace.visualstudio.com/items?itemName=bbenoist.Nix).

## Settings

If VS Code can't find `nib` on `PATH`, set `nib.server.path` to the
absolute path of the executable in your user settings.

`nib.configuration` holds a `nib.toml`-style file path or inline
settings, and `nib.configurationPreference` decides whether they
override `nib.toml` files. See
[Editor settings](https://github.com/manic-systems/nib/blob/main/docs/configuration.md#editor-settings).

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
in `nib.toml`.
