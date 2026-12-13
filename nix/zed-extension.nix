# The Zed extension in editors/zed, built the way Zed builds it: a
# `wasm32-wasip2` component next to its manifest. Link the output to
# `~/.local/share/zed/extensions/installed/nib` to install it.
{
  lib,
  craneLib,
}:
let
  fs = lib.fileset;
  root = ../editors/zed;
  src = fs.toSource {
    inherit root;
    fileset = fs.unions [
      ../editors/zed/src
      ../editors/zed/Cargo.toml
      ../editors/zed/Cargo.lock
      ../editors/zed/extension.toml
    ];
  };
  commonArgs = {
    inherit src;
    strictDeps = true;
    pname = "nib-zed";
    version = "0.1.0";
    CARGO_BUILD_TARGET = "wasm32-wasip2";
    doCheck = false;
  };
in
craneLib.buildPackage (
  commonArgs
  // {
    cargoArtifacts = craneLib.buildDepsOnly commonArgs;
    installPhaseCommand = ''
      mkdir -p $out
      cp extension.toml $out/
      cp target/wasm32-wasip2/release/nib_zed.wasm $out/extension.wasm
    '';
  }
)
