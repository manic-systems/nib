# Finds a flake's configurations.
flake: unchecked:
let
  inherit (builtins)
    attrNames
    isAttrs
    listToAttrs
    map
    tryEval
    ;
  # The evaluation of the flake's own flake-parts modules, exposed by nib's
  # `flake.nix` or by their `debug` option.
  # Flake parts is annoying, the amount of effort this took is even more annoying.
  isIntercepted = flake ? __nib_flake_parts;
  evaluation =
    if isIntercepted then
      flake.__nib_flake_parts
    else if flake ? debug && flake ? allSystems then
      flake.debug
    else
      null;
  isFlakeParts = tryEval (
    isAttrs evaluation && evaluation ? config && evaluation ? options && evaluation ? extendModules
  );
in
{
  list = outputs: {
    names = listToAttrs (
      map (output: {
        name = output;
        value = if flake ? ${output} then attrNames flake.${output} else [ ];
      }) outputs
    );
    flakeParts = isFlakeParts.success && isFlakeParts.value;
  };
  flakeParts =
    if isIntercepted then
      evaluation
    else
      evaluation.extendModules {
        modules = [
          unchecked
          { perSystem = unchecked; }
        ];
      };
}
