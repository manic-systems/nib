{
  description = "Nix language server and linter";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.zst";
    crane.url = "github:ipetkov/crane";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      crane,
      fenix,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forEachSystem = nixpkgs.lib.genAttrs systems;
      perSystem = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          fenixPackages = fenix.packages.${system};
          toolchain = fenixPackages.stable.withComponents [
            "cargo"
            "clippy"
            "rust-src"
            "rustc"
            "rust-analyzer"
          ];
          inherit (fenixPackages.latest) rustfmt;
          craneLib = ((crane.mkLib pkgs).overrideToolchain toolchain).overrideScope (
            _: _: {
              inherit rustfmt;
            }
          );
        in
        {
          inherit pkgs craneLib;
          inherit toolchain rustfmt;
          package = pkgs.callPackage ./nix/package.nix { inherit craneLib; };
        }
      );
    in
    {
      packages = forEachSystem (
        system:
        let
          inherit (perSystem.${system}) pkgs package;
          fenixPackages = fenix.packages.${system};
          wasmToolchain = fenixPackages.combine [
            fenixPackages.stable.cargo
            fenixPackages.stable.rustc
            fenixPackages.targets.wasm32-wasip2.stable.rust-std
          ];
        in
        {
          default = package;
          zed-extension = pkgs.callPackage ./nix/zed-extension.nix {
            craneLib = (crane.mkLib pkgs).overrideToolchain wasmToolchain;
          };
        }
      );

      checks = forEachSystem (
        system:
        let
          inherit (perSystem.${system}) pkgs package craneLib;
          commonArgs = {
            inherit (package) src;
            strictDeps = true;
          };

          evalTests =
            nixPackage:
            craneLib.cargoTest (
              commonArgs
              // {
                inherit (package) cargoArtifacts;
                cargoExtraArgs = "--locked --workspace";
                nativeBuildInputs = [ nixPackage ];
                env.NIB_TEST_EVAL = "1";
                preCheck = ''
                  export HOME="$TMPDIR/home"
                  mkdir -p "$HOME"
                  export NIX_CONFIG="
                    store = $TMPDIR/nix-root
                    experimental-features = nix-command flakes
                  "
                '';
              }
            );
        in
        {
          inherit package;
          test = craneLib.cargoTest (
            commonArgs
            // {
              inherit (package) cargoArtifacts;
              cargoExtraArgs = "--locked --workspace";
            }
          );
          eval-cppnix = evalTests pkgs.nixVersions.latest;
          eval-lix = evalTests pkgs.lix;
          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit (package) cargoArtifacts;
              cargoClippyExtraArgs = "--all-targets --all-features -- --deny warnings";
            }
          );
          rustfmt = craneLib.cargoFmt { inherit (package) src; };
          taplo = craneLib.taploFmt { inherit (package) src; };
          # Advisory fetching requires network access; use `cargo deny check` in the shell.
          deny = craneLib.cargoDeny (
            commonArgs
            // {
              cargoDenyChecks = "bans licenses sources";
            }
          );
        }
      );

      devShells = forEachSystem (system: {
        default = perSystem.${system}.pkgs.callPackage ./nix/shell.nix {
          inherit (perSystem.${system}) package toolchain rustfmt;
        };
      });

      formatter = forEachSystem (system: perSystem.${system}.pkgs.nixfmt);
    };
}
