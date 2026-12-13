{
  description = "A configuration of a stand-in module system, needing no nixpkgs";

  outputs =
    { self }:
    {
      nixosConfigurations.machine = import ./system.nix {
        modules = [ ./configuration.nix ];
      };
    };
}
