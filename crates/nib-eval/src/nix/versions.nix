# `tryEval` catches the throw of a removed package's alias but not a
# missing attribute, so the walk uses `or`.
{ target, args, ... }:
let
  inherit (builtins)
    foldl'
    isAttrs
    isString
    map
    tryEval
    ;
  version =
    path:
    let
      tried = tryEval (
        let
          value = foldl' (set: name: if isAttrs set then set.${name} or null else null) target.pkgs path;
        in
        if
          isAttrs value
          && (value.type or null) == "derivation"
          && isString (value.version or null)
          && value.version != ""
        then
          value.version
        else
          null
      );
    in
    if tried.success then tried.value else null;
in
map version args.paths
