# Lists the names the configuration passes its modules besides the
# module system's own:
# - `_module.args`, which modules set, and
# - `specialArgs` given to `evalModules`, recorded in `_module.specialArgs`,
# outside `config`.
# `parentArgs` names the arguments of the configuration around it.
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
  inherit (target) parentArgs;
}
