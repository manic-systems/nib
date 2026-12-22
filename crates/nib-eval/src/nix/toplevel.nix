# Evaluates what a rebuild evaluates first, the target's toplevel
# derivation, as far as its derivation path: that forces every option the
# system uses and every package in it, without building.
{ target, ... }:
if !target.checked || target.toplevel == null then
  { toplevel = "unavailable"; }
else
  {
    toplevel = "evaluated";
    drv_path = target.toplevel.drvPath;
  }
