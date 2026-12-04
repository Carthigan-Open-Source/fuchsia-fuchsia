Fxfs is a filesystem under active development. See the [RFC] for the motivation
and higher level design decisions.

Fxfs has rustdoc style documentation which can be generated and opened with
commands like:

```shell
# Configure the build to include rustdoc targets.
$ fx set core.x64 --with //src/storage/fxfs:tests --args=include_rustdoc=true
# Build and link rustdoc.
$ fx rustdoc-link //src/storage/fxfs:lib
```

Note: Generated documentation is written to `<build_dir>/docs/rust/doc` (for
example, `out/default/docs/rust/doc`).

[RFC]: /docs/contribute/governance/rfcs/0136_fxfs.md
