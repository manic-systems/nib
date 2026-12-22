# Renders a value as Nix-like text for people, bounded in depth and width
# and tolerant of throws: a thrown value shows as `«error»`. Paths are shown
# as they are, never copied to the store, and derivations by name.
#
# Exports `full` and `shallow`; `shallow` stops a level below the value and
# only names the attributes of a large set, such as `pkgs`, whose values are
# costly or fail.
let
  inherit (builtins)
    attrNames
    concatStringsSep
    genList
    length
    elemAt
    match
    toJSON
    tryEval
    typeOf
    ;
  maxDepth = 4;
  maxItems = 16;
  ellipsis = "…";
  special = text: "«${text}»";
  take = n: list: genList (elemAt list) (if length list < n then length list else n);
  more = list: if length list > maxItems then [ ellipsis ] else [ ];
  name = n: if match "[a-zA-Z_][a-zA-Z0-9_'-]*" n != null then n else toJSON n;
  isDerivation =
    value:
    let
      checked = tryEval ((value.type or null) == "derivation");
    in
    checked.success && checked.value;
  derivationName =
    value:
    let
      named = tryEval (toString value.name);
    in
    if named.success then named.value else "?";
  show =
    shallow: depth: raw:
    let
      forced = tryEval raw;
      inherit (forced) value;
      type = typeOf value;
    in
    if !forced.success then
      special "error"
    else if type == "string" then
      toJSON (builtins.unsafeDiscardStringContext value)
    else if type == "int" || type == "float" then
      toString value
    else if type == "bool" then
      if value then "true" else "false"
    else if type == "null" then
      "null"
    else if type == "path" then
      toString value
    else if type == "lambda" then
      special "lambda"
    else if type == "list" then
      if value == [ ] then
        "[ ]"
      else if depth >= maxDepth then
        "[ ${ellipsis} ]"
      else
        "[ "
        + concatStringsSep " " (map (show shallow (depth + 1)) (take maxItems value) ++ more value)
        + " ]"
    else if type == "set" then
      if isDerivation value then
        special "derivation ${derivationName value}"
      else if (value._type or null) == "literalExpression" || (value._type or null) == "literalMD" then
        value.text
      else if value == { } then
        "{ }"
      else if depth >= maxDepth then
        "{ ${ellipsis} }"
      else
        let
          names = attrNames value;
          renderAttr =
            if shallow && length names > maxItems then
              n: "${name n} = ${ellipsis};"
            else
              n: "${name n} = ${show shallow (depth + 1) value.${n}};";
        in
        "{ " + concatStringsSep " " (map renderAttr (take maxItems names) ++ more names) + " }"
    else
      special type;
in
{
  full = show false 0;
  shallow = show true (maxDepth - 1);
}
