# Describes one package. A package that throws, such as an alias for a
# removed package, is evaluated again outside `tryEval`, so the process
# fails with the message, which `tryEval` would not give.
{ target, args, ... }:
let
  inherit (builtins)
    foldl'
    isAttrs
    length
    elemAt
    genList
    tryEval
    unsafeGetAttrPos
    ;
  strict =
    value:
    let
      tried = tryEval (builtins.deepSeq value value);
    in
    if tried.success then tried.value else null;
  count = length args.path;
  parent = foldl' (set: name: set.${name}) target.pkgs (genList (elemAt args.path) (count - 1));
  name = elemAt args.path (count - 1);
  package = parent.${name};
  tried = tryEval package;
  inherit (tried) value;
  # Only force requested fields. Unrelated metadata may throw.
  meta = if isAttrs value then value.meta or { } else { };
in
if !tried.success then
  builtins.seq package null
else
  {
    name = if isAttrs value then strict (value.name or null) else null;
    version = if isAttrs value then strict (value.version or null) else null;
    description = strict (meta.description or null);
    position = strict (meta.position or null);
    attributePosition = strict (unsafeGetAttrPos name parent);
    broken = strict (meta.broken or false);
    insecure = strict (meta.insecure or false);
    knownVulnerabilities = strict (meta.knownVulnerabilities or [ ]);
    unfree = strict (meta.unfree or false);
    available = strict (meta.available or null);
  }
