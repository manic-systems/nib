Use an SRI hash such as `sha256-…` so the algorithm is explicit.
Nixpkgs fetchers use `hash`. Keep `sha256` for `builtins.fetchurl` and
`builtins.fetchTarball`. Use `cargoHash` and `vendorHash` for Rust and
Go dependencies respectively.
