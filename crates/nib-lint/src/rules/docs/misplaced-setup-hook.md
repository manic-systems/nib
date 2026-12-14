Put a setup hook in the input list of the phase it registers in. A hook
in another phase's list runs only while that list is loaded, so turning
that phase off silently drops the hook. `nativeBuildInputs` still adds
it when cross compilation or an override disables its phase.

For example, `versionCheckHook` runs during the install check and
belongs in `nativeInstallCheckInputs`, not `nativeBuildInputs` or
`nativeCheckInputs`.
