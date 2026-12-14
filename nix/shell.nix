{
  mkShell,
  cargo,
  cargo-deny,
  cargo-nextest,
  clippy,
  nodejs,
  rust-analyzer,
  rustPlatform,
  rustc,
  rustfmt,
  sqlite,
  tombi,
}:
mkShell {
  strictDeps = true;
  nativeBuildInputs = [
    cargo
    cargo-deny
    cargo-nextest
    clippy
    nodejs
    rust-analyzer
    rustc
    (rustfmt.override { asNightly = true; })
    sqlite
    tombi
  ];

  env.RUST_SRC_PATH = "${rustPlatform.rustLibSrc}";
}
