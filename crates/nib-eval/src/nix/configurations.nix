# Lists the configurations under each of `outputs` without evaluating any:
# only the names of the attribute sets are forced.
flake: outputs:
builtins.listToAttrs (
  map (output: {
    name = output;
    value = if flake ? ${output} then builtins.attrNames flake.${output} else [ ];
  }) outputs
)
