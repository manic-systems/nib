# Loads one `context.nix` file, mapping paths to configurations or non-module
# arguments. Accepts a set or a function of `{ flake, root }`.
{
  file,
  root,
  flake,
  isConfiguration,
}:
let
  inherit (builtins)
    attrNames
    isFunction
    isList
    ;
  arguments = {
    inherit flake;
    root = if root == null then null else /. + root;
  };
  loaded = import file;
  entries = if isFunction loaded then loaded arguments else loaded;
  normalise =
    name:
    let
      entry = entries.${name};
    in
    if isList entry then
      { kind = "argument"; }
    else if isConfiguration entry then
      {
        kind = "module";
        value = entry;
      }
    else
      { kind = "argument"; };
in
{
  names = attrNames entries;
  # Forces no more of an entry than what kind it is.
  given = name: { inherit (normalise name) kind; };
  module = name: (normalise name).value;
}
