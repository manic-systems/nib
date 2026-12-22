# Describes one option of a target on demand.
# I.e. we get its default and example, and, for an instance path, its final
# value and every definition, rendered. The template path may go through
# submodules, such as `users.users.<name>.shell`, whose options are found
# through their type as the option tree's templates are.
#
# Each of the flags `default`, `example`, `value` and `definitions` asks for
# the field of that name; the others stay `null` and unevaluated. A field that
# fails in a way `tryEval` cannot catch is named by the error context around
# it; the caller asks again without it (see `field`).
{
  target,
  render,
  args,
}:
let
  inherit (builtins)
    addErrorContext
    attrNames
    deepSeq
    foldl'
    head
    isAttrs
    isString
    length
    split
    tail
    tryEval
    ;
  attempt =
    value:
    let
      tried = tryEval value;
    in
    if tried.success then tried.value else null;
  isOption = value: attempt (isAttrs value && (value._type or null) == "option") == true;
  text =
    value:
    attempt (
      if isString value then
        value
      else if isAttrs value && value ? text then
        value.text
      else
        render value
    );
  # A default or example: literal text as written, a value rendered.
  display =
    value:
    attempt (
      if
        isAttrs value && (value._type or null == "literalExpression" || value._type or null == "literalMD")
      then
        text value
      else
        render value
    );
  drop = n: list: if n <= 0 || list == [ ] then list else drop (n - 1) (tail list);
  hasPath =
    set: path:
    path == [ ] || (isAttrs set && set ? ${head path} && hasPath set.${head path} (tail path));
  # How many placeholders a type put between `loc` and the options in `set`,
  # read off the location of the first option found, or `null` without one.
  # The options of a freeform type sit under a name that is in no location.
  placeholders =
    loc: set:
    foldl' (
      found: name:
      let
        value = attempt set.${name};
      in
      if found != null || name == "_freeformOptions" then
        found
      else if isOption value then
        attempt (length value.loc - length loc - 1)
      else if isAttrs value then
        placeholders (loc ++ [ name ]) value
      else
        null
    ) null (attrNames set);
  resolve =
    current: path:
    if path == [ ] || current == null then
      current
    else if isOption current then
      let
        subOptions = (current.type.getSubOptions or (_: { })) current.loc;
        counted = placeholders current.loc subOptions;
        depth =
          if counted != null && counted >= 0 then
            counted
          else if subOptions ? ${head path} then
            0
          else
            1;
      in
      # The names of `attrsOf` or `listOf` elements stand for placeholders.
      if isAttrs subOptions then resolve subOptions (drop depth path) else null
    else if isAttrs current && current ? ${head path} then
      resolve current.${head path} (tail path)
    else
      null;
  option = resolve target.options args.templatePath;
  # The option itself at an instance path outside submodules.
  topLevel = foldl' (
    set: name: if isAttrs set then set.${name} or null else null
  ) target.options args.instancePath;
  # Evaluates a requested field inside an error context naming it, with
  # everything forced there.
  field =
    name: value:
    if args.${name} then addErrorContext "nib-field: ${name}" (deepSeq value value) else null;
in
if !isOption option then
  { }
else
  {
    default = field "default" (
      if option ? defaultText then
        text option.defaultText
      else if
        option ? default
        && attempt (option.visible or true) == true
        && attempt (option.internal or false) != true
      then
        display option.default
      else
        null
    );
    example = field "example" (if option ? example then display option.example else null);
    value = field "value" (
      if hasPath target.config args.instancePath then
        render (foldl' (set: name: set.${name}) target.config args.instancePath)
      else
        null
    );
    definitions = field "definitions" (
      if isOption topLevel then
        map (definition: {
          # Without the `, via option perSystem` of a module given to an option.
          file = head (split ", via option " (toString definition.file));
          value = render definition.value;
        }) (topLevel.definitionsWithLocations or [ ])
      else
        [ ]
    );
  }
