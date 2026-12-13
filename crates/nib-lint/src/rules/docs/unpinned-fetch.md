Pin the source so it can't change between evaluations. A branch or
tag can move. Use the attribute set form and supply the appropriate pin.

| Builtin | Pin |
| --- | --- |
| `fetchTarball`, `fetchurl` | `sha256` |
| `fetchGit`, `fetchMercurial` | Full commit in `rev` |
| `fetchTree` | `rev` or `narHash` |
