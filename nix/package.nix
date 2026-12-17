{
  lib,
  rustPlatform,
  shellcheck-minimal,
  withShellcheck ? true,
}:
rustPlatform.buildRustPackage {
  pname = "nib";
  version = (lib.importTOML ../Cargo.toml).workspace.package.version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../crates
      ../tests
      ../Cargo.toml
      ../Cargo.lock
    ];
  };

  cargoLock = {
    lockFile = ../Cargo.lock;
    outputHashes."nixon-0.1.0" = "sha256-DfgCeAyxBC4fWB5M1gdFj3z3c5i4BBOmxuSUn2xMEy4=";
  };
  cargoBuildFlags = [
    "-p"
    "nib"
  ];
  cargoTestFlags = [
    "-p"
    "nib"
  ];

  env = lib.optionalAttrs withShellcheck {
    NIB_SHELLCHECK_FALLBACK = "${shellcheck-minimal}/bin/shellcheck";
  };

  meta = {
    description = "A linter and language server for Nix.";
    license = lib.licenses.eupl12;
    mainProgram = "nib";
    maintainers = with lib.maintainers; [
      faukah
    ];
  };
}
