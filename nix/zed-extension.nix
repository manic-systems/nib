{
  lib,
  rustPlatform,
  stdenv,
  toolchain,
}:
stdenv.mkDerivation {
  pname = "nib-zed";
  version = (lib.importTOML ../editors/zed/Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ../editors/zed;
    fileset = lib.fileset.unions [
      ../editors/zed/src
      ../editors/zed/Cargo.toml
      ../editors/zed/Cargo.lock
      ../editors/zed/extension.toml
    ];
  };

  strictDeps = true;
  dontStrip = true;
  nativeBuildInputs = [
    toolchain
    rustPlatform.cargoSetupHook
  ];
  cargoDeps = rustPlatform.importCargoLock { lockFile = ../editors/zed/Cargo.lock; };

  buildPhase = ''
    runHook preBuild
    cargo build --frozen --release --target wasm32-wasip2 -j "$NIX_BUILD_CORES"
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    mkdir -p "$out"
    cp extension.toml "$out/"
    cp target/wasm32-wasip2/release/nib_zed.wasm "$out/extension.wasm"
    runHook postInstall
  '';
}
