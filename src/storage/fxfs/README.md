Fxfs is Fuchsia's default persistent, multi-volume filesystem. See the
[Fxfs concept documentation][fxfs-doc] for an overview of its architecture and
component interface, and the [RFC] for the original motivation and high-level
design decisions.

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

[fxfs-doc]: /docs/concepts/filesystems/fxfs.md
[RFC]: /docs/contribute/governance/rfcs/0136_fxfs.md
