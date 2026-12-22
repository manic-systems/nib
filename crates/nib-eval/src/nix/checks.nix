# Read each module's definitions after mkIf has been resolved so warnings
# and failed assertions keep the file they came from, without what follows it
# for a module given to an option of modules.
{ target, ... }:
let
  inherit (builtins)
    concatMap
    filter
    head
    isList
    map
    split
    toString
    ;
  definitions =
    name:
    if target.options ? ${name} then
      concatMap (
        definition:
        map (value: {
          file = head (split ", via option " (toString definition.file));
          inherit value;
        }) (if isList definition.value then definition.value else [ ])
      ) target.options.${name}.definitionsWithLocations
    else
      [ ];
in
if !target.checked then
  {
    assertions = [ ];
    warnings = [ ];
  }
else
  {
    assertions = map (failed: {
      inherit (failed) file;
      message = failed.value.message;
    }) (filter (assertion: !assertion.value.assertion) (definitions "assertions"));
    warnings = map (warning: {
      inherit (warning) file;
      message = warning.value;
    }) (definitions "warnings");
  }
