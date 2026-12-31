# Fxfs

**Fxfs** ([`/src/storage/fxfs`][fxfs-src]) is Fuchsia's default persistent,
log-structured, multi-volume filesystem written in Rust. See
[RFC-0136: Fxfs][rfc-0136] and
[RFC-0157: Fxfs encryption and multi-volume support][rfc-0157] for the
foundational design goals.

Unlike traditional single-volume filesystems that require a separate partition
or volume manager (such as [FVM][fvm-section]) for each mount point and a
separate block-layer encryption stack (such as [zxcrypt][zxcrypt-doc]), a single
Fxfs container hosts multiple independently managed and encrypted volumes over
one shared storage pool.

## Architecture {#architecture}

Fxfs is built around a few core design elements:

* **Log-structured merge (LSM) trees and journaling**: Metadata mutations are
  logged sequentially to a journal and flushed into immutable persistent layer
  files that are compacted in the background. Sequential batch writes reduce
  write amplification on flash storage and simplify crash recovery and format
  migrations.
* **Object stores**: Key-value stores implemented on top of an LSM tree that
  form the foundational building blocks of Fxfs. Fxfs consists of several
  object stores:
  * The **root-parent store**, which exists only in memory (bootstrapped from
    and serialized back into the A/B superblocks) and holds the journal, the
    root store's metadata and persistent layer files, and the root-parent
    graveyard.
  * The **root store**, which holds the A/B superblock objects, the allocator
    (its metadata and persistent layers), the volume directory, and each child
    store's metadata and persistent layer files.
  * Zero or more **child stores**, each representing a logical volume.
* **Objects as a reusable concept**: Object stores contain file-like objects
  with streams of extents (attributes). Fxfs uses objects to represent almost
  all of its own internal data structures, including the journal (a file in the
  root-parent store) and LSM tree persistent layers (objects in the parent
  store of the object store).
* **Minimal fixed-location structures**: Only the first extent of each A/B
  superblock lives at a fixed device offset. Additional superblock extents and
  all other data structures live at dynamically allocated device offsets,
  enabling layout flexibility and format evolution.
* **First-class support for format evolution**: All metadata records are
  versioned and can be upgraded during regular usage (when LSM trees are
  compacted), allowing Fxfs's on-disk format to evolve over time.
* **Built-in per-volume encryption**: Each encrypted volume maintains its own
  keys wrapped and unwrapped via a caller-supplied
  [`fuchsia.fxfs.Crypt`][fxfs-fidl] service. File data and volume metadata
  (including filenames, sizes, and timestamps) are encrypted. Volumes can be
  enumerated, queried for space limits, and removed without possessing their
  encryption keys.
* **Quotas and space sharing**: All volumes draw from a single extent allocator
  so free space is dynamically shared. Callers can bound a volume's storage
  footprint via [`fuchsia.fs.startup.Volume`][startup-fidl] and manage
  per-directory project quotas and user/group usage tracking via
  [`fuchsia.fxfs.Quota`][fxfs-fidl].
* **Demand paging and Zircon streams**: Fxfs serves regular files via
  pager-backed VMOs and returns Zircon [streams][stream-doc] (`zx::Stream`) on
  open so clients can perform reads, writes, and `mmap` with minimal FIDL IPC
  overhead.

## System volumes managed by fshost {#system-volumes}

In standard Fuchsia configurations, [`fshost`][fshost-doc] runs Fxfs as its
static `#fxfs` child component to host the `blob` ([Fxblob][fxblob-doc]),
`unencrypted`, `data`, and optional caller-managed volumes. See
[Fshost][fshost-doc] for the volume layout, key management, and routing
details.

## Running Fxfs as a component {#component-interface}

Fxfs runs as a multi-volume filesystem component ([`fxfs.cml`][fxfs-cml])
implementing the standard multi-volume component contract described in
[Single-Volume vs. Multi-Volume Filesystems][multi-volume-section] and
[Launching Filesystems on Fuchsia][launching-doc]. Fxfs adds the following
container-specific capabilities and behaviors:

* **Container services**: Exposes `/debug` and the [`fuchsia.fxfs`][fxfs-fidl]
  protocols `Debug`, `ProfileManager`, and `VolumeInstaller`.
* **Fxfs-specific per-volume services**: Under `/svc/` in each volume's
  outgoing directory, exposes `fuchsia.fxfs.Quota`,
  `fuchsia.fxfs.FileBackedVolumeProvider`, and the filesystem-wide
  `fuchsia.fxfs.Debug` service (operations on it affect the whole container).
  Volumes mounted with `MountOptions.as_blob = true` ([Fxblob][fxblob-doc])
  also expose `fuchsia.fxfs.BlobCreator`,
  `fuchsia.storage.mapping.MappingProvider`, and `fuchsia.storage.block.Mapper`.
* **Shutdown behavior**: Calling `Shutdown` on the component's
  `fuchsia.fs.Admin` stops the running filesystem instance -- unmounting and
  locking all volumes, closing the filesystem, removing `/volumes` and `/debug`,
  and returning the component to its stopped state -- rather than exiting the
  Fxfs component process itself. Closing all open handles to an individual
  volume also triggers an automatic unmount of that volume.
* **Remote volume serving**: For clients that serve volume metadata in-process,
  supports `Volumes.CreateRemote` and `Volume.MountRemote` backed by
  [`fuchsia.fxfs.RemoteVolume`][fxfs-fidl].

See [`startup.fidl`][startup-fidl] and [`fxfs.fidl`][fxfs-fidl] for full
protocol definitions, options, and error behavior. For guidance on crash-safe
file updates and data migrations on Fxfs and other Fuchsia filesystems, see
[Atomic file updates and safe migrations][atomic-updates-doc].

<!-- Reference links -->

[atomic-updates-doc]: /docs/development/storage/atomic-updates-and-migrations.md

[fxfs-src]: /src/storage/fxfs
[fxfs-cml]: /src/storage/fxfs/meta/fxfs.cml
[fxfs-fidl]: /src/storage/fxfs/fidl/fuchsia.fxfs/fxfs.fidl
[startup-fidl]: /src/storage/fidl/fuchsia.fs.startup/startup.fidl
[rfc-0136]: /docs/contribute/governance/rfcs/0136_fxfs.md
[rfc-0157]: /docs/contribute/governance/rfcs/0157_fxfs_encryption_and_multi_volume_support.md
[fshost-doc]: /docs/concepts/filesystems/fshost.md
[fxblob-doc]: /docs/concepts/filesystems/fxblob.md
[zxcrypt-doc]: /docs/concepts/filesystems/zxcrypt.md
[multi-volume-section]: /docs/concepts/filesystems/filesystems.md#multi-volume
[fvm-section]: /docs/concepts/filesystems/filesystems.md#fvm
[stream-doc]: /docs/reference/kernel_objects/stream.md
[launching-doc]: /src/storage/docs/launching.md
