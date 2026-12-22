# Stands in for `lib.evalModules` with everything nib's queries read,
# needing no nixpkgs checkout.
{
  modules,
  broken ? false,
  failedAssertions ? [
    {
      assertion = false;
      message = "services.web.port must be below 100";
    }
  ],
}:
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
  simpleType = name: description: { inherit name description; };
  package = name: version: {
    type = "derivation";
    name = "${name}-${version}";
    inherit version;
    meta = {
      description = "The ${name} package.";
      position = "${toString ./system.nix}:1";
    };
  };
  aliases = import ./pkgs/top-level/aliases.nix { } pkgs pkgs;
  pkgs = aliases // {
    path = ./.;
    lib = { };
    hello = package "hello" "1.0";
    curl = package "curl" "8.0";
    overriddenAlias = package "overridden" "1.0";
    removedPkg = throw "removedPkg has been removed";
  };
  brokenValue = (import ./broken.nix { config.services.web = { }; }).services.web.port;
  removedMessage = "The option definition `services.web.gone' in `${toString ./configuration.nix}' no longer has any effect; please remove it.\nSet services.web.port instead.";
in
{
  _type = "configuration";
  options = {
    services.web = {
      enable = option [ "services" "web" "enable" ] {
        type = simpleType "bool" "boolean";
        description = "Whether to serve.";
        default = false;
      };
      port = option [ "services" "web" "port" ] {
        type = simpleType "int" "signed integer";
        description = "The port.";
        default = 80;
        example = 8080;
        definitionsWithLocations =
          if broken then
            brokenValue
          else
            [
              {
                file = toString ./configuration.nix;
                value = 80;
              }
            ];
      };
      packages = option [ "services" "web" "packages" ] {
        type = {
          name = "listOf";
          description = "list of package";
          nestedTypes.elemType = simpleType "package" "package";
        };
        description = "What to serve.";
        default = [ ];
      };
      mode = option [ "services" "web" "mode" ] {
        type = {
          name = "enum";
          description = "one of \"quiet\", \"loud\"";
          functor = {
            name = "enum";
            payload.values = [
              "quiet"
              "loud"
            ];
          };
        };
        description = "How.";
        default = "quiet";
      };
      # A default that fails in a way `tryEval` cannot catch.
      fragile = option [ "services" "web" "fragile" ] {
        type = simpleType "str" "string";
        description = "Fails to render.";
        default = { }.missing;
        example = "sturdy";
      };
      secret = option [ "services" "web" "secret" ] {
        type = simpleType "str" "string";
        description = "Not for users.";
        internal = true;
        readOnly = true;
        default = "s";
      };
      users = option [ "services" "web" "users" ] {
        type = {
          name = "attrsOf";
          description = "attribute set of (submodule)";
          nestedTypes.elemType = simpleType "submodule" "submodule";
          getSubOptions = prefix: {
            shell =
              option
                (
                  prefix
                  ++ [
                    "<name>"
                    "shell"
                  ]
                )
                {
                  type = simpleType "str" "string";
                  description = "The shell.";
                  default = "sh";
                };
            groups =
              option
                (
                  prefix
                  ++ [
                    "<name>"
                    "groups"
                  ]
                )
                {
                  type = {
                    name = "listOf";
                    description = "list of string";
                    nestedTypes.elemType = simpleType "str" "string";
                  };
                  description = "The groups.";
                  default = [ ];
                };
            _module.args =
              option
                (
                  prefix
                  ++ [
                    "<name>"
                    "_module"
                    "args"
                  ]
                )
                {
                  type = simpleType "attrsOf" "attrs";
                  description = "Internal module args.";
                };
          };
        };
        description = "Users.";
        default = { };
      };
      oldPort = option [ "services" "web" "oldPort" ] {
        type = simpleType "int" "signed integer";
        description = "Alias of {option}`services.web.port`.";
      };
      gone = option [ "services" "web" "gone" ] {
        type = simpleType "str" "string";
        description = "Removed option.";
      };
    };
    assertions = option [ "assertions" ] {
      type = simpleType "listOf" "list of assertion";
      description = "Assertions.";
      default = [ ];
      definitionsWithLocations = [
        {
          file = toString ./system.nix;
          value = failedAssertions;
        }
      ];
    };
    warnings = option [ "warnings" ] {
      type = simpleType "listOf" "list of string";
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
      port = if broken then brokenValue else 80;
      packages = [ ];
      users.alice = {
        shell = "sh";
        groups = [ "wheel" ];
      };
    };
    assertions = failedAssertions ++ [
      {
        assertion = true;
        message = removedMessage;
      }
    ];
    warnings = [ "the stand-in module system warns" ];
    system.build.toplevel =
      if broken then
        brokenValue
      else
        derivation {
          name = "toplevel";
          system = builtins.currentSystem;
          builder = "/bin/sh";
        };
  };
  graph = map (file: {
    key = toString file;
    file = toString file;
    disabled = false;
    imports = [ ];
  }) modules;
  inherit pkgs;
}
