# Configuration

`nib check` and `nib lsp` read each project's settings from several places:

- `.nib.toml` XOR `.nib/config.toml`: general-purpose configuration for a
  project.

- `.nib/context.nix`: Funky stuff, see [`context.nix`](#custom-completions).

```toml
[lint]
select = ["style", "shellcheck"]
ignore = ["unused-with"]

[[lint.overrides]]
paths = ["generated/**"]
ignore = ["all"]

[eval]
configurations = ["nixosConfigurations.laptop"]
```

## File order

nib reads these files in order, settings in later files overriding those in
earlier ones.

1. `nib/nib.toml` under each `XDG_CONFIG_DIRS` entry, last to first
   (default `/etc/xdg`).
2. `$XDG_CONFIG_HOME/nib/nib.toml` (default `~/.config/nib/nib.toml`).
3. The project's `.nib.toml` or `.nib/config.toml`.

Use `NIB_USER_CONFIG=/path/to/file` to replace both XDG locations, or
`NIB_USER_CONFIG=""` to skip them. On the command line, `--config FILE`
replaces the project file and `--only` skips all files, including their
`[eval]` settings and [`context.nix`](#custom-completions).

Since we must treat the project-specific file as untrusted, we _must not_
choose/change what nib runs in there. The `[format] command`, `[eval] binary`
and `[eval] import-from-derivation` are therefore errors there and only work in
the other files and editor settings.

In the editor, [editor settings](#editor-settings) apply on top of these
files by default.

## Schema

[`nib.schema.json`](/nib.schema.json) describes `.nib.toml`,
`.nib/config.toml` and `nib.toml`. To get
completion and validation in a TOML language server such as Taplo or
Tombi, begin the file with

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
| `configurationPreference` | `"editorFirst"` | How `configuration` combines with the files above.          |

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

| Key                      | Default                      | Effect                                                  |
| ------------------------ | ---------------------------- | ------------------------------------------------------- |
| `binary`                 | `"nix"`                      | Executable name or path.                                |
| `configurations`         | Automatic in flakes          | Flake outputs, or files or Nix expressions elsewhere.   |
| `timeout-seconds`        | 30, or 120 for heavy queries | Limit each evaluation.                                  |
| `max-memory-mb`          | 2048                         | Memory limit per evaluation in MiB.                     |
| `import-from-derivation` | `false`                      | Allow builds during evaluation to import their outputs. |
| `pipe-operators`         | Ask the binary               | Accept experimental pipe operators.                     |

`NIB_EVAL=0` disables Nix queries. You can still complete builtins without Nix.
Set `pipe-operators` to override automatic detection of `|>` and `<|`.

### Choosing configurations

To choose flake outputs, list their full names
(`homeConfigurations.alice@laptop`) or short names (`alice@laptop`) in
`configurations`.
To the weirdos who don't use flakes: you can also list files or Nix expressions.
I'm too lazy to properly document this and if you hate flakes enough to bear
with the shitty nix2 cli, you're probably smart enough to figure this out yourself.
<!--TODO: document properly-->

```toml
[eval]
configurations = ["laptop", "server", "alice@laptop"]
```

nib then evaluates all of them in order and checks a module against
each configuration that imports it. When their values of an option differ,
hovering it shows each.

Without an explicit choice, nib prefers a host (i.e. NixOS configuration) match,
including `user@host` or `user` for Home Manager. It falls back to the first
configuration in `nixosConfigurations`, `darwinConfigurations`, `homeConfigurations`,
then `finixConfigurations`. In a Nixpkgs checkout it evaluates the base NixOS
module system directly (`nixos/lib/eval-config.nix` with no user modules).

nib also evaluates the module systems inside a configuration, such as each
user of the Home Manager or hjem module for NixOS. Their modules are checked
against their own options, whether imported or written in place.

For a flake that uses flake-parts' `mkFlake`, nib also evaluates the flake's
own modules automatically, in addition to `configurations`, with `perSystem`
for the current system (or the first of `systems` without it). If a flake
calls `evalFlakeModule` directly instead of `mkFlake`, set `debug = true` in
its module to expose the extra information nib needs to display proper completions.

### Custom completions

Let's assume you have some file that starts with `{ lib, stdenv, ... }:`.
Nothing in it says what `lib` and `stdenv` are; that depends on who calls said
file. For modules your configurations import, nib already knows this
automatigally. For other files, such as packages, helpers and unused modules,
you can give it more context in `.nib/context.nix` (wow, what convenient
naming!):

```nix
{ flake, ... }:
let
  laptop = flake.nixosConfigurations.laptop;
  inherit (laptop) pkgs;
in
{
  "packages" = pkgs;
  "modules" = laptop;
  "overlays/default.nix" = [ pkgs pkgs ];
}
```

The attributes in the attribute set this returns must always either be a file or
directory relative to the project root.

The values then always say where its arguments come from:

<!--TODO: expand this more-->

- A set: `{ lib, stdenv, ... }:` gets `pkgs.lib` and `pkgs.stdenv`.
- A configuration: the files are modules of it, so nib knows its options.
- A list: one value per parameter, in order, for functions like
  `final: prev:`.

> [!NOTE]
> nib does _not_ call your files. It only looks at these values to complete names,
> show types and jump to definitions.

`flake` is your flake's outputs and `root` is the project directory. Either
defaults to `null` if missing.

If a function takes plain values, such as a number or a list of strings,
_please_ don't invent an example value. Write a
[type comment](#type-annotations-rfc-145), nib can handle those too!

#### On the order of custom completions

nib uses the first that applies:

1. An entry for that exact file.
2. The configurations that import the file.
3. An entry for the closest above around it, unless the file has its own
   [type comment](#type-annotations-rfc-145).
4. The first [chosen configuration](#choosing-configurations).

I.e. `"modules" = laptop;` only affects modules that no configuration imports.

#### Entries for all your projects

Put them in `~/.config/nib/context.nix`, with paths such as `"~/repos/nixpkgs"`.
Project entries win over these for the same path. See [File order](#file-order).

If an entry fails to evaluate, nib reports it in `context.nix` and still uses
the others.

### Type annotations (RFC 145)

Use an [RFC 145](https://github.com/NixOS/rfcs/blob/master/rfcs/0145-doc-strings.md)
type comment when a function takes plain values, or to document it for readers:

````nix
/**
  # Type

  ```
  greet :: { name :: String; } -> String
  ```
*/
{ name }: "Hello ${name}"
````

### Missing inputs

nib looks in `flake.lock`, tack pins, then `NIX_PATH`. If a locked input
is missing from the store, choose **Fetch inputs** in the editor.
For a `flake:` lookup, check your user or system registry.

## Inlay hints

| Key                       | Default | Effect                                                       |
| ------------------------- | ------- | ------------------------------------------------------------ |
| `package-versions`        | `true`  | Show each package's evaluated version after its name.        |
| `binding-names`           | `true`  | Show the name of a multi-line binding after its closing `;`. |
| `binding-names-min-lines` | `25`    | The number of lines a binding must span to show its name.    |
| `parameter-names`         | `true`  | Show parameter names before the arguments of curried calls.  |

Set these under `[hints]`. Package versions need evaluation enabled.
