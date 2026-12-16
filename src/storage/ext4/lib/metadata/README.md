# Remote Bundle Format (`metadata.v1`)

A **remote bundle** is a read-only filesystem packaging format used to include a
POSIX/Linux directory tree inside a Fuchsia package (`fuchsia.io` directory) and
mount it in Starnix with the `remote_bundle` filesystem.

Because `fuchsia.io` package directories do not natively store POSIX metadata
such as mode bits, `uid`/`gid` ownership, symbolic links, arbitrary inode
numbers, or extended attributes (for example, SELinux labels and file
capabilities), a remote bundle separates filesystem metadata from regular file
payloads:

- All directory hierarchy, node attributes, symlink targets, and extended
  attributes are serialized into a single `metadata.v1` file at the root of the
  bundle directory.
- Only regular file payloads are stored as separate sibling files in the same
  directory, named by their decimal inode numbers.

## Directory Layout

A remote bundle directory has a flat layout:

```text
<bundle_root>/
  metadata.v1   # Serialized ext4_metadata::Metadata
  <inode_num>   # Raw contents of each regular file (decimal u64, e.g. "3", "42")
  ...
```

- `metadata.v1` (required): Read into memory and deserialized when the
  filesystem is mounted.
- `<inode_num>`: Required for every regular file (`NodeInfo::File`) present in
  `metadata.v1`, named by the base-10 string representation of its `u64` inode
  number. Directories and symbolic links do not have backing files in
  `<bundle_root>`.
- Hard links are supported: multiple directory entries in `metadata.v1` may
  reference the same inode number, sharing a single `Node` record and (for
  regular files) a single `<inode_num>` payload file.

> **Packaging note:** When a remote bundle contains Linux ELF binaries inside a
> Fuchsia package, place it under a `data/` prefix (for example, `data/system`)
> so Fuchsia package ELF verification skips those files (see
> [`ext4_to_pkg.gni`](/src/storage/ext4/ext4_to_pkg.gni)).

## `metadata.v1` Wire Format

The `metadata.v1` schema is defined by the `ext4_metadata` crate in
[`//src/storage/ext4/lib/metadata/src/lib.rs`](/src/storage/ext4/lib/metadata/src/lib.rs).
Tools should depend on `ext4_metadata` (or `ext4_extract::remote_bundle::Writer`)
rather than implementing custom serializers or parsers where possible.

### Encoding (`bincode` 1.x)

`Metadata::serialize` and `Metadata::deserialize` both use `bincode` 1.x
(`1.3.3`) with `DefaultOptions::new().with_fixint_encoding().reject_trailing_bytes()`:

- **Byte order**: Little-endian.
- **Integers**: Fixed-width (`u16` = 2 bytes, `u32` = 4 bytes, `u64` = 8 bytes).
- **Lengths** (maps, strings, byte slices): 8-byte little-endian `u64` element
  or byte count.
- **Enum variants**: 4-byte little-endian `u32` zero-based discriminant followed
  by the variant payload.
- **Structs**: Fields serialized sequentially in declaration order with no field
  names, tags, or alignment padding.
- **Header / versioning**: There is no file header or magic number; the file
  begins directly with `Metadata`. Format versioning is represented by the
  filename (`metadata.v1`).
- **Trailing bytes**: `Metadata::deserialize` rejects any trailing bytes after
  the serialized `Metadata` value.

### Schema

All maps (`SortedVecMap`) are serialized as standard serde maps (`count: u64`
followed by `count` `(key, value)` pairs) in ascending key order, making
serialization deterministic.

```text
Metadata:
  nodes: Map<u64, Node>                    # Sorted by inode number (u64)

Node:
  info: NodeInfo                           # Enum discriminant (u32) + payload
  mode: u16                                # POSIX st_mode (file type | perms)
  uid: u16                                 # Owner user ID
  gid: u16                                 # Owner group ID
  extended_attributes: Map<Bytes, Bytes>   # Sorted by key bytes

NodeInfo (u32 discriminant):
  0 => Directory:
    children: Map<Utf8String, u64>         # Sorted by name; value is child inode
  1 => File:                               # Unit struct (0 payload bytes)
  2 => Symlink:
    target: Utf8String                     # Symlink target path

Utf8String:
  len: u64                                 # Byte length
  bytes: [u8; len]                         # Valid UTF-8 bytes

Bytes:
  len: u64                                 # Byte length
  bytes: [u8; len]                         # Arbitrary raw bytes
```

### Invariants and Constraints

`Metadata::deserialize` validates the following invariants and returns
`MetadataError::FailedToDeserialize` if any are violated:

- **Root inode**: `ROOT_INODE_NUM` is `2` (matching ext4). Inode `2` must exist
  in `Metadata.nodes` and be a directory with `mode & S_IFMT == S_IFDIR`;
  Starnix fails to mount the bundle if inode `2` is missing or invalid.
- **File mode bits**: `mode` uses standard POSIX `st_mode` bit constants
  (`S_IFMT = 0xf000`):
  - `S_IFDIR = 0x4000` for `NodeInfo::Directory`
  - `S_IFREG = 0x8000` for `NodeInfo::File`
  - `S_IFLNK = 0xa000` for `NodeInfo::Symlink`
  The lower 12 bits store permission and special bits (for example, `0o755`,
  setuid/setgid/sticky). `Metadata::insert_*` asserts and
  `Metadata::deserialize` verifies that `mode & S_IFMT` matches the node
  variant.
- **Names, paths, and directory structure**:
  - Directory entry names and symlink targets must be valid UTF-8.
  - Directory entry names must be 1 to 255 bytes (`NAME_MAX`), must not be `.`
    or `..`, and must not contain `/` or `\0` (enforced by
    `Metadata::add_child` and verified by `Metadata::deserialize`). Starnix
    synthesizes `.` and `..` during `readdir`.
  - Symlink targets must be non-empty and must not contain `\0` (enforced by
    `Metadata::insert_symlink` and verified by `Metadata::deserialize`).
  - Every directory child inode number must exist in `Metadata.nodes`.
  - Directory entries must not target `ROOT_INODE_NUM`, hard-link a directory,
    or form a directory cycle (including cycles among unlinked directories).

### Additional Format Details

- **Extended attributes**:
  - Keys and values are arbitrary byte sequences (`FlyByteStr`, wire-compatible
    with `BTreeMap<Box<[u8]>, Box<[u8]>>`).
  - Each node writes its own copy of `extended_attributes` in `metadata.v1`. On
    deserialization, `Metadata::deserialize` deduplicates identical attribute
    maps in memory via reference counting (`Arc`).
- **Attributes not stored in `metadata.v1`**:
  - File sizes, block counts, link counts, and timestamps are not serialized.
  - For regular files, Starnix queries the content size lazily from the backing
    VMO (`GetBackingMemory` with `VmoFlags::READ`) on first access, caches the
    result, and reports `storage_size = content_size` and `link_count = 1`.
  - For directories and symlinks, Starnix uses placeholder values (`size = 1`,
    `blocks = 1`, `link_count = 1`).

## Mounting in Starnix

Starnix implements the `remote_bundle` filesystem in
[`//src/starnix/modules/remote_bundle/lib.rs`](/src/starnix/modules/remote_bundle/lib.rs)
(reporting `statfs` magic `0x626e646c`, ASCII `"bndl"`):

- Mounts are always read-only; write operations return `EPERM`, and remount
  reconfiguration preserves `RDONLY`.
- Container manifests (`.cml`) typically declare mounts relative to the
  container's `/pkg` directory (handled in
  [`//src/starnix/kernel/runner/src/mounts.rs`](/src/starnix/kernel/runner/src/mounts.rs)):

  ```text
  /:remote_bundle:data/system:nosuid,nodev,relatime
  ```

- `remote_bundle` is also registered in the Starnix filesystem registry
  ([`//src/starnix/modules/lib.rs`](/src/starnix/modules/lib.rs)) via
  `RemoteBundle::new_fs`, which resolves the source path in the container's
  incoming namespace.
- Regular file payloads are opened lazily on lookup (`fuchsia.io/Directory.Open`
  on `<inode_num>`) and read through a pager-backed read-only VMO. Executable
  mappings (`PROT_EXEC`) lazily duplicate the VMO and mark it executable using
  `VMEX_RESOURCE`.

## Related Code and Tooling

- **Schema crate**:
  [`//src/storage/ext4/lib/metadata/src/lib.rs`](/src/storage/ext4/lib/metadata/src/lib.rs)
  (`ext4_metadata`)
- **Bundle writer & ext4 extractor**:
  [`//src/storage/ext4/lib/ext4_extract/src/remote_bundle.rs`](/src/storage/ext4/lib/ext4_extract/src/remote_bundle.rs)
  and
  [`//src/storage/ext4/lib/ext4_extract/src/lib.rs`](/src/storage/ext4/lib/ext4_extract/src/lib.rs)
  (extracts raw or Android sparse ext4 images; regular files, directories, and
  symlinks only)
- **CLI and build rules**:
  [`//src/storage/ext4/bin/src/main.rs`](/src/storage/ext4/bin/src/main.rs)
  (`ext4_to_pkg`),
  [`//src/storage/ext4/ext4_to_pkg.gni`](/src/storage/ext4/ext4_to_pkg.gni), and
  [`//src/starnix/containers/debian/ext4_to_pkg.bzl`](/src/starnix/containers/debian/ext4_to_pkg.bzl)
- **Tarball / Docker image converter**:
  [`//src/starnix/tools/tar_to_pkg/src/lib.rs`](/src/starnix/tools/tar_to_pkg/src/lib.rs)
- **Container packaging & overrides**:
  [`//src/starnix/lib/starnix_container/src/remote_bundle.rs`](/src/starnix/lib/starnix_container/src/remote_bundle.rs)
- **Starnix filesystem consumer**:
  [`//src/starnix/modules/remote_bundle/lib.rs`](/src/starnix/modules/remote_bundle/lib.rs)
