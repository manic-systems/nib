# Follow enabled imports as evalModules does. A disabled module may be
# the only importer of another file.
{ target, ... }:
let
  inherit (builtins) genericClosure map toString;
  graph = target.graph;
  enabled = builtins.filter (module: !module.disabled);
  modules = genericClosure {
    startSet = enabled graph;
    operator = module: enabled module.imports;
  };
in
if graph == null then
  { graph = "unavailable"; }
else
  {
    graph = "available";
    files = map (module: toString module.file) modules;
  }
