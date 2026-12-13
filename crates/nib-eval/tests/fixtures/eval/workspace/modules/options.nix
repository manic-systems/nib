{ config, lib, ... }:
let
  inherit (lib) mkOption types;
in
{
  options.fixture = {
    greeting = mkOption {
      type = types.str;
      default = "hello";
      example = "hi";
      description = "What to say.";
    };
    count = mkOption {
      type = types.int;
      default = 1;
      description = "How often.";
    };
    mode = mkOption {
      type = types.enum [
        "quiet"
        "loud"
      ];
      default = "quiet";
      description = "How.";
    };
    # A default that fails in a way `tryEval` cannot catch, as defaults
    # referring to other options sometimes do.
    fragile = mkOption {
      type = types.str;
      default = config.fixture.doesNotExist;
      description = "Fails to render.";
    };
    secret = mkOption {
      type = types.str;
      readOnly = true;
      internal = true;
      default = "s";
      description = "Not for users.";
    };
    users = mkOption {
      default = { };
      description = "Users.";
      type = types.attrsOf (
        types.submodule {
          options = {
            shell = mkOption {
              type = types.str;
              default = "sh";
              description = "The shell.";
            };
            groups = mkOption {
              type = types.listOf types.str;
              default = [ ];
              description = "The groups.";
            };
          };
        }
      );
    };
  };

  config = {
    assertions = [
      {
        assertion = config.fixture.count < 3;
        message = "fixture.count must be below 3";
      }
    ];
    warnings = lib.optional (config.fixture.mode == "loud") "fixture.mode is loud";
  };
}
