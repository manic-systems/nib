let
  pkgs = import (builtins.getEnv "NIB_ROOT") {
    config = { };
    overlays = [ ];
  };
  describe = import ../../nib-eval/src/nix/function-args.nix pkgs;
  checkHash = import ./fetcher.nix pkgs;

  # Probe only interfaces with a known minimal input. Verify the
  # values inside the fixed point, before allowing rec rewrites.
  forwards =
    f: info:
    let
      fields = info.fields or { };
      required = builtins.filter (n: !fields.${n}.optional) (builtins.attrNames fields);

      values = {
        pname = "nib-example";
        version = "1.2";
        src = "/example";
      };
      supplied =
        values
        // builtins.intersectAttrs fields {
          vendorHash = null;
          cargoHash = pkgs.lib.fakeHash;
          npmDepsHash = pkgs.lib.fakeHash;
          pyproject = false;
        };

      candidate =
        (info.extension or false) && fields ? nativeBuildInputs
        || fields ? pyproject && fields ? pythonPath && fields ? nativeBuildInputs;

      drv = f (
        final:
        supplied
        // {
          passthru.nibForwarded = builtins.intersectAttrs values final == values;
        }
      );
      probe = builtins.tryEval (drv.nibForwarded or false);
    in
    candidate && builtins.all (n: supplied ? ${n}) required && probe.success && probe.value;

  helpers =
    scope:
    let
      set = builtins.foldl' (s: n: builtins.getAttr n s) pkgs scope;

      # Source positions are cheap and don't force package values.
      helper =
        n:
        let
          pos = builtins.unsafeGetAttrPos n set;
        in
        builtins.match "(build[A-Z]|mk[A-Z]|fetch|write[A-Z]).*" n != null
        || (pos != null && builtins.match ".*/pkgs/build-support/.*" pos.file != null);
      names = builtins.filter helper (builtins.attrNames set);

      inspect =
        name:
        let
          path = scope ++ [ name ];
          value = builtins.getAttr name set;
          result = builtins.tryEval (if pkgs.lib.isFunction value then describe path else { });

          fetcher =
            if
              scope == [ ] && builtins.match "fetch.*" name != null && result.success && result.value ? fields
            then
              checkHash name value
            else
              "call";
          info = if result.success then result.value else { };

          # This builder has neither extendMkDerivation nor a set pattern.
          # It also isn't a "forward", since it forces nugetDeps to build the
          # fixed point, so reading finalAttrs there recurses.
          noSetPattern =
            path == [ "buildDotnetModule" ]
            && info.fields or { } == { }
            && pkgs.lib.isDerivation (
              value (_: {
                name = "nib-example";
              })
            );
          kind =
            if fetcher != "call" then
              fetcher
            else if forwards value info then
              "forward"
            else if info.extension or false || noSetPattern then
              "extend"
            else
              "call";
        in
        { inherit path kind noSetPattern; } // info;
    in
    map inspect names;
in
builtins.concatMap helpers [
  [ ]
  [ "rustPlatform" ]
  [ "python3Packages" ]
  [ "ocamlPackages" ]
  [ "beamPackages" ]
]
