Enable the phase that uses the setting or remove the unused argument.
In `stdenv.mkDerivation`, `doCheck` enables `checkPhase` and
`doInstallCheck` enables `installCheckPhase`. Each switch also controls
the corresponding test inputs.

Python builders use `doCheck` for installation checks. If your phase
calls `pytest` directly, it bypasses `disabledTests` and `pytestFlags`.
Call `pytestCheckPhase` or pass the options yourself.

For Cargo tests, pass Cargo arguments in `cargoTestFlags`. In
`buildRustPackage`, `cargoCheckHook` inserts `--` between `cargoTestFlags`
and `checkFlags`, so put test harness arguments such as `--skip` in
`checkFlags` instead.
