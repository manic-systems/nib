# Turns a configuration into the target every query is written against:
# the result of `evalModules`, as `nixosSystem`, `darwinSystem`,
# `homeManagerConfiguration`, `finixSystem` or `evalModules` itself return
# it, with `pkgs` found wherever the builder put it.
configuration: {
  inherit (configuration) options config;
  pkgs =
    configuration.pkgs or configuration._module.args.pkgs or configuration.config._module.args.pkgs
      or null;
  # The module system's own options, `args` and `specialArgs` among them,
  # which `config` leaves out.
  module = configuration._module or null;
  # Some builders omit the module import graph.
  graph = configuration.graph or null;
  # What a rebuild evaluates first: NixOS, nix-darwin and finix (through its
  # `nixos-compat` module) build `system.build.toplevel`, home-manager
  # `home.activationPackage`.
  toplevel =
    configuration.config.system.build.toplevel or configuration.config.home.activationPackage
      or configuration.activationPackage or null;
}
