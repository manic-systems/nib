# Evaluate the public arguments of an empty module in each context. Never
# force their values. Per-system modules shadow the outer names with throws.
{ nixpkgs, flakeParts }:
let
  lib = import (nixpkgs + "/lib");

  names = set: builtins.filter (n: !lib.hasPrefix "_" n) (builtins.attrNames set);
  capture = args: { _module.args.nibCapture = names args; };
  exposed = args: lib.unique (args.nibCapture ++ names (removeAttrs args [ "nibCapture" ]));

  base = exposed (lib.evalModules { modules = [ capture ]; })._module.args;

  inputs = {
    self = {
      inputs = { };
      outPath = flakeParts;
    };
    nixpkgs-lib = { inherit lib; };
  };

  parts = ((import (flakeParts + "/flake.nix")).outputs inputs).lib;
  result = parts.evalFlakeModule { inherit inputs; } {
    imports = [ capture ];
    systems = [ ];
    perSystem = capture;
  };
  outer = exposed result._module.args;
in
{
  module = base;
  flake = lib.subtractLists base outer;
  system = lib.subtractLists outer (
    exposed (result.config.perSystem builtins.currentSystem).debug._module.args
  );
}
