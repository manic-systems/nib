# Lists every option of a target with what an editor shows about it.
#
# Submodule options are listed once, as a template under the placeholder
# their type's `getSubOptions` puts in the path (`<name>` for `attrsOf`,
# `*` for `listOf`), as `lib.optionAttrSetToDocList` does. Descending into a
# submodule counts one level; at `maxLevel` the option is marked
# `truncated` instead, which bounds recursive submodules. Aliases, whose type
# is that of the option they point to, are not descended into.
#
# Options with `visible = "shallow"` are descended into only when their
# submodule defines a distinct module-system `class` not already present in
# enclosing configurations (e.g. Home Manager users are descended into;
# `specialisation` and `vmVariant` reuse the NixOS class and are skipped).
#
# Defaults and examples are fetched on demand by `option.nix` for one option
# at a time. An option whose sub-options fail in a way `tryEval` cannot catch
# is named by the error context around it; the caller lists the tree again
# with it in `excluded` (see `describe`).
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
    elemAt
    attrNames
    concatMap
    filter
    genList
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
  isOption = value: tryEval (isAttrs value && (value._type or null) == "option");
  # The `submoduleWith` arguments of the submodule whose options a type lists,
  # through the containers around it.
  submodule =
    depth: type:
    let
      payload = type.functor.payload or null;
      nested = type.nestedTypes or { };
      inner = nested.elemType or nested.finalType or null;
    in
    if isAttrs payload && payload ? shorthandOnlyDefinesConfig then
      payload
    else if isAttrs inner && depth < 4 then
      submodule (depth + 1) inner
    else
      { };
  className =
    type:
    let
      class = attempt ((submodule 0 type).class or null);
    in
    if isString class then class else null;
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
        ${if type ? functor.payload.shorthandOnlyDefinesConfig then "shorthandOnly" else null} =
          type.functor.payload.shorthandOnlyDefinesConfig == true;
        ${if type ? functor.payload.class then "class" else null} = className type;
      };
  isAlias =
    option:
    let
      description = attempt (option.description or null);
    in
    isString description && substring 0 9 description == "Alias of ";
  # Describes an option and walks its sub-options. `classes` are those of the
  # configurations around it.
  describe =
    level: classes: option:
    let
      class = attempt (className option.type);
      hidden = attempt (option.visible or true) == "shallow" && (class == null || elem class classes);
      subOptions =
        if hidden || isAlias option then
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
        incomplete = false;
        inherit truncated;
        declarations = strict (option.declarationPositions or [ ]);
      };
    in
    [ entry ]
    ++ (
      if hasSubOptions && !truncated then
        walk (level + 1) (
          if class == null then classes else classes ++ [ class ]
        ) (map toString option.loc) subOptions
      else
        [ ]
    );
  # Minimal entry for an option that fails to evaluate.
  incomplete = loc: {
    inherit loc;
    type = null;
    shape = null;
    description = null;
    truncated = false;
    incomplete = true;
    declarations = [ ];
  };
  # Walks a set of options. Each attribute is described inside an error
  # context naming its path, with everything forced there, so an error that
  # `tryEval` cannot catch names the innermost path it happened in. The
  # caller then lists the tree again with that path in `excluded`, which
  # leaves it as a bare, `incomplete` entry: even reading an option's
  # declaration can fail, when its type refers to something that is gone.
  walk =
    level: classes: path: set:
    concatMap (
      name:
      let
        value = set.${name};
        loc = path ++ [ name ];
        dotted = concatStringsSep "." loc;
        option = isOption value;
        described =
          if !option.success then
            [ (incomplete loc) ]
          else if option.value then
            describe level classes value
          else if isAttrs value then
            walk level classes loc value
          else
            [ ];
      in
      # Every submodule repeats the module system's own `_module` options.
      if level > 0 && name == "_module" then
        [ ]
      else if elem dotted args.excluded then
        [ (incomplete loc) ]
      else
        addErrorContext "nib-option: ${dotted}" (deepSeq described described)
    ) (attrNames set);
  # The outer path of a nested configuration, from its `_module.args` location.
  path =
    let
      loc = attempt (target.options._module.args.loc or [ ]);
      count =
        if isList loc && length loc >= 2 then
          length loc - 2
        else
          0;
    in
    genList (index: elemAt loc index) count;
  # Strip the enclosing configuration's prefix length from each option's `loc`
  # (by segment count rather than name, since list-element names include
  # definition locations).
  relative =
    let
      count = length path;
    in
    option:
    if count == 0 then
      option
    else
      option
      // {
        loc = genList (index: elemAt option.loc (count + index)) (length option.loc - count);
      };
  # `mkRemovedOptionModule` keeps its message in an assertion.
  removedPrefix = "The option definition `";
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
            filter (
              message:
              isString message
              && substring 0 (stringLength removedPrefix) message == removedPrefix
            ) (
              map (assertion: attempt assertion.message) assertions
            );
      in
      addErrorContext "nib-removed" (deepSeq messages messages);
in
{
  options = map relative (walk 0 target.classes path target.options);
  inherit removed;
}
