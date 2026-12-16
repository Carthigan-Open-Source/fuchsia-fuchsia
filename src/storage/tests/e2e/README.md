# Storage E2E Tests

Hermetic, component-level end-to-end tests exercising the production Fuchsia
storage stack (Fxfs, fxfs-crypt, GPT, and block-level paging/verification)
strictly through public FIDL and Zircon interfaces. Unlike in-crate unit tests,
they validate invariants across component boundaries and cold remounts.

## Running

```sh
fx test //src/storage/tests/e2e:storage-e2e-tests
```

## Approach

Tests run against an in-memory block device, optionally fronted by the
production GPT component to provide driver-paged reads (or attached directly
without block mapping support to exercise fallback paths).

The harness can observe physical block I/O (or query published block mappings)
and directly inspect or mutate the backing disk without relying on filesystem
internals (for example, to inject and revert offline corruption between cold
remounts). Tests otherwise interact with the filesystem through its public
interfaces, including remounting as needed.

## Coverage

- **Blob integrity** (`src/blob_integrity.rs`): Writes small and multi-block
  uncompressed blobs as well as Type 1 (ZSTD) and Type 3 (LZ4) compressed blobs
  into a driver-paged blob volume, verifying that offline data and Merkle
  metadata corruption fails reads with `ZX_ERR_IO_DATA_INTEGRITY`.
- **Fsverity integrity** (`src/fsverity_integrity.rs`): Enables fsverity on
  unencrypted, encrypted, and multi-level Merkle-tree files and verifies that
  offline data and Merkle block corruption is rejected across `fuchsia.io` file
  reads, VMO/mmap reads, remote-volume reads, and mounts without block-mapper
  support.
