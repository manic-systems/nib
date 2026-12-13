{
  mkShell,
  package,
  toolchain,
  rustfmt,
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
    rustfmt
    toolchain
    cargo-deny
    taplo
    cargo-nextest
    nodejs
    sqlite
  ];

  env.RUST_SRC_PATH = "${toolchain}/lib/rustlib/src/rust/library";
}
