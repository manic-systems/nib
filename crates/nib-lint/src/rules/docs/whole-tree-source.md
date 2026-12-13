With `src = ./.;`, changing an unrelated file can trigger a rebuild.
Use `lib.sources.cleanSource` to exclude common temporary files or
`lib.fileset.toSource` to include only the files the build needs.
