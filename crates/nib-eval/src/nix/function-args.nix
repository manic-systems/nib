# functionArgs preserves source locations even when a wrapper merges
# arguments from several functions. Computed fields can lack positions.
pkgs: path:
let
  f = builtins.foldl' (set: name: builtins.getAttr name set) pkgs path;
  args = pkgs.lib.functionArgs f;
  info = {
    extension = f ? constructDrv && f ? extendDrvArgs;
    fields = builtins.mapAttrs (name: optional: {
      inherit optional;
      position = builtins.unsafeGetAttrPos name args;
    }) args;
  };
  result = builtins.tryEval (builtins.deepSeq info info);
in
if result.success then result.value else { }
