The Fuchsia Volume Manager exposes a set of virtual partitions that can grow or shrink. See
[filesystems concepts](/docs/concepts/filesystems/filesystems.md) for more detail.

The toplevel `fvm` directory contains the shared code for dealing with the FVM format.

  * The Rust component in `src/` (`meta/fvm2.cml`) runs on Fuchsia and exposes the virtual
    partitions to the rest of the system.

  * The `host` directory contains host image tests (`fvm_image_tests.sh`). For generating FVM images
    on the development machine, see `//src/storage/bin/fvm` and `//src/storage/volume_image/fvm`.
