{
  lib,
  craneLib,
  shellcheck-minimal,
}:
let
  fs = lib.fileset;
  root = ../.;
  src = fs.toSource {
    inherit root;
    fileset = fs.unions [
      ../.cargo/config.toml
      ../crates
      (fs.maybeMissing ../tests)
      ../Cargo.toml
      ../Cargo.lock
      ../.clippy.toml
      ../.rustfmt.toml
      ../.taplo.toml
      ../.deny.toml
    ];
  };
  commonArgs = {
    inherit src;
    strictDeps = true;
    pname = "nib";
    version = "0.1.0";
    cargoExtraArgs = "--package nib";
  };
  cargoArtifacts = craneLib.buildDepsOnly commonArgs;
in
craneLib.buildPackage (
  commonArgs
  // {
    inherit cargoArtifacts;
    NIB_SHELLCHECK_FALLBACK = "${shellcheck-minimal}/bin/shellcheck";
    passthru = { inherit cargoArtifacts; };
  }
)
