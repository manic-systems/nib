{
  mkShell,
  package,
  fenixPackages,
  cargo-deny,
  tombi,
  cargo-nextest,
  nodejs,
  sqlite,
}:
mkShell {
  strictDeps = true;
  inputsFrom = [ package ];
  nativeBuildInputs = [
    fenixPackages.latest.rustfmt
    fenixPackages.stable.clippy
    fenixPackages.stable.rust-analyzer
    cargo-deny
    cargo-nextest
    nodejs
    sqlite
    tombi
  ];

  env.RUST_SRC_PATH = "${fenixPackages.stable.rust-src}/lib/rustlib/src/rust/library";
}
