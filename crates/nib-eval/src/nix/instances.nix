# Lists the module systems nested in the values of a target, such as the
# configuration of each Home Manager or hjem user.
#
# Reading an option's `valueMeta` evaluates its definitions, so only defined
# submodule options that introduce a distinct `class` are inspected. Skipping
# classes already present in enclosing configurations avoids recursing
# endlessly into variants such as `specialisation`.
{ target, args, ... }:
let
  inherit (builtins)
    addErrorContext
    attrNames
    concatMap
    concatStringsSep
    deepSeq
    elem
    elemAt
    genList
    isAttrs
    isString
    length
    tryEval
    ;
  inherit (target) classes;
  attempt =
    fallback: value:
    let
      tried = tryEval (deepSeq value value);
    in
    if tried.success then tried.value else fallback;
  className =
    depth: type:
    let
      payload = type.functor.payload or null;
      nested = type.nestedTypes or { };
      inner = nested.elemType or nested.finalType or null;
    in
    if isAttrs payload && payload ? class then
      payload.class
    else if isAttrs inner && depth < 4 then
      className (depth + 1) inner
    else
      null;
  instances =
    option: path:
    let
      class = attempt null (className 0 option.type);
      meta = option.valueMeta or { };
      attrs = meta.attrs or { };
      list = meta.list or [ ];
      single =
        if meta ? configuration then
          [
            {
              option = path;
              name = null;
              place = path;
            }
          ]
        else
          [ ];
      member =
        name: place: meta:
        if meta ? configuration then
          [
            {
              option = path;
              inherit name place;
            }
          ]
        else
          [ ];
    in
    if !isString class || elem class classes || !(option.isDefined or false) then
      [ ]
    else
      single
      ++ concatMap (name: member name (path ++ [ name ]) attrs.${name}) (attrNames attrs)
      ++ concatMap (index: member (toString index) (path ++ [ null ]) (elemAt list index)) (
        genList (index: index) (length list)
      );
  walk =
    path: set:
    concatMap (
      name:
      let
        value = set.${name};
        loc = path ++ [ name ];
        dotted = concatStringsSep "." loc;
        kind = tryEval (
          if !isAttrs value then
            null
          else if (value._type or null) == "option" then
            "option"
          else
            "set"
        );
        found =
          if !kind.success || kind.value == null then
            [ ]
          else if kind.value == "option" then
            attempt [ ] (instances value loc)
          else
            walk loc value;
      in
      if name == "_module" || elem dotted args.excluded then
        [ ]
      else
        # Names the option an error `tryEval` cannot catch came from, which the
        # caller then leaves out, as with the option tree.
        addErrorContext "nib-instance: ${dotted}" (deepSeq found found)
    ) (attrNames set);
  custom = map (child: {
    inherit (child) option name place;
  }) (target.children or [ ]);
in
custom ++ walk [ ] target.options
