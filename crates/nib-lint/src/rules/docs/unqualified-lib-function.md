Use the full Nixpkgs library path to show where the function is
defined. For example, `lib.mapAttrs` is an alias for `lib.attrsets.mapAttrs`.
For inherited names, qualify the source once, as in
`inherit (lib.sources) cleanSource;`.
