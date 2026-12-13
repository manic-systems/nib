Check the spelling of the output and update callers when renaming it.
For per-system outputs, move the default under the system name.

| Old | New |
| --- | --- |
| `devShell.<system>` | `devShells.<system>.default` |
| `defaultPackage.<system>` | `packages.<system>.default` |
| `defaultApp.<system>` | `apps.<system>.default` |
| `defaultBundler.<system>` | `bundlers.<system>.default` |
| `overlay` | `overlays.default` |
| `nixosModule` | `nixosModules.default` |
| `defaultTemplate` | `templates.default` |

Inside `eachDefaultSystem`, omit the system name, as in `devShells.default`.
