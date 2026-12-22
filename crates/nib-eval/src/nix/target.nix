# Normalises a configuration into the target every query is written against.
let
  of =
    given:
    let
      class = given.class or null;
      classes = (given.classes or [ ]) ++ (if class == null then [ ] else [ class ]);
      config = given.config or { };
      children = given.children or [ ];
    in
    {
      options = given.options or { };
      inherit config;
      pkgs =
        given.pkgs or given._module.args.pkgs or config._module.args.pkgs
          or given._module.specialArgs.pkgs or config._module.specialArgs.pkgs or null;
      module = given._module or null;
      graph = given.graph or null;
      inherit class;
      toplevel =
        config.system.build.toplevel or config.home.activationPackage
          or given.activationPackage or null;
      checked = given.checked or true;
      parentArgs = given.parentArgs or [ ];
      inherit children classes;
    };
in
{
  inherit of;
}
