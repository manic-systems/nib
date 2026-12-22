# Adapted from CppNix's call-flake.nix. nib resolves inputs locally so
# errors and definitions point to the files being edited. An unavailable
# input only raises an error when the flake actually uses it.
{
  lock,
  sources,
  unchecked,
}:
let
  resolveInput = spec: if builtins.isList spec then getInputByPath lock.root spec else spec;

  getInputByPath =
    node: path:
    if path == [ ] then
      node
    else
      getInputByPath (resolveInput lock.nodes.${node}.inputs.${builtins.head path}) (builtins.tail path);

  # Wrap flake-parts' `mkFlake` on input flakes so nib can inspect the
  # module evaluation without requiring `debug = true` in the user's flake.
  # The check lives inside `lib` so inputs whose `lib` is never read stay lazy.
  # This is an annoying workaround, but it'd be a bit annoying
  # for users having to set `debug = true` in every flake-parts flake for this to work.
  wrapLib =
    outputs:
    if outputs ? lib then
      outputs
      // {
        lib =
          if builtins.isAttrs outputs.lib && outputs.lib ? mkFlake && outputs.lib ? evalFlakeModule then
            outputs.lib
            // {
              mkFlake =
                args: module:
                let
                  eval = outputs.lib.evalFlakeModule args module;
                  uncheckedEval = eval.extendModules {
                    modules = [
                      unchecked
                      { perSystem = unchecked; }
                    ];
                  };
                in
                (uncheckedEval.config.processedFlake or uncheckedEval.config.flake)
                // {
                  __nib_flake_parts = uncheckedEval;
                };
            }
          else
            outputs.lib;
      }
    else
      outputs;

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
      rawOutputs = flake.outputs (inputs // { self = result; });
      outputs = if key == lock.root then rawOutputs else wrapLib rawOutputs;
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
