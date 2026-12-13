# Stands in for what `lib.evalModules` returns, with just what nib's
# queries read: options with their types and declarations, the module
# graph, the definitions of `warnings` and a package set. The modules are
# listed, not evaluated.
{ modules }:
let
  option =
    loc: attrs:
    attrs
    // {
      _type = "option";
      inherit loc;
      declarationPositions = [
        {
          file = toString ./system.nix;
          line = 1;
          column = 1;
        }
      ];
    };
  type = name: description: { inherit name description; };
  package = name: version: {
    type = "derivation";
    name = "${name}-${version}";
    inherit version;
    meta.description = "The ${name} package.";
  };
in
{
  options = {
    services.web = {
      enable = option [ "services" "web" "enable" ] {
        type = type "bool" "boolean";
        description = "Whether to serve.";
        default = false;
      };
      port = option [ "services" "web" "port" ] {
        type = type "int" "signed integer";
        description = "The port.";
        default = 80;
      };
      packages = option [ "services" "web" "packages" ] {
        type = type "listOf" "list of package";
        description = "What to serve.";
        default = [ ];
      };
    };
    warnings = option [ "warnings" ] {
      type = type "listOf" "list of string";
      description = "Warnings.";
      default = [ ];
      definitionsWithLocations = [
        {
          file = toString ./configuration.nix;
          value = [ "the stand-in module system warns" ];
        }
      ];
    };
  };
  config = {
    services.web = {
      enable = true;
      port = 80;
      packages = [ ];
    };
    warnings = [ "the stand-in module system warns" ];
  };
  graph = map (file: {
    key = toString file;
    file = toString file;
    disabled = false;
    imports = [ ];
  }) modules;
  pkgs = {
    hello = package "hello" "1.0";
    curl = package "curl" "8.0";
  };
}
