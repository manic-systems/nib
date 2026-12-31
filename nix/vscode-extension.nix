{
  lib,
  stdenvNoCC,
  fetchNpmDeps,
  nodejs,
  npmHooks,
}:

stdenvNoCC.mkDerivation (finalAttrs: {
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

  npmDeps = fetchNpmDeps {
    name = "${finalAttrs.pname}-npm-deps";
    inherit (finalAttrs) src sourceRoot;
    hash = "sha256-21sua+dEk6nVkzagOdjPsyM2rh1atZja23OLJVUHyl4=";
  };

  __structuredAttrs = true;
  strictDeps = true;

  nativeBuildInputs = [
    nodejs
    npmHooks.npmConfigHook
  ];

  buildPhase = ''
    runHook preBuild
    npm run package
    runHook postBuild
  '';

  installPhase = ''
    runHook preInstall
    cp ./nib-vscode-$version.vsix $out
    runHook postInstall
  '';
})
