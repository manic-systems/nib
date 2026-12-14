# Rules

```sh
nib rules
nib rules --format json
nib explain unused-binding
```

## Selecting rules

Use a rule name, a category (`syntax`, `correctness`, `dead-code`,
`style`, `deprecated`) or `all`. `nib rules` shows the defaults.

```sh
nib check --select style src/
nib check --ignore unused-with,unused-parameter
nib check --only correctness
```

`--select` and `--ignore` extend the [configured lists](configuration.md#linting).
nib applies `select`, then `ignore`, then each matching path override
in order. `--only` skips configuration files and both other flags.
Syntax checks always run.

## Nixpkgs packages

Check a package for ignored arguments, disabled tests and unreachable hooks.

```sh
nib check --only ineffective-builder-argument,overwritten-builder-argument,unreachable-setup-hook package.nix
```

For a broader review, add these checks to `nib.toml`.

```toml
[lint]
select = [
  "call-arguments", "ineffective-builder-argument", "overwritten-builder-argument",
  "unreachable-setup-hook", "misplaced-setup-hook", "missing-phase-hook",
  "phase-hook-order", "late-phase-switch", "gated-check-inputs",
  "invalid-wrapper-arguments", "source-mismatch", "shellcheck",
]
```

### ShellCheck

Enable `shellcheck` to check Bash in Nixpkgs build phases and hooks.

```sh
nib check --only shellcheck package.nix
```

The Nix package includes ShellCheck. For a Cargo build, put `shellcheck`
on `PATH` or set `NIB_SHELLCHECK` to its path.

Use `# shellcheck disable=SC2154` inside a phase to silence one check.
nib ignores `.shellcheckrc`. Variables set in earlier phases may appear
undefined.

## Suppressing diagnostics

Put a directive on the line where the diagnostic starts or directly above it.

```nix
enabled:
let
  # nib: ignore[unused-binding] kept for the next release
  version = "1.0";
in
enabled == true # nib: ignore[bool-comparison]
```

| Directive                  | Scope                           |
| -------------------------- | ------------------------------- |
| `# nib: ignore[a, b]`      | Named rules on one line         |
| `# nib: ignore`            | All rules on one line           |
| `# nib: ignore-file[a, b]` | Named rules throughout the file |
| `# nib: ignore-file`       | All rules throughout the file   |
| `# deadnix: skip`          | Dead code on the next line      |

Syntax errors cannot be suppressed.

## Fixes

```sh
nib check --fix
nib check --fix --unsafe-fixes src/default.nix
nib check --stdin --stdin-filename file.nix --fix < file.nix
```

`--fix` rewrites files in place and reports remaining diagnostics.
Safe fixes preserve the evaluated result. `--unsafe-fixes` permits
behaviour changes. The editor's `source.fixAll.nib` applies safe fixes only.

With `--stdin --fix`, stdout contains the fixed source and stderr the
diagnostics. `--stdin-filename` sets the path for reports and overrides.

## Evaluation

`nib check --eval` checks option and package names against the
[selected configuration](configuration.md#evaluation). Use `--select` to keep
the project's evaluation settings. The editor also reports failed
assertions, errors and warnings on save.

## Output

Without paths, `nib check` scans the current directory. Directory scans
honour `.gitignore` and include only `.nix` files.

| `--format` | Output                                                                          |
| ---------- | ------------------------------------------------------------------------------- |
| `human`    | Source excerpts on stdout, summary on stderr. Set `NO_COLOR` to disable colour. |
| `json`     | One array of diagnostics, ranges and fixes.                                     |
| `errfmt`   | One `path:line:col: severity: message [rule]` per line.                         |
| `github`   | GitHub Actions annotations for the affected lines.                              |

The default is `human`. The exit code reflects what remains after fixes.

| Code | Meaning                                                 |
| ---- | ------------------------------------------------------- |
| 0    | Clean or hints only                                     |
| 1    | Warnings or errors                                      |
| 2    | Invalid arguments, configuration or file access failure |
