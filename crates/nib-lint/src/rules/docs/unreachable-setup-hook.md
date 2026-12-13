Make sure the hook is available in the phase that calls it. With
`stdenv.mkDerivation`, enabling only `doInstallCheck` leaves out
`nativeCheckInputs`. Put installation test tools in
`nativeInstallCheckInputs`.

A custom `installCheckPhase` must call `runHook preInstallCheck` for
`versionCheckHook` to run. `mpiCheckPhaseHook` works in either test
phase if its input list is enabled.

In Python packages, a custom `checkPhase` can replace the default
pytest step. Call `pytestCheckPhase` directly to keep it.
