Remove the argument. The builder overwrites it regardless of its value.

`buildPythonPackage` and `buildPythonApplication` ignore `doInstallCheck`.
They run `installCheckPhase` by default. Set `doCheck = false;` to skip it.
