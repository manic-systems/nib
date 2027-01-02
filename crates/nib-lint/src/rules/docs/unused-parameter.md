Prefix an intentionally unused parameter with `_`. Remove it where the
caller also accepts a plain attribute set, as `mkDerivation`, `override`
and `overrideAttrs` do.
