# Loads one `context.nix` file, mapping paths to configurations or function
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
    elemAt
    isFunction
    isList
    length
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
      {
        kind = "arguments";
        values = entry;
      }
    else if isConfiguration entry then
      {
        kind = "module";
        value = entry;
      }
    else
      {
        kind = "arguments";
        values = [ entry ];
      };
in
{
  inherit arguments;
  names = attrNames entries;
  # Forces no more of an entry than what kind it is.
  given =
    name:
    let
      entry = normalise name;
    in
    {
      inherit (entry) kind;
    }
    // (if entry ? values then { count = length entry.values; } else { });
  argument = name: elemAt (normalise name).values;
  module = name: (normalise name).value;
}
