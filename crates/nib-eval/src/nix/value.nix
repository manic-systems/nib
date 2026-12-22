# Describes the value at a path below another without looking further than its
# own attributes. We leave errors to the caller teehee.
{
  value,
  render,
  args,
}:
let
  inherit (builtins)
    attrNames
    elemAt
    foldl'
    functionArgs
    genList
    isAttrs
    length
    tryEval
    typeOf
    unsafeGetAttrPos
    ;
  maxItems = 16;
  found =
    foldl'
      (
        at: name:
        if at ? value && isAttrs at.value && at.value ? ${name} then
          {
            value = at.value.${name};
            position = unsafeGetAttrPos name at.value;
          }
        else
          { }
      )
      {
        inherit value;
        position = null;
      }
      args.path;
  type = typeOf found.value;
  itemType =
    index:
    let
      tried = tryEval (typeOf (elemAt found.value index));
    in
    if tried.success then tried.value else "unknown";
in
if !(found ? value) then
  { type = "missing"; }
else
  {
    inherit type;
    inherit (found) position;
    text = if args.text then render found.value else null;
    names = if type == "set" then attrNames found.value else null;
    arguments = if type == "lambda" then functionArgs found.value else null;
    items =
      if type == "list" && length found.value <= maxItems then
        genList itemType (length found.value)
      else
        null;
  }
