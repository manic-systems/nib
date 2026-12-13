A custom phase replaces the standard calls to setup hooks. For example,
start `installPhase` with `runHook preInstall` and end it with
`runHook postInstall` so dependencies and overrides can run their hooks.
