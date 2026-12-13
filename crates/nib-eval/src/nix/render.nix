# Renders a value as Nix-like text for people, bounded in depth and width
# and tolerant of throws: a thrown value shows as `«error»`. Paths are shown
# as they are, never copied to the store, and derivations by name.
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
  take = n: list: genList (elemAt list) (if length list < n then length list else n);
  more = list: if length list > maxItems then [ "…" ] else [ ];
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
    depth: raw:
    let
      forced = tryEval raw;
      value = forced.value;
      type = typeOf value;
    in
    if !forced.success then
      "«error»"
    else if type == "string" then
      toJSON (builtins.unsafeDiscardStringContext value)
    else if type == "int" || type == "float" then
      toString value
    else if type == "bool" then
      (if value then "true" else "false")
    else if type == "null" then
      "null"
    else if type == "path" then
      toString value
    else if type == "lambda" then
      "«lambda»"
    else if type == "list" then
      if value == [ ] then
        "[ ]"
      else if depth >= maxDepth then
        "[ … ]"
      else
        "[ " + concatStringsSep " " (map (show (depth + 1)) (take maxItems value) ++ more value) + " ]"
    else if type == "set" then
      if isDerivation value then
        "«derivation ${derivationName value}»"
      else if (value._type or null) == "literalExpression" || (value._type or null) == "literalMD" then
        value.text
      else if value == { } then
        "{ }"
      else if depth >= maxDepth then
        "{ … }"
      else
        let
          names = attrNames value;
        in
        "{ "
        + concatStringsSep " " (
          map (n: "${name n} = ${show (depth + 1) value.${n}};") (take maxItems names) ++ more names
        )
        + " }"
    else
      "«${type}»";
in
show 0
