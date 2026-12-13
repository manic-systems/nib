# Evaluate outputHash only. A public hash parameter alone does not prove
# that it is forwarded. Use a non-zero digest to distinguish placeholders.
pkgs: name: f:
let
  hash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=";
  args = pkgs.lib.functionArgs f;

  examples = {
    url = "https://example.invalid/source.tar.gz";
    rev = "1234567890123456789012345678901234567890";
    owner = "owner";
    repo = "repo";
    pname = "example";
    version = "1.0";
    name = "source";
    src = "/example";
    license = pkgs.lib.licenses.mit;
    patch = "example.patch";
    ipfs = "source";
    module = "source";
    cvsRoot = ":pserver:example.invalid:/repo";
    domain = "example.invalid";
    node = "example.invalid";
    seed = "example.invalid";
  };

  # Some wrappers consume the parent's arguments through an ellipsis.
  overrides =
    if builtins.match "fetchFrom(Codeberg|Forgejo|Gitea)" name != null then
      { inherit (examples) owner repo rev; }
    else if builtins.match "fetchpatch2?" name != null then
      { inherit (examples) url; }
    else
      { };

  required = builtins.filter (key: !args.${key}) (builtins.attrNames args);
  input = builtins.intersectAttrs args examples // overrides // { inherit hash; };

  accepts =
    attrs:
    let
      result = builtins.tryEval ((f attrs).outputHash or null == hash);
    in
    result.success && result.value;

  base = removeAttrs input [
    "rev"
    "tag"
  ];
  tag = {
    tag = "v1.0";
  };

  supported =
    builtins.all (key: input ? ${key}) required
    && (
      args ? rev
      || args ? url
      || args ? hash
      || args ? ipfs
      || args ? cvsRoot
      || args ? src
      || overrides != { }
    )
    && accepts input;
in
if !supported then
  "call"
else if
  args ? tag
  && args ? rev
  && args.rev
  && args.tag
  && accepts (base // tag)
  && !(accepts (input // tag))
then
  (if accepts base then "fetch-optional" else "fetch-ref")
else
  "fetch"
