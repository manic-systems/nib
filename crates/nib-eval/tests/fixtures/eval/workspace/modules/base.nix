{
  config,
  lib,
  nixpkgs,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
in
{
  imports = [
    "${nixpkgs}/lib/modules/generic/assertions.nix"
    ./options.nix
    (lib.mkRenamedOptionModule [ "fixture" "oldGreeting" ] [ "fixture" "greeting" ])
    (lib.mkRemovedOptionModule [ "fixture" "gone" ] "Set fixture.greeting instead.")
  ];

  options.system.build.toplevel = mkOption {
    type = types.package;
    description = "The system.";
  };

  config = {
    _module.args.pkgs = import nixpkgs {
      system = "x86_64-linux";
      overlays = [ (import ../overlay.nix) ];
    };
    system.build.toplevel = pkgs.writeText "toplevel" config.fixture.greeting;
  };
}
