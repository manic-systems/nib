# Configuration

`nib check` and `nib lsp` read a project's settings from `.nib.toml`.

```toml
[lint]
select = ["style", "shellcheck"]
ignore = ["unused-with"]

[[lint.overrides]]
paths = ["generated/**"]
ignore = ["all"]

[eval]
configuration = "nixosConfigurations.laptop"
```

## File order

nib reads these files in order. Later files override earlier settings.

1. `nib/nib.toml` under each `XDG_CONFIG_DIRS` entry, last to first
   (default `/etc/xdg`).
2. `$XDG_CONFIG_HOME/nib/nib.toml` (default `~/.config/nib/nib.toml`).
3. The project's `.nib.toml`. The project is the nearest directory with a
   `.nib.toml`, searching upwards from the current directory in the CLI or
   from the document or workspace folder in the editor. Nothing above it is
   read. The editor reloads the file when it changes.

Use `NIB_USER_CONFIG=/path/to/file` to replace both XDG locations, or
`NIB_USER_CONFIG=""` to skip them. On the command line, `--config FILE`
replaces the project file and `--only` skips all files, including their
`[eval]` settings.

The project file belongs to whoever wrote the repository, so it cannot
choose what nib runs. `[format] command`, `[eval] binary` and
`[eval] import-from-derivation` are errors there and only work in the
other files and editor settings.

In the editor, [editor settings](#editor-settings) apply on top of these
files by default.

## Schema

[`nib.schema.json`](/nib.schema.json) describes `.nib.toml` and `nib.toml`. To get
completion and validation in a TOML language server such as Taplo or
Tombi, start the file with

```toml
#:schema https://raw.githubusercontent.com/manic-systems/nib/main/nib.schema.json
```

## Editor settings

The language server reads editor settings sent as `initializationOptions`
or with `workspace/didChangeConfiguration`, either wrapped under `nib` or
at the top level.

| Key                       | Default         | Effect                                                      |
| ------------------------- | --------------- | ----------------------------------------------------------- |
| `configuration`           | None            | A `.nib.toml`-style file, or inline settings with its keys. |
| `configurationPreference` | `"editorFirst"` | How `configuration` combines with `.nib.toml` files.        |

`configurationPreference` takes one of

- `"editorFirst"`: `configuration` overrides the files.
- `"filesystemFirst"`: the files override `configuration`.
- `"editorOnly"`: ignore the files and use only `configuration`.

A path in `configuration` may start with `~/` to expand `$HOME`; relative
paths resolve against the workspace folder. Inline settings use the keys
of `.nib.toml`, so this matches the `[lint]` table shown earlier.

```json
{
  "nib": {
    "configuration": { "lint": { "ignore": ["unused-with"] } },
    "configurationPreference": "filesystemFirst"
  }
}
```

See [Editors](editors.md) for where each editor keeps these settings.

## Linting

Set these keys under `[lint]`.

| Key            | Default | Effect                                                       |
| -------------- | ------- | ------------------------------------------------------------ |
| `select`       | `[]`    | Enable rules or categories in addition to the defaults.      |
| `ignore`       | `[]`    | Disable rules or categories. Takes precedence over `select`. |
| `unsafe-fixes` | `false` | Allow `--fix` to change evaluation results.                  |

### `[[lint.overrides]]`

Each entry takes `paths`, `select` and `ignore`, all empty lists by
default. Paths are globs relative to the project root, even in user
config. Matching entries apply in order after `[lint]`.
See [Selecting rules](rules.md#selecting-rules).

## Formatting

nib looks for `nixfmt` on `PATH`, then `alejandra`. To choose a formatter,
set `command` under `[format]` to either name or an argument list such as
`["nixfmt", "--width=100"]`. A custom command must read from stdin and
write the formatted file to stdout within 10 seconds.

## Evaluation

nib supports Nixpkgs 26.11+ with Nix 2.35+ or Lix. Configure evaluation
under `[eval]`.

| Key                      | Default                      | Effect                                                     |
| ------------------------ | ---------------------------- | ---------------------------------------------------------- |
| `binary`                 | `"nix"`                      | Executable name or path.                                   |
| `configuration`          | Automatic in flakes          | Flake output, or a file or Nix expression outside a flake. |
| `timeout-seconds`        | 30, or 120 for heavy queries | Limit each evaluation.                                     |
| `max-memory-mb`          | 2048                         | Memory limit per evaluation in MiB.                        |
| `import-from-derivation` | `false`                      | Allow builds during evaluation to import their outputs.    |
| `pipe-operators`         | Ask the binary               | Accept experimental pipe operators.                        |

`NIB_EVAL=0` disables Nix queries. You can still complete builtins without Nix.
Set `pipe-operators` to override automatic detection of `|>` and `<|`.

### Choosing a configuration

To choose a flake output, set `configuration` to its full name
(`homeConfigurations.alice@laptop`) or short name (`alice@laptop`).
If the name doesn't match, nib skips configuration queries.
Outside a flake, specify a file or Nix expression.

Without an explicit choice, nib prefers a host match, including `user@host` or `user` for
Home Manager. It falls back to the first configuration in
`nixosConfigurations`, `darwinConfigurations`, `homeConfigurations`,
then `finixConfigurations`.

Each workspace folder supplies its own module membership and diagnostics.
All folders share option names, package names and types from the first
evaluated configuration.

### Missing inputs

nib looks in `flake.lock`, tack pins, then `NIX_PATH`. If a locked input
is missing from the store, choose **Fetch inputs** in the editor.
For a `flake:` lookup, check your user or system registry.

## Inlay hints

| Key                | Default | Effect                                                |
| ------------------ | ------- | ----------------------------------------------------- |
| `package-versions` | `true`  | Show each package's evaluated version after its name. |

Set these under `[hints]`. Package versions need evaluation enabled.
