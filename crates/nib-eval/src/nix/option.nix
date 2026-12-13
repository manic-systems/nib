# Describes one option of a target on demand: its final value and every
# definition, rendered. The path may go through submodules, such as
# `users.users.alice.shell`, whose options are found through their type
# as the option tree's templates are; such options have no definitions of
# their own, only a value.
#
# With `value = false` the value is not evaluated, and with `definitions =
# false` neither are the definitions, which `mkIf` conditions make as
# fallible as the value: the retries after either failed in a way `tryEval`
# cannot catch.
{
  target,
  render,
  args,
}:
let
  inherit (builtins)
    foldl'
    head
    isAttrs
    tail
    ;
  isOption = value: isAttrs value && (value._type or null) == "option";
  resolve =
    current: path:
    if path == [ ] || current == null then
      current
    else if isOption current then
      let
        subOptions = (current.type.getSubOptions or (_: { })) current.loc;
      in
      if subOptions ? ${head path} then
        resolve subOptions.${head path} (tail path)
      else
        # An `attrsOf` or `listOf` element: the name stands for the placeholder.
        resolve subOptions (tail path)
    else if isAttrs current && current ? ${head path} then
      resolve current.${head path} (tail path)
    else
      null;
  option = resolve target.options args.path;
  topLevel = foldl' (
    set: name: if isAttrs set then set.${name} or null else null
  ) target.options args.path;
  found = isOption option;
  direct = isOption topLevel;
in
{
  value =
    if found && args.value then
      render (foldl' (set: name: set.${name}) target.config args.path)
    else
      null;
  definitions =
    if direct && args.definitions then
      map (definition: {
        file = toString definition.file;
        value = render definition.value;
      }) (topLevel.definitionsWithLocations or [ ])
    else if direct then
      null
    else
      [ ];
}
