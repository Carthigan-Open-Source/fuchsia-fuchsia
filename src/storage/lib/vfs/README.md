# Fuchsia VFS

Fuchsia VFS implements bindings and protocol for serving filesystems on the
Fuchsia platform. It implements both the `fuchsia.io` protocol and an
abstraction around VFS serving.

## Rust VFS

Rust VFS and rust pseudo directories have rustdoc style documentation which can
be generated with commands like:

```shell
fx set core.x64 --args=include_rustdoc=true
fx rustdoc-link //src/storage/lib/vfs/rust:vfs_static
```

The generated docs can be found in `<build_dir>/docs/rust/doc` (for example,
`out/default/docs/rust/doc`).
