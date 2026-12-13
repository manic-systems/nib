{
  mkShell,
  package,
  fenixPackages,
  cargo-deny,
  taplo,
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
    taplo
    cargo-nextest
    nodejs
    sqlite
  ];

  env.RUST_SRC_PATH = "${fenixPackages.stable.rust-src}/lib/rustlib/src/rust/library";
}
