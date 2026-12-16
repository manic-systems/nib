{
  description = "Self-contained evaluation fixture";

  outputs =
    { self }:
    let
      mkSystem = import ./system.nix;
    in
    {
      nixosConfigurations = {
        machine = mkSystem { modules = [ ./configuration.nix ]; };
        unbuildable = mkSystem {
          modules = [ ./broken.nix ];
          broken = true;
          failedAssertions = [ ];
        };
      };
      homeConfigurations."user@machine" = mkSystem {
        modules = [ ];
        failedAssertions = [ ];
      };
    };
}
