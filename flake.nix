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
          xtask = self.packages.${system}.default.overrideAttrs {
            pname = "nib-xtask";
            src = nixpkgs.lib.fileset.toSource {
              root = ./.;
              fileset = nixpkgs.lib.fileset.unions [
                ./crates
                ./Cargo.toml
                ./Cargo.lock
              ];
            };
            cargoBuildFlags = [
              "-p"
              "nib-xtask"
            ];
            doCheck = false;
          };
          schemaSrc = nixpkgs.lib.fileset.toSource {
            root = ./.;
            fileset = ./nib.schema.json;
          };
        in
        self.packages.${system}
        // {
          # Fails when `cargo xtask schema` would change a generated file.
          schema = pkgs.runCommand "nib-schema-check" { } ''
            ${xtask}/bin/nib-xtask schema --check --root ${schemaSrc}
            touch $out
          '';
        }
      );

      devShells = forEachSystem (system: {
        default = nixpkgs.legacyPackages.${system}.callPackage ./nix/shell.nix { };
      });

      formatter = forEachSystem (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
