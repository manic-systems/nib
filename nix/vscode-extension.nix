{
  buildNpmPackage,
  lib,
  fetchNpmDeps,
  importNpmLock,
}:

buildNpmPackage (finalAttrs: {
  name = "${finalAttrs.pname}-${finalAttrs.version}.vsix";
  pname = "nib-vscode";
  version = (lib.importJSON ../editors/vscode/package.json).version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../LICENSE
      ../editors/vscode/src
      ../editors/vscode/.vscodeignore
      ../editors/vscode/package-lock.json
      ../editors/vscode/package.json
      ../editors/vscode/tsconfig.json
    ];
  };

  sourceRoot = "${finalAttrs.src.name}/editors/vscode";

  npmDeps = importNpmLock { npmRoot = ../editors/vscode; };

  inherit (importNpmLock) npmConfigHook;

  __structuredAttrs = true;
  strictDeps = true;

  npmBuildScript = "package";

  installPhase = ''
    runHook preInstall
    cp ./nib-vscode-$version.vsix $out
    runHook postInstall
  '';
})
