# Fshost

`fshost` ([`/src/storage/fshost`][fshost-src]) is the `/bootstrap` component
that discovers block devices, manages Fuchsia's componentized storage stack, and
exposes filesystems, volumes, and block devices to the rest of the system.

Under Fuchsia's componentized storage architecture, partition managers, volume
managers, encryption services, and filesystems run as isolated userspace
components controlled over FIDL. During boot, `fshost` watches block
devices from boot drivers, launches the GUID Partition Table (GPT) manager when
configured, brings up the system storage container (Fxfs or FVM), unlocks and
mounts `blob` and `data`, and fulfills queued capability requests from
`pkg-cache` and other consumers.

## Role in the system topology {#role-in-the-system-topology}

`fshost` runs under `/bootstrap` (`fuchsia-boot:///fshost#meta/fshost.cm`) as a
critical component with `on_terminate: "reboot"`:

* If `fshost` exits unexpectedly, Component Manager immediately reboots.
* Once `blob` or `data` mounts, `fshost` watches the volume's root directory
  handle; if either closes unexpectedly, `fshost` files a fatal crash report via
  `fuchsia.feedback.CrashReporter`, tears down its services and mounted
  filesystems, and exits so Component Manager reboots the system.

## Block device discovery and matching {#block-device-discovery-and-matching}

Boot storage drivers under `#boot-drivers` publish
[`fuchsia.hardware.block.volume.Service`][volume-service-fidl] instances
containing a `volume` member ([`fuchsia.storage.block.Block`][block-fidl]) and
an optional `token` member for topology queries. `fshost` watches this service
directory and, when it starts a GPT component (`gpt2`), adds its
[`fuchsia.storage.partitions.PartitionService`][partitions-fidl] directory as an
additional watch source so GPT partitions flow through the same pipeline.

To keep unauthenticated removable media from matching as system storage,
`fshost` filters out devices reporting `DeviceFlag::REMOVABLE` in `BlockInfo` or
connected over USB, USB peripheral, or SDIO buses via
`fuchsia.driver.token.NodeBusTopology`. Each discovered device is inspected for
partition label, type GUID, and [magic headers][format-rs], then matched in
order:

1. **System container matcher**: Matches the main Fxfs (`fxfs_blob = true`,
   default) or FVM (`fxfs_blob = false`) container. When `ramdisk_image` is
   enabled, this binds only the boot ramdisk container while a companion
   recovery matcher registers the physical on-disk container without mounting
   its volumes.
2. **GPT matcher**: Matches the primary non-removable disk (or all non-removable
   GPT disks when `gpt_all` is enabled) and starts a dynamic `gpt2` component.
3. **Board-configured matchers**: Match `(parent, label)` entries from
   `/boot/config/fshost` and publish them under `/block` (see
   [Routing a storage partition to a component][partition-routing]).
4. **Fallback publisher matcher**: Publishes remaining unmatched driver block
   devices sequentially under `/block` (such as
   `/block/000/fuchsia.storage.block.Block`).

In `eng` builds, `fshost` also publishes every discovered block device into
`debug_block` (with `source` and `bus_path` metadata) for tools such as `lsblk`.

## Componentized storage stack {#componentized-storage-stack}

`fshost` manages storage components using
[`fuchsia.fs.startup.Startup`][startup-fidl], `fuchsia.fs.startup.Volumes`,
`fuchsia.fs.startup.Volume`, and [`fuchsia.fs.Admin`][admin-fidl]:

```none {:.devsite-disable-click-to-copy}
#boot-drivers (NVMe / UFS / SDMMC / Virtio / ...)
  |  fuchsia.hardware.block.volume.Service
  v
/bootstrap/fshost
  +-- #fs-collection:gpt2-*    --> PartitionService, PartitionsManager/Admin
  +-- #fxfs (default)          --> volumes: blob (Fxblob), unencrypted, data,
  |                                         optional starnix (caller Crypt)
  +-- #fxfs-crypt:fxfs-crypt.* --> software Crypt service for Fxfs data
  +-- #fvm2 (FVM builds)       --> integrated zxcrypt; child collections:
  |     +-- #blobfs-collection --> blobfs
  |     +-- #fs-collection     --> data (minfs or f2fs)
  +-- #tmpfs (memfs)           --> /tmp
```

* **GPT (`gpt2`, [`/src/storage/gpt/component`][gpt-component-src])**: Runs as a
  dynamic child in `#fs-collection`. Serves one `PartitionService` instance per
  partition, opens direct passthrough block sessions (`OffsetMap`) when
  possible, merges `super` and `userdata` into a logical `super_and_userdata`
  overlay when `merge_super_and_userdata` is set, and exposes
  `PartitionsManager` and `PartitionsAdmin` for transactional updates and table
  resets.
* **[Fxfs][fxfs-doc] (`#fxfs`, [`/src/storage/fxfs`][fxfs-src], default)**:
  Static child hosting:
  * `blob` ([Fxblob][fxblob-doc]): Immutable Merkle-verified blobs exposed as
    `blob`, `blob-exec`, `fuchsia.fxfs.BlobCreator`,
    `fuchsia.storage.mapping.MappingProvider`, and
    `fuchsia.storage.block.Mapper`. On boot, `fshost` also installs any pending
    `blob-image` volume via `VolumeInstaller`.
  * `unencrypted`: Stores wrapped data keys (`keys/keymint.0` for `keymint`, or
    `keys/fxfs-data` for `tee`, `tee-transitional`, `tee-opportunistic`, and
    `null`).
  * `data`: Software-encrypted via a transient [`fxfs-crypt`][fxfs-crypt-src]
    child in `#fxfs-crypt`. On first boot or reformat, `fshost` creates
    `unencrypted`, wraps new keys, starts `fxfs-crypt`, and creates/mounts
    `data` via `Volumes.Create`. On subsequent boots, `fshost` unwraps keys,
    starts `fxfs-crypt`, optionally verifies `unencrypted` and `data`
    (`check_filesystems`), and mounts `data` via `Volume.Mount` -- reformatting
    if keys are missing or corrupt, or panicking to reboot if KeyMint itself is
    unavailable.
  * Inline encryption and Starnix: `fxfs-crypt` and `data` always use software
    encryption. Setting `inline_crypto` enables `inline_crypto_enabled` and
    `barriers_enabled` on `#fxfs`, directing Fxfs to use write barriers for
    journal ordering and stop computing checksums or storing them in the
    journal. Hardware inline encryption
    (`fuchsia.hardware.inlineencryption.Device`) is used by
    `fscrypt`-configured volumes such as the optional Starnix volume
    (`fuchsia.fshost.StarnixVolumeProvider`, mounted with a caller-supplied
    `fuchsia.fxfs.Crypt`).
  * `provision_fxfs`: Calls [`FxfsProvisioner`][fxfs-provisioner-fidl] on
    `super_and_userdata` boards to format Fxfs before mounting (panicking to
    reboot on failure).
* **FVM (`#fvm2`, [`/src/storage/fvm`][fvm-src], `fxfs_blob = false`)**: Static
  child for legacy FVM-based configurations, running [BlobFS][blobfs-doc] and
  `data` ([MinFS][minfs-doc] or F2FS) filesystems in `#blobfs-collection` and
  `#fs-collection`, with integrated [zxcrypt][zxcrypt-doc] encryption paired
  with `fshost`'s in-process [`zxcrypt-crypt`][zxcrypt-crypt-src] library.
* **MemFS (`#tmpfs`, [`/src/storage/memfs`][memfs-src])**: Static child backing
  the `tmp` directory capability.

## Exposed capabilities and pipelining {#exposed-capabilities-and-pipelining}

`fshost` exposes mounted filesystem directories (such as `blob`, `data`, and
`tmp`), partition and volume management services, and administrative protocols
to `/bootstrap` and the rest of the component topology. Because the exact set
of exposed capabilities varies by build and storage configuration, see the
component manifests in [`/src/storage/fshost/meta`][fshost-meta] (such as
[`base_fshost.cml`][base-fshost-cml] and
[`fshost.bootstrap_shard.cml`][fshost-bootstrap-shard]) for the current list.

Consumers connect immediately without polling: `fshost` queues requests on
`blob`, `blob-exec`, `data`, and blob protocols until their volumes mount;
queues `PartitionService`, `PartitionsManager`, and `PartitionsAdmin` until
`gpt2` starts (or closes them if no GPT is present); queues its internal
`system_gpt` service instance backing `inlineencryption.Device`; and stages
board-configured `/block/<device>` directories until matched.

## Configuration {#configuration}

[Software Assembly][assembly-storage] configures `fshost` through three inputs:

* **Structured configuration capabilities** ([`config.cml`][fshost-config-cml]):
  Controls storage stack selection, partition and volume policies, encryption
  and integrity behavior, volume size limits, and recovery or debugging modes.
  See [`config.cml`][fshost-config-cml] for the current list of options.
* **`/boot/config/fshost`**: Board `BlockDeviceConfig` list
  ([`config/src/lib.rs`][fshost-block-config-rs]) mapping `(parent, label)`
  pairs to `/block` paths.
* **`/boot/config/zxcrypt`**: Selects the data key policy (`keymint`, `tee`,
  `tee-transitional`, `tee-opportunistic`, or `null`) for both Fxfs and zxcrypt.

## Ramdisk and recovery {#ramdisk-and-recovery}

When `ramdisk_image` is `true`, `fshost` reads and zstd-decompresses
`ZBI_TYPE_STORAGE_RAMDISK` from `fuchsia.boot.Items`, serves it as an
in-process ramdisk block device, and mounts `blob` and `data` from RAM. It
simultaneously binds the physical on-disk container without mounting its
volumes so recovery clients can use [`fuchsia.fshost.Recovery`][fshost-fidl] to
reset GPT partitions, write files into physical `data`, format/mount the
on-disk Fxfs `blob` volume, or stage and install `blob-image` updates.
`Admin.ShredDataVolume` supports online and offline shredding for Fxfs and
encrypted FVM/`minfs`, returning `ZX_ERR_NOT_SUPPORTED` if `no_zxcrypt` is set
on a non-Fxfs data filesystem.

## Lifecycle and shutdown {#lifecycle-and-shutdown}

`fshost` opts into Component Manager stop notifications
(`lifecycle: { stop_event: "notify" }`) and uses capability dependency edges
(`fs-collection.shutdown-order` and `bootstrap.devfs`) to enforce shutdown order:

1. Component Manager stops components running out of filesystems first.
2. `fshost` stops accepting new export connections, then cleanly unmounts and
   shuts down `blob`, `data`, `#fxfs` or `#fvm2`, other dynamic filesystems, and
   `gpt2`.
3. `fshost` completes its lifecycle stop response so Component Manager can stop
   `#devfs` and boot storage drivers afterward.

<!-- Reference links -->

[fshost-src]: /src/storage/fshost
[fshost-meta]: /src/storage/fshost/meta
[fshost-config-cml]: /src/storage/fshost/meta/config.cml
[fshost-block-config-rs]: /src/storage/fshost/config/src/lib.rs
[base-fshost-cml]: /src/storage/fshost/meta/base_fshost.cml
[fshost-bootstrap-shard]: /src/storage/fshost/meta/fshost.bootstrap_shard.cml
[assembly-storage]: /src/lib/assembly/platform_configuration/src/subsystems/storage.rs
[volume-service-fidl]: /sdk/fidl/fuchsia.hardware.block.volume/volume.fidl
[block-fidl]: /sdk/fidl/fuchsia.storage.block/block.fidl
[partitions-fidl]: /sdk/fidl/fuchsia.storage.partitions/partitions.fidl
[startup-fidl]: /src/storage/fidl/fuchsia.fs.startup/startup.fidl
[admin-fidl]: /sdk/fidl/fuchsia.fs/admin.fidl
[fshost-fidl]: /sdk/fidl/fuchsia.fshost/fshost.fidl
[fxfs-provisioner-fidl]: /src/storage/fshost/src/fxfsprovisioner.fidl
[format-rs]: /src/storage/lib/fs_management/rust/src/format.rs
[gpt-component-src]: /src/storage/gpt/component
[fxfs-src]: /src/storage/fxfs
[fxfs-crypt-src]: /src/storage/crypt/fxfs
[fvm-src]: /src/storage/fvm
[zxcrypt-crypt-src]: /src/storage/crypt/zxcrypt
[memfs-src]: /src/storage/memfs
[fxfs-doc]: /docs/concepts/filesystems/fxfs.md
[fxblob-doc]: /docs/concepts/filesystems/fxblob.md
[blobfs-doc]: /docs/concepts/filesystems/blobfs.md
[minfs-doc]: /docs/concepts/filesystems/minfs.md
[zxcrypt-doc]: /docs/concepts/filesystems/zxcrypt.md
[partition-routing]: /docs/development/storage/storage-partition-routing.md
