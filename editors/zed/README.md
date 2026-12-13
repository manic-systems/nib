# nib for Zed

1. [Install nib](/README.md#install) and restart Zed.
2. In Zed's Extensions panel, install **Nix** for syntax highlighting.
3. Install Rust with the `wasm32-wasip2` target. If you use rustup,
   Zed can install the target for you.
4. Run **zed: install dev extension** and select the `editors/zed`
   directory in your nib checkout.
5. [Enable nib in settings.json](/docs/editors.md#zed).

If Zed can't find `nib` on `PATH`, set `lsp.nib.binary.path` to the
absolute path of the executable. Use **zed: open log** to check errors.
