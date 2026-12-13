{
  description = "nib-eval's evaluation fixture";

  # The test writes `flake.lock` from `flake.lock.in`, pointing `nixpkgs` at
  # the checkout in `NIB_TEST_NIXPKGS`.
  inputs.nixpkgs.url = "path:/nixpkgs";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      # The real module system without NixOS, so evaluating the whole
      # configuration takes seconds.
      mkSystem =
        modules:
        lib.evalModules {
          modules = [ ./modules/base.nix ] ++ modules;
          specialArgs = { inherit nixpkgs; };
        };
    in
    {
      overlays.default = import ./overlay.nix;
      nixosConfigurations = {
        machine = mkSystem [ ./hosts/machine.nix ];
        broken = mkSystem [ ./hosts/broken.nix ];
      };
      homeConfigurations."user@machine" = mkSystem [ ];
    };
}
