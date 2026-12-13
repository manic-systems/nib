pkg:
let
  d = pkg.drvAttrs;
  paths = names: map toString (builtins.concatLists (map (key: d.${key} or [ ]) names));
in
{
  position = pkg.meta.position or null;
  outputs = d.outputs or [ "out" ];
  variables =
    builtins.attrNames d
    ++ (if builtins.isAttrs (d.env or null) then builtins.attrNames d.env else [ ]);
  strict = d.strictDeps or false;
  initial = map toString (d.stdenv.initialPath or [ ]);
  inputs = [
    (paths [
      "depsBuildBuild"
      "depsBuildBuildPropagated"
    ])
    (paths [
      "nativeBuildInputs"
      "propagatedNativeBuildInputs"
      "defaultNativeBuildInputs"
    ])
    (paths [
      "depsBuildTarget"
      "depsBuildTargetPropagated"
    ])
    (paths [
      "depsHostHost"
      "depsHostHostPropagated"
    ])
    (paths [
      "buildInputs"
      "propagatedBuildInputs"
      "defaultBuildInputs"
    ])
    (paths [
      "depsTargetTarget"
      "depsTargetTargetPropagated"
    ])
  ];
}
