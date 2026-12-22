# Lists the names the configuration passes its modules besides the
# module system's own: those of `_module.args`, which modules set, and
# those of the `specialArgs` given to `evalModules`, recorded in
# `_module.specialArgs`, outside `config`. Only the names are forced, no
# value. `parentArgs` names the arguments of the configuration around it.
{ target, ... }:
let
  inherit (builtins)
    attrNames
    tryEval
    ;
  names =
    set:
    let
      found = tryEval (attrNames set);
    in
    if found.success then found.value else [ ];
  module = if target.module == null then { } else target.module;
in
{
  args = names (module.args or { });
  special = names (module.specialArgs or { });
  parentArgs = target.parentArgs;
}
