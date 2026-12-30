Check whether upstream removed or renamed the test. Entries without a match have
no effect and renamed tests already run under their new name.

For `pytestCheckHook`, nib searches the package source for `disabledTests`
entries and skips test classes that may inherit tests from another package.
For `buildRustPackage`, nib checks `--skip` in `checkFlags` against Rust
source files. Filters match substrings unless `--exact` is set.

nib skips patched packages and packages with `preCheck`. If the source is
missing locally, choose **Fetch package source** in the editor.
