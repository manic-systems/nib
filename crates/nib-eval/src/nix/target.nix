# Normalises a configuration into the target every query is written against,
# selects configurations nested in it and describes flake-parts' own modules.
let
  unchecked = {
    _module.check = {
      _type = "override";
      priority = 50;
      content = false;
    };
  };
  # Whether a value is a module system's evaluated configuration.
  isConfiguration =
    value:
    builtins.isAttrs value
    && ((value._type or null) == "configuration" || (value ? options && value ? config));
  # Outer flake arguments that flake-parts replaces with throws inside
  # `perSystem`.
  outer = [
    "getSystem"
    "inputs"
    "moduleWithSystem"
    "self"
    "withSystem"
  ];
  conceal =
    module:
    let
      args = module.args or { };
      hidden = builtins.filter (
        name: builtins.elem name outer && !(builtins.tryEval args.${name}).success
      ) (builtins.attrNames args);
    in
    module // { args = builtins.removeAttrs args hidden; };
  of =
    given:
    let
      class = given.class or null;
      classes = (given.classes or [ ]) ++ (if class == null then [ ] else [ class ]);
      config = given.config or { };
      children = (given.children or [ ]) ++ (if class == "flake" then flakeParts given classes else [ ]);
    in
    {
      options = given.options or { };
      inherit config;
      pkgs =
        given.pkgs or given._module.args.pkgs or config._module.args.pkgs or given._module.specialArgs.pkgs
          or config._module.specialArgs.pkgs or null;
      module = given._module or null;
      graph = given.graph or null;
      inherit class;
      toplevel =
        config.system.build.toplevel or config.home.activationPackage or given.activationPackage or null;
      checked = given.checked or true;
      parentArgs = given.parentArgs or [ ];
      inherit children classes;
    };
  child =
    parent:
    { option, name, ... }:
    let
      candidates = parent.children or [ ];
      listed = builtins.filter (child: child.option == option && child.name == name) candidates;
    in
    if listed != [ ] then
      (builtins.head listed).value
    else
      let
        optionValue = builtins.foldl' (set: key: set.${key}) parent.options option;
        meta = optionValue.valueMeta;
        selected =
          if name == null then
            meta.configuration
          else if meta ? attrs && meta.attrs ? ${name} then
            meta.attrs.${name}.configuration
          else
            (builtins.elemAt meta.list (builtins.fromJSON name)).configuration;
        nested = selected.extendModules { modules = [ unchecked ]; };
      in
      of (
        nested
        // {
          parentArgs = [ "osConfig" ];
          inherit (parent) classes;
        }
      );
  flakeParts =
    given: classes:
    let
      hasParts = given.options ? perSystem && given.options ? allSystems;
      systems =
        let
          names = builtins.attrNames given.config.allSystems;
          tried = builtins.tryEval (builtins.deepSeq names names);
        in
        if tried.success then names else [ ];
      system =
        if builtins.elem (builtins.currentSystem or null) systems then
          builtins.currentSystem
        else
          builtins.elemAt systems 0;
      nested = given.config.allSystems.${system}.debug.extendModules {
        modules = [ unchecked ];
      };
      value = of (
        nested
        // {
          _module = conceal nested._module;
          inherit classes;
        }
      );
    in
    if !hasParts || systems == [ ] then
      [ ]
    else
      [
        {
          option = [ "perSystem" ];
          name = system;
          place = [ "perSystem" ];
          inherit value;
        }
      ];
in
{
  inherit
    of
    child
    isConfiguration
    unchecked
    ;
}
