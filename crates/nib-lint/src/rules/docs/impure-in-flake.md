Pure evaluation has no Nix search path, host system or current time,
and `builtins.getEnv` returns an empty string. Use flake inputs and
pass the target system explicitly.
