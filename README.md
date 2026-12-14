<div align="center">
  <img src="logo.svg" width="144" height="144" alt="Six blue pen nibs forming a snowflake">
  <h1>nib</h1>
  <p>A linter and language server for Nix.</p>
  <a href="docs/rules.md">Rules</a> |
  <a href="docs/configuration.md">Configuration</a>
  <a href="docs/editors.md">Editors</a>
</div>

> [!WARNING]
> nib is in very early development. Expect breaking changes, false
> positives, and rough edges.

## Try it


Run nib on any Nix file or directory:

```sh
nix run github:manic-systems/nib -- check .
```

Replace `flake.nix` with any Nix file or directory. Add `--fix` to apply
safe fixes in place.

## Install

### Flakes

Add nib to your `flake.nix`.

```nix
inputs.nib.url = "github:manic-systems/nib";
```

If your modules don't already receive `inputs`, bind them with
`outputs = inputs@{ ... }: ...` and pass `specialArgs = { inherit inputs; };`
to `nixosSystem`.

### tack

Run this in your [tack](https://github.com/manic-systems/tack) project.

```sh
tack add nib github:manic-systems/nib
```

Pass `specialArgs.inputs = import ./.tack;` to `nixosSystem`.

### NixOS

With either setup, add nib to your system packages.

```nix
{ inputs, pkgs, ... }:
{
  environment.systemPackages = [ inputs.nib.packages.${pkgs.stdenv.hostPlatform.system}.default ];
}
```

## Editors

[Zed](docs/editors.md#zed) |
[VS Code](docs/editors.md#vs-code) |
[Helix](docs/editors.md#helix) |
[Neovim](docs/editors.md#neovim) |
[Emacs](docs/editors.md#emacs)

Use [`nib.toml`](docs/configuration.md) to choose which rules run in
your editor and on the command line.

## License

[European Union Public Licence 1.2](./LICENSE)

## Credits

I drew heavily on [statix](https://github.com/oppiliappan/statix),
[deadnix](https://github.com/astro/deadnix), [nil](https://github.com/oxalica/nil)
and [nixd](https://github.com/nix-community/nixd). Many thanks to their authors.
