# List names without forcing package values. A later overlay may have
# replaced an alias with a definition of its own. A target without a
# package set has no names.
{ target, ... }:
let
  inherit (builtins)
    attrNames
    filter
    pathExists
    tryEval
    unsafeGetAttrPos
    ;
  inherit (target) pkgs;
  file = toString pkgs.path + "/pkgs/top-level/aliases.nix";
  catalog = import file pkgs.lib pkgs pkgs;
  names = tryEval (attrNames catalog);
  active = name: pkgs ? ${name} && unsafeGetAttrPos name pkgs == unsafeGetAttrPos name catalog;
in
if pkgs == null then
  { names = [ ]; }
else
  {
    names = attrNames pkgs;
  }
  // (
    if pkgs ? path && pathExists file && names.success then
      {
        aliasFile = file;
        aliases = filter active names.value;
      }
    else
      { }
  )
