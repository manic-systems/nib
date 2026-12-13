# Adapted from CppNix's call-flake.nix. nib resolves inputs locally so
# errors and definitions point to the files being edited. An unavailable
# input only raises an error when the flake actually uses it.
{ lock, sources }:
let
  resolveInput = spec: if builtins.isList spec then getInputByPath lock.root spec else spec;

  getInputByPath =
    node: path:
    if path == [ ] then
      node
    else
      getInputByPath (resolveInput lock.nodes.${node}.inputs.${builtins.head path}) (builtins.tail path);

  allNodes = builtins.mapAttrs (
    key: node:
    let
      source = sources.${key};
      unavailable = throw source.error;
      outPath = if source ? error then unavailable else source.outPath;
      sourceInfo = source.sourceInfo // {
        outPath = if source ? error then unavailable else source.sourceInfo.outPath;
      };
      flake = import (outPath + "/flake.nix");
      inputs = builtins.mapAttrs (_: spec: allNodes.${resolveInput spec}) (node.inputs or { });
      outputs = flake.outputs (inputs // { self = result; });
      result =
        outputs
        // sourceInfo
        // {
          inherit
            outPath
            inputs
            outputs
            sourceInfo
            ;
          _type = "flake";
        };
    in
    if node.flake or true then result else sourceInfo // { inherit sourceInfo outPath; }
  ) lock.nodes;
in
allNodes.${lock.root}
