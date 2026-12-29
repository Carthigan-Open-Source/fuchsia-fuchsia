# fs-verity Driver Paging

This document describes the architecture for paging fs-verity-enabled files in
Fxfs directly from the block mapping driver (`block_server` / `mapping`) rather
than servicing verified page faults through Fxfs.

## Motivation

fs-verity files are immutable once enabled and are commonly kept cached in large
numbers (for example, application archives and shared libraries). Servicing
their page faults through Fxfs carries two costs:

* **Latency and IPC hops**: Every page fault crosses Zircon -> Fxfs -> block
  driver -> Fxfs (decrypt + Merkle verify) -> Zircon.
* **Memory footprint in Fxfs**: Each cached `FxFile` carries a
  `PagedObjectHandle`, `DataObjectHandle`, dirty-page/flush state, an Fxfs pager
  VMO, and in-memory Merkle verification state.

Moving fs-verity reads into the block driver's direct pager lets the driver
read, decrypt, verify in place, and splice pages straight into the kernel pager
(`zx_pager_supply_pages`) while Fxfs retains only a compact read-only node
(`FxFsVerityFile`) and metadata cache.

## High-Level Architecture

```text
  Client / Starnix (mmap, zx::Stream, RemoteNode)
        │                                        ▲
        │ FIDL (Open, EnableVerity,              │ mmap / stream faults
        │ GetBackingMemory)                      ▼
        ▼                                  Zircon Kernel
  VFS (StreamIoConnection)                   │       ▲
        │                                    │       │ ZX_PAGER_VMO_READ /
        ▼            ZX_VMO_ZERO_CHILDREN    │       │ zx_pager_supply_pages
  Fxfs (FxFsVerityFile / ◀───────────────────┘       │ (bypasses Fxfs)
        FxRemoteVolume::RemoteVmo)                   │
        │                                            │
        │ MapperSession.CreateVmo                    │
        │ vmo-fifo: Payload(Fsverity) / CloseBlob    ▼
        └────────────────────────────────────▶ Block Driver (DirectPager)
                                                 ├─ mapping::Files (FileState)
                                                 ├─ mapping::fsverity
                                                 ├─ fxfs_crypto::Cipher
                                                 └─ fsverity-merkle::MerkleVerifier
                                                     │
                                                     ▼
                                               Storage Device
```

Once a verified file is registered, Fxfs is off the read data path. Fxfs still
tracks child VMO lifetimes via `ZX_VMO_ZERO_CHILDREN` on its own pager port
(`Pager::register_external_vmo`) so `NodeCache` / `RemoteVmoCache` eviction and
open-count management continue to work without Fxfs handling read packets.

## On-Disk Format

Enabling fs-verity marks the file immutable by replacing the `AttributeId::DATA`
object value with `ObjectValue::VerifiedAttribute` and writing the Merkle tree
and descriptor to `AttributeId::FSVERITY_MERKLE` (attribute ID `2`):

* **Merkle tree levels**: Each non-root level is written from top down to the
  leaf digest layer and padded to a `BLOCK_SIZE` (4 KiB) boundary. Levels are
  omitted when the file is at most one block.
* **Trailing descriptor block**: A final `BLOCK_SIZE` block starting with the
  256-byte `FsVerityDescriptorRaw` header recording version (`1`), hash
  algorithm (`SHA-256` or `SHA-512`), block size, salt, `file_size`, and the
  expected root digest. This matches the F2FS on-disk fs-verity layout
  (`FsverityMetadata::F2fs(0..metadata_size)`).
* **Encryption**: For encrypted files using an Fxfs volume data key
  (`FxfsCipher`), `AttributeId::DATA` is encrypted with attribute ID `0` and
  `AttributeId::FSVERITY_MERKLE` is encrypted with the same 32-byte key using
  attribute ID `2` (`FSVERITY_MERKLE_ATTRIBUTE_ID`) in the upper 64 bits of the
  AES-XTS tweak and the 512-byte sector index (`file_offset / SECTOR_SIZE`)
  within the Merkle attribute in the lower 64 bits.

## Registration and Mapping Protocol

`DriverPagerImpl` maintains a direct-pager `fuchsia.storage.block/MapperSession`
(opened with no port or delivery queue) and a shared 512 KiB `vmo-fifo`
command/payload VMO (`RawMappingCommand`).

### Fxfs Side (`DriverPagerImpl`)

1. `DataObjectHandle::fsverity_driver_info` collects sorted data extents, sorted
   `AttributeId::FSVERITY_MERKLE` extents, byte lengths, and (if encrypted) the
   unwrapped 64-byte `FxfsCipher` key (`FsverityDriverInfo`, zeroized on drop)
   without populating `KeyManager` or loading the Merkle tree into Fxfs memory.
2. `DriverPagerImpl::register_fsverity_file` converts Fxfs extents into
   `mapping::Extents` (inserting explicit sparse `None` hole descriptors up to
   the block-aligned size), calls `MapperSession.CreateVmo`, and strips
   `ZX_RIGHT_WRITE` from the returned parent VMO so neither VFS streams nor
   `GetBackingMemory` clones can mutate verified pages.
3. The encoded data extents, metadata extents, and optional 64-byte key are
   serialized via `fxfs_serialization` into the mapping FIFO payload as
   `MappingPayload::Fsverity`.
4. **Eligibility, edge cases, and limits**:
   * **Empty (0-byte) files** skip driver registration (`NO_MAPPER_KEY`) and use
     a plain read-only zero-size VMO.
   * **No Fxfs-side verification fallback**: Read-side Merkle verification has
     been removed from `DataObjectHandle`, so non-empty verified files require
     driver paging. Opening or calling `enable_verity` returns
     `ZX_ERR_NOT_SUPPORTED` if the block device does not expose
     `fuchsia.storage.block/Mapper`, the filesystem block size is not 4 KiB,
     the file uses fscrypt/inline encryption or an unsupported key type rather
     than a single `FxfsCipher` key, the on-disk metadata is legacy
     `FsverityMetadata::Internal` or non-zero-offset
     `FsverityMetadata::F2fs(start..end)`, or the metadata/extents exceed the
     limits below.
   * Metadata size is bounded by `MAX_FSVERITY_METADATA_SIZE` (128 MiB), and a
     single serialized registration payload is bounded by
     `MAX_MAPPING_PAYLOAD_SIZE` (256 KiB: the 512 KiB `MAPPING_VMO_SIZE`
     reserves 8 KiB for headers and the 256 24-byte command slots, leaving a
     504 KiB payload region managed by a buddy allocator (`PayloadAllocator`)
     whose largest single power-of-two block (`max_allocation_size()`) is
     256 KiB).

### Driver Side (`mapping` and `block_server`)

1. `process_mapping_command` decodes the extents and optional encryption key and
   immediately scrubs the key bytes from the shared mapping FIFO VMO.
2. It registers a `FileEntry` in `FileState::Loading` (guarded by
   `LoadingFileGuard`) and launches `mapping::fsverity::read_fsverity_metadata`
   asynchronously:
   * Reads `AttributeId::FSVERITY_MERKLE` blocks from the block service and
     decrypts them if a cipher is present.
   * `decode_fsverity_metadata` parses the trailing `FsVerityDescriptor`,
     verifies `descriptor.file_size() == stored_size`, compacts the leaf digest
     layer in place within the metadata buffer to avoid doubling peak heap
     usage, and recomputes the Merkle root from the leaf digests
     (`MerkleVerifier::validate_root`) to authenticate the leaf layer against
     the descriptor's root digest.
   * On success, transitions the entry to `FileState::Loaded` with
     `Transform::Fsverity { cipher, verifier }` and drains any page requests
     that arrived while loading.
   * On error, transitions the entry to `FileState::Failed(status)` (`ZX_ERR_IO`
     for storage read failures, `ZX_ERR_IO_DATA_INTEGRITY` for invalid or
     corrupted metadata) so queued and subsequent faults fail immediately rather
     than hanging until close.

## Page-Fault Path and Error Handling

1. Zircon delivers `ZX_PAGER_VMO_READ` packets directly to `DirectPager`'s port.
2. `DirectPager` allocates transfer buffers from a pooled `BufferAllocator`
   (`TRANSFER_BUFFER_POOL_SIZE`) rather than creating a VMO per fault, and
   implements `PageRequest::precommit` so VMAR page-table commits overlap with
   block DMA.
3. `mapping::File::read_range` coalesces contiguous extent reads (including
   contiguous encrypted extents when `Extents::has_sparse` permits, while
   zero-filling sparse holes), decrypts into the mapped transfer buffer
   (`maybe_decrypt`), and verifies each block in place via
   `MerkleVerifier::verify` over `PtrByteSlice` (passing raw pointers directly
   to BoringSSL's `SHA256_*`/`SHA512_*` routines without minting `&[u8]`
   references, with stack-allocated digests and pre-padded salt to avoid
   per-block heap allocations).
4. Verified pages are spliced into the pager VMO via `zx_pager_supply_pages`.
5. On error, `PageRequest::set_failure_status` records `ZX_ERR_IO` for block I/O
   or decryption failures and `ZX_ERR_IO_DATA_INTEGRITY` for Merkle verification
   mismatches. When `DirectPageRequest` drops with uncommitted ranges, it calls
   `zx_pager_op_range(ZX_PAGER_OP_FAIL)` mapped through
   `map_pager_failure_status` (preserving `ZX_ERR_IO_DATA_INTEGRITY` and falling
   back to `ZX_ERR_IO` for status codes Zircon does not accept).

## Fxfs Node Lifecycle (`FxFsVerityFile` and `FxRemoteVolume`)

* **`FxFsVerityFile`**: A compact read-only `FxNode` storing
  `StoreObjectHandle<FxVolume>`, `mapper_key`, `open_count` (packing
  `TO_BE_PURGED` and `IS_TEMPORARILY_IN_GRAVEYARD` flags), `size`, the
  read-only driver `zx::Vmo`, a lazy `PagerPacketReceiverRegistration`, and a
  lazy `OnceLock` descriptor cache (`VerificationOptions` and root hash).
* **Remote volumes (`FxRemoteVolume`)**: `RemoteVmo` switches between
  `RemoteVmoBacking::Paged` and `RemoteVmoBacking::Verity` so verified files on
  remote volumes use the same driver-paged VMO path.
* **VFS stream options**: `GetVmo::stream_options` strips `MODE_WRITE` and
  `MODE_APPEND` for read-only driver VMOs so connections holding `WRITE_BYTES`
  or `FILE_APPEND` (for example, connections opened with `PERM_WRITABLE` to
  update xattrs or request writable `VmoFlags::PRIVATE_CLONE` VMOs via
  `GetBackingMemory`, or writable connections handed off across `EnableVerity`
  with preserved `FileOptions`) can still construct a `zx::Stream` over a
  non-writable parent VMO.
* **Batched unregistration**: Dropping `FxFsVerityFile` or
  `RemoteVmoBacking::Verity` sends `mapper_key` over an unbounded channel to a
  single background task in `DriverPagerImpl` that batches
  `MappingCommand::CloseBlob` pushes under one sender lock (avoiding per-file
  task spawns during cache eviction or volume unmount). On `CloseBlob`, the
  driver drops queued requests, detaches the VMO (`DirectPager::close_vmo` ->
  `zx_pager_detach_vmo`), and removes the entry upon `ZX_PAGER_VMO_COMPLETE`.

## Enabling Verity on an Open File (`enable_verity`)

Because switching paging from Fxfs to the block driver replaces the file's
backing VMO rather than transitioning the existing VMO in place, our
implementation is more restrictive than Linux: while Linux allows enabling
fs-verity on a file with active read-only memory mappings, Fxfs rejects
`enable_verity` with `ZX_ERR_UNAVAILABLE` if the file has active child VMOs
(from `GetBackingMemory` / memory mappings) or another `EnableVerity` call is
already in progress.

Transitioning a mutable `FxFile` (or `RemoteVmoBacking::Paged`) into a
driver-paged verified node must prevent races with concurrent opens, active
mappings, flushes, page-ins, unlinks, and stale pre-verity handles:

1. **Client cache invalidation (Starnix)**: `RemoteNode::enable_fsverity` drops
   cached pre-verity VMOs (held under a `LockDepMutex`) *before* sending the
   `EnableVerity` FIDL request. This closes unmapped cached clones synchronously
   before Fxfs checks for active mappings and ensures later mappings fetch the
   switched driver VMO.
2. **Exclusive transition claim and barrier**: Fxfs rejects already-verified
   files (`ALREADY_EXISTS`) and atomically sets `VERITY_TRANSITION` (returning
   `UNAVAILABLE` if another transition is already active). Concurrent openers
   seeing `VERITY_TRANSITION` wait on a per-volume `event_listener::Event`
   (releasing `FxRemoteVolume`'s read lock while waiting) and retry lookup once
   notified, while `GetBackingMemory` and new pager requests fail with
   `ZX_ERR_BAD_STATE`. `PagedObjectHandle::enable_verity` then marks the handle
   read-only, checks `vmo.info().num_children > 0` (`UNAVAILABLE`), acquires
   `truncate_guard` to flush dirty data and drain concurrent flushes/truncates,
   drains in-flight page-ins via `Pager::page_in_barrier()`, and re-checks
   `num_children > 0`.
3. **Prepare before commit**: `DataObjectHandle::enable_verity_with_driver_info`
   marks `DataObjectState::VerityStarted`, flushes any previously tombstoned
   Merkle attribute from the graveyard, writes `AttributeId::FSVERITY_MERKLE`
   and `ObjectValue::VerifiedAttribute` into an uncommitted transaction,
   extracts `FsverityDriverInfo` from that transaction, and runs the async
   `prepare` callback to register the replacement `FxFsVerityFile` (or
   `RemoteVmo`) with `DriverPagerImpl` *before* committing. Any error or
   cancellation aborts the transaction, unregisters the new VMO on drop, clears
   `VERITY_TRANSITION`, and wakes waiting openers.
4. **Atomic commit handoff**: Inside `Transaction::commit_with_callback` (while
   holding the object write lock so concurrent `unlink` / `rename` callbacks
   cannot race), Fxfs transfers `IS_UNNAMED_TEMPORARY` / `TO_BE_PURGED` flags,
   swaps `NodeCache` (or `RemoteVmoCache`), evicts `DirentCache`, and calls
   `detach_vmo` on the obsolete Fxfs pager VMO so any stale handle faults fail
   immediately with `ZX_ERR_BAD_STATE`.
5. **VFS connection handoff and client stream refresh**: `File::enable_verity`
   returns `Ok(Some(ReplacementConnection))` (`StreamIoConnection::replacement`),
   which transfers the live `FileRequestStream` (preserving `FileOptions` and
   seek offset) to the new verified node and drops the old `FxFile` immediately.
   Because step 4 detaches the pre-verity Fxfs pager VMO (`ZX_ERR_BAD_STATE`),
   any `fuchsia.io/File` client that caches the `zx::Stream` obtained at open
   must refresh it via `File::Describe` (or reopen the file) after
   `EnableVerity` so subsequent stream reads do not fault on the detached VMO
   (for example, `sync_io_client::RemoteIo` refreshes its cached stream via
   `File::Describe`).
