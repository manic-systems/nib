{
  description = "Nix language server and linter";

  inputs = {
    nixpkgs.url = "https://channels.nixos.org/nixos-unstable/nixexprs.tar.zst";
    fenix = {
      url = "github:nix-community/fenix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      fenix,
      ...
    }:
    let
      forEachSystem = nixpkgs.lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    {
      packages = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          rust = fenix.packages.${system};
        in
        {
          default = pkgs.callPackage ./nix/package.nix { };
          zed-extension = pkgs.callPackage ./nix/zed-extension.nix {
            toolchain = rust.combine [
              rust.stable.cargo
              rust.stable.rustc
              rust.targets.wasm32-wasip2.stable.rust-std
            ];
          };
        }
      );

      checks = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          evalCheck =
            nixPkg:
            self.packages.${system}.default.overrideAttrs (prev: {
              pname = "nib-eval-check-${nixPkg.pname}";
              nativeCheckInputs = (prev.nativeCheckInputs or [ ]) ++ [ nixPkg ];
              dontBuild = true;
              cargoTestFlags = [
                "-p"
                "nib-eval"
                "--test"
                "nix"
              ];
              checkFlags = [ "--include-ignored" ];
              installPhase = "touch $out";
            });
        in
        self.packages.${system}
        // {
          eval-nix = evalCheck pkgs.nixVersions.latest;
          eval-lix = evalCheck pkgs.lix;
        }
      );

      devShells = forEachSystem (system: {
        default = nixpkgs.legacyPackages.${system}.callPackage ./nix/shell.nix { };
      });

      formatter = forEachSystem (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
