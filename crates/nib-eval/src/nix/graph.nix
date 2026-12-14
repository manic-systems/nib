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
  # Anonymous modules can inherit the caller's location or supply their own _file.
  byKey = builtins.partition (module: builtins.match ".*:anon-[0-9]+" module.key == null) modules;
  locations = map (module: toString module.file);
in
if graph == null then
  { graph = "unavailable"; }
else
  {
    graph = "available";
    files = locations byKey.right;
    anonymous = locations byKey.wrong;
  }
