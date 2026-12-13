# Lists every option of a target with what an editor shows about it.
#
# Submodule options are listed once, as a template under the placeholder
# their type's `getSubOptions` puts in the path (`<name>` for `attrsOf`,
# `*` for `listOf`), as `lib.optionAttrSetToDocList` does. Descending into a
# submodule counts one level; at `maxLevel` the option is marked
# `truncated` instead, which bounds recursive submodules. Options with
# `visible = "shallow"` and aliases, whose type is that of the option they
# point to, are not descended into.
#
# Defaults are rendered only for visible, non-internal options, as the
# NixOS manual does, so that nixpkgs' own checks vouch for them. An option
# whose default or sub-options fail in a way `tryEval` cannot catch is named
# by the error context around it; the caller lists the tree again with it in
# `excluded` (see `describe`).
{
  target,
  render,
  args,
}:
let
  inherit (builtins)
    addErrorContext
    concatStringsSep
    deepSeq
    elem
    attrNames
    concatMap
    filter
    isAttrs
    isList
    isString
    length
    mapAttrs
    substring
    stringLength
    tryEval
    ;
  attempt =
    value:
    let
      tried = tryEval value;
    in
    if tried.success then tried.value else null;
  # Forces a small value completely, so a throw anywhere inside it is caught.
  strict =
    value:
    let
      tried = tryEval (builtins.deepSeq value value);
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
    if
      isAttrs value && (value._type or null == "literalExpression" || value._type or null == "literalMD")
    then
      text value
    else
      attempt (render value);
  shape =
    depth: type:
    if depth > 4 then
      { name = "…"; }
    else
      strict {
        name = type.name or "unknown";
        constructor = attempt (type.functor.name or null);
        values =
          if (type.functor.name or (type.name or null)) == "enum" then
            type.functor.payload.values or null
          else
            null;
        nested = mapAttrs (
          _: nested: shape (depth + 1) (if (nested._type or null) == "option" then nested.type else nested)
        ) (type.nestedTypes or { });
      };
  isAlias =
    option:
    let
      description = attempt (option.description or null);
    in
    isString description && substring 0 9 description == "Alias of ";
  # Describes an option and walks its sub-options.
  describe =
    level: option:
    let
      visible = attempt (option.visible or true);
      internal = attempt (option.internal or false) == true;
      subOptions =
        if visible == "shallow" || isAlias option then
          { }
        else
          attempt ((option.type.getSubOptions or (_: { })) option.loc);
      hasSubOptions = isAttrs subOptions && subOptions != { };
      truncated = hasSubOptions && level >= args.maxLevel;
      entry = {
        loc = map toString option.loc;
        type = attempt (option.type.description or option.type.name or null);
        shape = shape 0 option.type;
        description = if option ? description then text option.description else null;
        default =
          if option ? defaultText then
            text option.defaultText
          else if option ? default && visible == true && !internal then
            display option.default
          else
            null;
        example = if option ? example then display option.example else null;
        incomplete = false;
        inherit truncated;
        declarations = strict (option.declarationPositions or [ ]);
      };
    in
    [ entry ]
    ++ (
      if hasSubOptions && !truncated then walk (level + 1) (map toString option.loc) subOptions else [ ]
    );
  # Walks a set of options. Each attribute is described inside an error
  # context naming its path, with everything forced there, so an error that
  # `tryEval` cannot catch names the innermost path it happened in. The
  # caller then lists the tree again with that path in `excluded`, which
  # leaves it as a bare, `incomplete` entry: even reading an option's
  # declaration can fail, when its type refers to something that is gone.
  walk =
    level: path: set:
    concatMap (
      name:
      let
        value = set.${name};
        loc = path ++ [ name ];
        dotted = concatStringsSep "." loc;
        described =
          if isOption value then
            describe level value
          else if attempt (isAttrs value) == true then
            walk level loc value
          else
            [ ];
      in
      # Every submodule repeats the module system's own `_module` options.
      if level > 0 && name == "_module" then
        [ ]
      else if elem dotted args.excluded then
        [
          {
            inherit loc;
            type = null;
            shape = null;
            description = null;
            default = null;
            example = null;
            truncated = false;
            incomplete = true;
            declarations = [ ];
          }
        ]
      else
        addErrorContext "nib-option: ${dotted}" (deepSeq described described)
    ) (attrNames set);
  # `mkRemovedOptionModule` keeps its message in an assertion.
  prefix = "The option definition `";
  removed =
    if !args.removed then
      [ ]
    else
      let
        assertions = attempt (target.config.assertions or [ ]);
        messages =
          if !isList assertions then
            [ ]
          else
            filter (message: isString message && substring 0 (stringLength prefix) message == prefix) (
              map (assertion: attempt assertion.message) assertions
            );
      in
      addErrorContext "nib-removed" (deepSeq messages messages);
in
{
  options = walk 0 [ ] target.options;
  inherit removed;
}
