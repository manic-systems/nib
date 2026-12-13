The module system resolves `imports` before it can compute `config`,
`options` or the usual `pkgs` argument. Import the module unconditionally
and guard its settings with `lib.mkIf`.

If you supply `pkgs` through `specialArgs`, it's already available
during imports. You can suppress this warning in that case.
