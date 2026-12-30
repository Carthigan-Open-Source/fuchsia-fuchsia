# Out-of-process Fxfs Volumes

This document describes the design of out-of-process ("external" or "remote") Fxfs volumes, the
major alternatives considered, and decisions made during iteration. Readers should be familiar with
[Fxfs](/docs/concepts/filesystems/fxfs.md) and its LSM-tree and journaling architecture.

> **Implementation Status:** Core server mounting, layer vending, `transaction_fifo`, V68 format
> splits, inline `Purge`, `SyncMode`/`syncfs`, FIFO journal headroom, per-object draining,
> `GetVerityDescriptor`, and `TakeModified` are implemented in Fxfs. Remaining server validation,
> hardening, and quota reconciliation are tracked in `https://fxbug.dev/581829884` and
> `https://fxbug.dev/562121082`, and client-side write support in
> [`//src/storage/fxfs/remote_volume`](/src/storage/fxfs/remote_volume) (currently read-only) is
> tracked in `https://fxbug.dev/570053552`.

## Motivation

Handling filesystem operations over `fuchsia.io` FIDL between a client such as Starnix and Fxfs adds
IPC overhead to every metadata operation. Metadata-heavy workloads -- such as path traversal,
`stat`, `open`, and symlink resolution (where each symlink hop requires a FIDL round-trip) -- are
disproportionately affected.

Running an Fxfs volume in-process inside the client avoids IPC on metadata reads and writes while
keeping disk access, writeback, compaction, and multi-volume isolation in Fxfs. Secondary benefits
include consolidating duplicated metadata caches into the client and laying groundwork for stronger
volume isolation in the future.

## Principles and Goals

Three principles guide the rest of the design:

1. **The external volume must not have direct disk access.** Direct block access would allow a
   compromised volume to read or corrupt data belonging to other volumes.
2. **Fxfs does not trust the external volume.** Beyond standard untrusted-peer defenses (validating
   input, copying safely out of shared memory), Fxfs must avoid blocking indefinitely on the
   external volume, which would present a denial-of-service vector.
3. **Latency for metadata operations should improve; data operations should not regress.** We expect
   improvements for metadata operations (`open`, `stat`, `rename`, etc.) and no change for data I/O,
   making an exception for rare, already-expensive calls such as `fsync`.

**Goals:** POSIX compliance (passing Linux and Android test suites), lower metadata latency, and
modularity -- isolating client integration behind the `SyncIo` / `SyncIoDirectory` boundary in
[`//src/storage/fxfs/remote_volume`](/src/storage/fxfs/remote_volume) without invasive changes to
Starnix.

**Non-goals:** Identical semantics to in-process Fxfs volumes. We accept two minor, POSIX-compliant
behavioral divergences (lazy `st_blocks` updates and deferred `mmap` timestamp updates) to avoid
cross-process synchronization.

## Architecture

At a high level, the client maintains its own copy of the volume's LSM tree and handles metadata
operations directly in-process via [`remote_volume`](/src/storage/fxfs/remote_volume), bypassing
`fuchsia.io` and the Rust VFS.

```text
  Regular Volume (in Fxfs)                  Remote Volume (in client, e.g. Starnix)
  ────────────────────────                  ───────────────────────────────────────
  VFS (fuchsia.io FIDL)                     SyncIo (direct calls from Starnix)
         │                                                 │
         ▼                                                 ▼
    FxNode / ObjectHandle                      LocalFxIo / RemoteFile
         │                                                 │
         ▼                                                 ▼
    ObjectStore                                     RemoteObjectStore
       │        │                                      │        │
  Read │        │ Commit                          Read │        │ Commit
       ▼        ▼                                      ▼        ▼
  ┌─────────┐ ┌─────────┐                         ┌─────────┐ ┌────────────────┐
  │LSM Tree │◄┤ Journal │ (shared across          │LSM Tree │◄┤Transaction FIFO│
  │(layers) │ │         │  all stores)            │(layers) │ │ (shared VMO)   │
  └─────────┘ └─────────┘                         └─────────┘ └────────────────┘
                                                       ▲               │
                                          WatchLayers  │               │ Stream
                                          (on compact) │               │ mutations
                                                       │               ▼
                                                ┌──────────────────────────────┐
                                                │   Fxfs (separate process)    │
                                                │  journal, compaction, pager  │
                                                └──────────────────────────────┘
```

Because the client has no block-device access, Fxfs continues to own:

* **File data I/O and writeback:** Fxfs owns the pager-backed VMOs (or delegates fs-verity paging to
  the block driver; see [fs-verity Driver Paging](/src/storage/docs/fsverity.md)) and periodically
  flushes dirty pages.
* **Object store flushing and compaction:** Fxfs serializes mutable layers to persistent layer files
  and publishes updated layer stacks to the client.
* **Extent allocation, trimming, and graveyard reclamation:** All allocator and extent mutations
  remain inside Fxfs.

Metadata writes flow in one direction -- from the client to Fxfs -- through a shared-memory
**transaction FIFO** ([`//src/storage/fxfs/transaction_fifo`](/src/storage/fxfs/transaction_fifo)).
Fxfs drains mutations asynchronously, validates them, and commits them to the journal and to Fxfs's
own copy of the LSM tree. Keeping those two LSM trees in sync without cross-process locking is the
central challenge of this architecture.

## Reading Metadata and Layer Files

Persistent LSM layers are regular immutable files in Fxfs's root store, exposed to the client as
read-only pager-backed VMOs via `Volume.MountRemote`
([`startup.fidl`](/src/storage/fidl/fuchsia.fs.startup/startup.fidl)) and
`RemoteVolume.WatchLayers` ([`fxfs.fidl`](/src/storage/fxfs/fidl/fuchsia.fxfs/fxfs.fidl)).

Both Fxfs and the client share the same pager-backed VMO for each persistent layer so we do not
duplicate multi-megabyte layer files in memory. However, having Fxfs service page faults for its own
layer files introduces severe re-entrant deadlock hazards:

* **Thread exhaustion:** A faulting Fxfs thread blocks waiting on another pool thread to service the
  fault, risking global pool exhaustion.
* **Lock re-entry:** A faulting thread may hold a lock needed to service the page fault.
* **Recursive faults:** Servicing a fault on one layer file may fault on another layer file.
* **Head-of-line blocking:** A thread holding a scarce resource (such as a block FIFO slot) can
  deadlock if it faults into the pager path.

Attempts to handle re-entrant page faults in Fxfs proved too fragile. Instead, persistent layer page
faults are handled directly by the block driver's pager for both Fxfs and the client. Layer VMOs are
vended as duplicated read-only handles to the root VMO (so driver I/O error signals propagate to the
client), paired with per-layer `EventPair` leases so Fxfs defers closing and tombstoning superseded
layers until the client drops them (with a cap on pinned superseded layers to bound disk usage).

*Alternatives considered for layer paging:*

* *New kernel pinning syscall* (lock a range against reclamation and report non-resident pages for
  the caller to fetch): unlikely given kernel priorities.
* *Defensive pre-fetching and dirty-locking* in `CachingObjectHandle`: avoids doubling memory, but
  fetches more data from disk than necessary when uncached chunks remain resident in the VMO.
* *Duplicate in-memory copies* of layer files in both processes: straightforward, but wastes memory.

## Reading Data and Stateless RPCs

Data I/O continues to use pager-backed VMOs owned by Fxfs (or driver-paged VMOs for fs-verity files)
so reads and writes add no extra IPC hops. Rather than opening stateful `fuchsia.io.File`
connections, the client uses stateless object-ID RPCs on `fuchsia.fxfs.RemoteVolume`:

* `GetBackingMemory` returns a child VMO on which the client constructs a `zx::Stream` or memory
  mapping directly.
* `Truncate`, `Allocate`, `Sync`, `EnableVerity`, `GetVerityDescriptor`, and `TakeModified` handle
  data-path, fs-verity, and pager-backed modification queries that require Fxfs's pager or block
  access. `GetVerityDescriptor` serves cold `FS_IOC_MEASURE_VERITY` queries without caching or
  registering uncached files with the driver pager (caching on `RemoteVmoBacking::Verity` only once
  already open).
* `WriteAttribute` and `ReadAttribute` handle small out-of-line payloads (extended attributes and
  non-inline symlinks), staging new extended attributes in the graveyard for subsequent adoption
  over the FIFO or disposal via `Purge`.
* `QueryFilesystem` reports volume statistics (scoped to any configured volume byte limit) and
  continues responding even after the transaction FIFO closes.

Because Fxfs dispatches `RemoteVolume` RPCs concurrently without POSIX per-inode locking, the client
is responsible for preventing object lifecycle and data races (for example, holding an object read
lock across `GetBackingMemory` so it cannot race with unlink or purge). Fxfs still does not trust
the client: racing opens/purges or invalid object states return errors rather than triggering
assertions in Fxfs.

To avoid stalling unrelated files, per-object RPCs inspect queued FIFO entries first, skipping the
drain when no queued command touches the target `object_id` and otherwise draining bounded pending
prefix chunks in FIFO order (while directory `Sync` drains the entire volume).

## Writing Metadata and the Transaction FIFO

Because Fxfs cannot trust a shared mutable skip-list, both processes maintain their own in-memory
mutable layers and coordinate via a shared VMO ring buffer
([`transaction_fifo`](/src/storage/fxfs/transaction_fifo), formally modeled in TLA+ under
[`transaction_fifo/formal`](/src/storage/fxfs/transaction_fifo/formal)).

The VMO consists of a 64-byte header followed by a power-of-two array of fixed-size transaction
slots. The header packs three atomics:

* `shared_state` (`AtomicU64`): 16-bit `read_ptr`, 16-bit `write_ptr`, and 32-bit `layer_seq`,
  allowing atomic CAS snapshots across pointers and compaction epochs.
* `available_metadata_space` (`AtomicU64`): metadata reservation credit replenished by Fxfs and
  claimed by the client so transactions fail early with `ZX_ERR_NO_SPACE` when space is tight.
* `fifo_state` (`AtomicU64`): lifecycle flags (such as closed state).

All shared-VMO accesses use raw-pointer wrappers rather than Rust `&[u8]` / `&mut [u8]` slices to
avoid undefined behavior if an untrusted peer mutates shared memory concurrently.

### LSM Consistency Invariants and Compaction

To prevent split-head divergence, the protocol enforces two invariants over **client (FIFO)
mutations** indexed by monotonic compaction epoch `E` (matching `layer_seq`):

1. Every client (FIFO) mutation `M` applied to epoch `E` in Fxfs's LSM tree is also in epoch `E` in
   the client's LSM tree.
2. Once `begin_flush` seals epoch `E` (advancing `layer_seq` past `E`), both trees contain the same
   client (FIFO) mutations in epoch `E`. (Fxfs may temporarily lag behind the client in the active
   epoch `E == layer_seq`.)

Server-owned records (`Extent`, `AllocatedSize`, `GraveyardTrimEntry`, updated `AttributeId::DATA`
sizes, `VerifiedAttribute`, and staged `GraveyardAttributeEntry`) are written directly into Fxfs's
mutable layer without passing through the FIFO and become visible to the client when compaction
publishes a new `LayerSet`.

When committing a metadata transaction, the client waits for FIFO room, atomically claims metadata
credit (except for space-freeing borrowing transactions), writes the serialized transaction into the
next slot, and atomically increments `write_ptr` while reading `layer_seq`. If `layer_seq` advanced
since the previous commit, the client seals its local mutable layer and opens a new one before
applying the mutation locally, then signals the VMO readable if it was empty.

Fxfs's consumer task drains pending entries in batches, validates them, commits them to the journal
and mutable layer, replenishes metadata credits, and only then advances `read_ptr`.

During compaction (`begin_flush`), Fxfs blocks the consumer, atomically increments `layer_seq` while
snapshotting `write_ptr`, **drains all pre-seal FIFO entries up to `write_ptr` into the current
mutable layer**, and seals it. When compaction completes (`end_flush`), Fxfs publishes the new
persistent `LayerSet` tagged with its `sequence` epoch over the `WatchLayers` hanging-get
(coalescing intermediate compactions). The client replaces its base layers and discards only local
in-memory layers from epochs `< sequence`, correctly handling the case where another compaction
starts before the client processes the previous `WatchLayers` response.

Draining the FIFO during `begin_flush` is essential. Without it, mutations the client already
committed into epoch `2` would land in epoch `3` in Fxfs; when compaction finishes and tells the
client to drop epochs `< 3` (`0..=2`), those mutations would disappear from the client's view:

**Without draining at `begin_flush` (divergent):**

| Fxfs | `layer_seq` | FIFO | Client |
| --- | --- | --- | --- |
| `(a,b,c) (del c) (grow b)` | 2 | `[]` | `(a,b,c) (del c) (grow b)` |
| `(a,b,c) (del c) (grow b)` | 2 | `[(grow a, del b, grow a)]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a)` |
| `(a,b,c) (del c) (grow b) ()` | 3 | `[(grow a, del b, grow a)]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a)` |
| `(a,b,c) (del c) (grow b) ()` | 3 | `[(grow a, del b, grow a, grow c)]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a) (grow c)` |
| `(a,b,c) (del c) (grow b) (grow a, del b, grow a, grow c)` | 3 | `[]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a) (grow c)` |

**With draining at `begin_flush` (consistent):**

| Fxfs | `layer_seq` | FIFO | Client |
| --- | --- | --- | --- |
| `(a,b,c) (del c) (grow b)` | 2 | `[]` | `(a,b,c) (del c) (grow b)` |
| `(a,b,c) (del c) (grow b)` | 2 | `[(grow a, del b, grow a)]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a)` |
| `(a,b,c) (del c) (grow b, grow a, del b, grow a) ()` | 3 | `[]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a)` |
| `(a,b,c) (del c) (grow b, grow a, del b, grow a) ()` | 3 | `[(grow c)]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a) (grow c)` |
| `(a,b,c) (del c) (grow b, grow a, del b, grow a) (grow c)` | 3 | `[]` | `(a,b,c) (del c) (grow b, grow a, del b, grow a) (grow c)` |

A tempting, but incorrect, alternative to draining is to retroactively move or undo mutations in a
skip-list layer after compaction. That is not possible: if `insert_or_replace(A, v1)` is followed by
`insert_or_replace(A, v2)`, `v1` no longer exists anywhere in memory, so the second mutation cannot
be undone.

Because `begin_flush` holds the compaction lock and cannot wait on `check_journal_space()`, and
`Close` drains all remaining entries in a single unchunked batch (both committing with
`skip_journal_checks: true`), writable mounts reserve per-window extra journal headroom for one full
FIFO window (`capacity_slots * TRANSACTION_MAX_JOURNAL_USAGE`, 24 KiB per slot / 768 KiB per
32-slot window, doubled inside `journal::reserved_space_with_extra` to cover both compaction
windows and released on unmount) and bound normal drain chunks by
`available_journal_space() / TRANSACTION_MAX_JOURNAL_USAGE`.

### Validation and Untrusted-Peer Containment

Fxfs validates incoming FIFO mutations before committing them to protect filesystem-wide safety and
isolation while keeping validation overhead bounded:

* **Structural allowlist:** Rejects physical extent records, store-internal mutations, oversized
  inline names/values, non-`Merge` quota deltas (using saturating arithmetic), non-`Object`
  `Operation::Insert` mutations (preventing duplicate-key skip-list failures), direct
  `Operation::Merge` object tombstones (`ObjectKeyData::Object` with `ObjectValue::None`, routing
  all object deletions through `GraveyardEntry` and inline `Purge`), and server-owned keys
  (`AllocatedSize`, `GraveyardTrimEntry`).
* **Safety and space checks:** Enforces duplicate-key rejection (using a hash-free inline scan for
  small transactions), purging-object mutation and reference checks, leased-ID consumption for
  creations, reserved-object guards (on `Child`, `Keys`, and graveyard keys, plus root-directory
  scoping for quota keys), `DATA` attribute creation-only rules, encryption `Keys` validation
  (matching `File` vs. directory/symlink kinds and 32-bit object ID bounds for `Lblk64` /
  `Lblk64Hctr2` keys), `BORROW_METADATA` deletion-shape restrictions, and object existence /
  `ObjectKind` stability checks accelerated by a bounded 16,384-entry `live_object_kinds` cache
  (invalidated on `Purge`, external tombstones, `clear_caches`, and FIFO close).
* **Omitted graveyard existence checks:** Hot-path LSM lookups for `GraveyardEntry` and
  `GraveyardAttributeEntry` are intentionally omitted to keep small-transaction validation fast;
  instead, `ObjectStore::tombstone_object` and `tombstone_attribute` cleanly remove stale graveyard
  entries for missing targets, and `graveyard_entries` uses saturating decrements.

Any protocol or validation failure closes the FIFO and fails subsequent RPCs with `ZX_ERR_BAD_STATE`
rather than panicking Fxfs.

### Special Cases: Deletion and Object ID Allocation

#### Object and Attribute Deletion (`Purge`)

Unlinking a file decrements its link count and inserts a graveyard entry over the FIFO, while
actually reclaiming extents mutates the allocator and must run in Fxfs. Purge commands are sent
inline over the transaction FIFO as `WireCommand::Purge`, naturally serializing them behind the
graveyard insertion.

For graveyarded objects, Fxfs defers tombstoning while any cached data VMO, in-flight open
placeholder, or concurrent `EnableVerity` VMO replacement remains active, then discards retained dirty
pages and queues asynchronous tombstoning once open references drop (rejecting duplicate purges and
any mutations or RPCs targeting purging objects, and replenishing FIFO metadata credit afterward).
Out-of-line extended attribute purges tombstone inline.

#### Batched Object ID Allocation

Object ID allocation depends on the volume mode: monotonic 64-bit counters (unencrypted), per-epoch
FF1-encrypted 32-bit counters combined with a 32-bit epoch that rolls via a `StoreInfo` flush
(encrypted), or collision-free random 32-bit IDs (`Low32Bit`). To avoid an IPC round-trip per file
creation while keeping Fxfs the sole authority over IDs, `RemoteVolume.AllocateObjectIds` leases
batches of up to 1024 IDs (capped at 4096 outstanding leased and in-flight IDs per volume). When a
FIFO transaction inserts a new object, Fxfs verifies membership in the lease set and transfers
ownership to the transaction; unconsumed leases are unreserved in bulk on close or teardown. A
single batch in an encrypted volume can legitimately span an epoch roll, and explicit lease tracking
allows transactions from both epochs to commit in any order.

*Alternative considered (client-managed allocation):* Passing initial `LastObjectId` state (and the
active FF1 cipher) to the client creates cipher-roll races when an epoch rolls before older FIFO
entries drain, `Low32Bit` collision races against Fxfs's in-flight reservations and background
purges, and duplicated trust-boundary validation. Server-owned batched leasing keeps allocation in
one place and reduces server validation to a membership check.

## Writing Data, Single-Writer Metadata, and Format Changes

Although client metadata mutations flow over the FIFO, Fxfs still writes metadata during pager
writeback, cleanup, and quota reconciliation (extents, `allocated_size`, quota usage deltas, and
graveyard trims). Having two conflicting writers to the same record would require cross-process
locking, exposing Fxfs to blocking on the client. Instead, this design enforces **single-writer
ownership** (or lock-free commutative merges) per LSM key:

| Metadata | Writer | How the client observes it |
| --- | --- | --- |
| Object records (`ObjectKind` refs, `ObjectAttributes`), dirents, inline xattrs, `GraveyardEntry` | Client (via FIFO) | Local LSM tree |
| Extents | Fxfs (writeback / trim) | Never queried by client (arrives on compaction) |
| `AllocatedSize` (`st_blocks`) | Fxfs (writeback / trim) | Local LSM tree (updated lazily on compaction) |
| `GraveyardTrimEntry` | Fxfs (shrink / trim) | Server-only; rejected from FIFO |
| Quota usage (`ProjectProperty::Usage`, `PosixOwner`) and limits (`ProjectProperty::Limit`) | Both (commutative `Operation::Merge` `BytesAndNodes` deltas via `MergeType::FullMerge` with saturating addition); limits written by client via FIFO | Local LSM tree (server `reconcile_quota` deltas arrive on compaction) |

Two keys use phased ownership across their lifecycle rather than a single writer: `AttributeId::DATA`
(created by the client over the FIFO, updated by Fxfs on writeback, `Truncate`, or `Allocate`, and
replaced with `VerifiedAttribute` on `EnableVerity`) and `GraveyardAttributeEntry` (staged by Fxfs
in `WriteAttribute` and cleared by the client over the FIFO on adoption).

### On-Disk Format Changes (Version 68)

Two format changes separate overlapping client and server fields into disjoint keys so concurrent
mutations commute without locking:

1. **Split `allocated_size` out of `ObjectAttributes` into `ObjectKeyData::AllocatedSize`:**
   `ObjectAttributes` holds client-owned fields (timestamps, `project_id`, and POSIX attributes,
   with link count stored alongside on `ObjectKind`), whereas `allocated_size` is updated by Fxfs
   during writeback. Pre-V68 values carry forward as `legacy_allocated_size` and migrate into
   `AllocatedSize` records during major compaction.
2. **Split crash-recovery trimming out of `ObjectKeyData::GraveyardEntry` into
   `ObjectKeyData::GraveyardTrimEntry`:** Overloading `GraveyardEntry` with both unlinked tombstones
   (`ObjectValue::Some`) and extent-trim markers (`ObjectValue::Trim`) created non-commuting
   read-modify-write races between lock-free FIFO unlink/link mutations and server shrink/trim
   operations, as well as counter drift on `graveyard_entries`. Moving trim tracking to a disjoint
   server-only key eliminates these races structurally; during initial reap, `GraveyardEntry` sorts
   before `GraveyardTrimEntry`, so queued tombstones suppress redundant trims while pre-V68 trim
   entries remain readable.

*Alternative considered (serializing `GraveyardEntry` against FIFO drains):* Acquiring
`truncate_guard` or `LockKey::object` inside FIFO drains inverts lock ordering with `begin_flush`
(shrink and continuing transactions hold those locks while waiting on compaction, which acquires the
FIFO drain lock). Deferring drains behind `truncate_guard` prevents compaction from freeing journal
space for the waiting shrink.

### Timestamps (`mtime` / `ctime`) and Sync

On in-process volumes, Fxfs updates `mtime` and `ctime` during pager writeback (see
[Modification Time Semantics](/src/storage/docs/mtime.md)). Because metadata calls also update
timestamps, remote volumes disable writeback timestamp updates in Fxfs (`MANAGE_TIMESTAMPS = false`)
and make the client the sole writer of `mtime` and `ctime`:

* **`write(2)`:** The client updates its local cached `mtime`/`ctime` on write and persists them on
  the next metadata transaction, flush, or close.
* **Writable `mmap(2)`:** Because the client does not intercept page dirties, timestamps update at
  `msync(2)` or `munmap(2)`. POSIX requires `mtime`/`ctime` to be marked for update between the
  write and the next `msync`, so this remains POSIX-compliant:

```text
                POSIX-compliant mtime/ctime window (t1 <= t <= t3)
                       ┌──────────────────────────────────┐
                       ▼                                  ▼
───────┼───────────────┼──────────────────┼────────────────┼────────────▶ Time
       t0: mmap(2)     t1: first write    t2: writes       t3: msync(2)
                       (in-process Fxfs)                   (remote volume)
```

Because `MANAGE_TIMESTAMPS = false` also stops background flushes from consuming Zircon's kernel VMO
modified flag (`was_vmo_modified`), `RemoteVolume.TakeModified` queries and resets that kernel flag
directly on the cached `RemoteVmo`. This detects writable `mmap` modifications even after background
writeback has cleaned the pages, without spuriously bumping timestamps on unmodified `PROT_WRITE`
mappings. Because the server does not retain `modified` state across clean VMO eviction (avoiding
unbounded per-volume tracking for ordinary `zx::Stream::write` files), clients must call
`TakeModified` before releasing their last writable-mapped child VMO.

`Truncate` and size-extending `Allocate` also reset `TakeModified` state on success so a subsequent
query does not mistake kernel `set_stream_size` updates for `mmap` writes (safe because the client
updates `mtime` on completion, covering racing `mmap` writes; in-bounds `Allocate` leaves
`TakeModified` untouched). Conversely, because `zx::Stream::write` flips the same kernel modified
bit without an Fxfs RPC, callers committing an explicit `mtime` (e.g., `utimensat(2)`) must
serialize `utimensat` with `zx::Stream::write` and drain `TakeModified` before committing the
transaction updating the timestamps (discarding `TakeModified` only when setting `mtime`, not
`UTIME_OMIT`) to avoid a TOCTOU race where earlier or concurrent `zx::Stream::write` or `mmap`
writes lose updates or later clobber the explicit timestamp.

`RemoteVolume.Sync` supports two modes (succeeding as a no-op on read-only mounts after
verifying `object_id` exists):

* `DATA_ONLY`: flushes dirty pager pages without syncing the journal or block device (on a
  directory, drains the entire FIFO and makes a best-effort pass to flush all dirty cached files),
  allowing client-side `auto_da_alloc` to flush file data before queuing a FIFO rename or link
  under write-behind `close(2)`.
* `FULL`: flushes dirty pages and syncs the journal (on a regular file, with `defer_padding`
  enabled and `flush_device: false`); on a directory (`syncfs(2)`), drains the entire FIFO, makes a
  best-effort pass to flush all dirty cached files, syncs the journal, and flushes the block device.

### Semantic Divergences

Single-writer ownership introduces two minor, POSIX-compliant divergences from in-process Fxfs
volumes:

1. **`st_blocks` updates lazily on compaction** rather than immediately on writeback. File size
   (`st_size`) remains immediately accurate because it lives on the VMO.
2. **Writable `mmap` timestamps update at `msync(2)` / `munmap(2)`** rather than on the first dirty
   page fault.

## Store Unlock and Journal Replay

When mounting a remote volume (`MountRemote` or `CreateRemote`), Fxfs replays journal mutations as
usual and then brings the store to an empty mutable layer before snapshotting the initial
`LayerSet`:

1. **Drain initial graveyard reaping:** Await `graveyard().flush()` so background initial reaping
   finishes first and cannot mutate the mutable layer concurrently with or after the flush.
2. **Synchronous V68 upgrade compaction:** On writable mounts whose `earliest_version` is older
   than V68 (`REMOTE_VOLUME_SUPPORT_MINIMUM_VERSION`), run a synchronous `UpgradeVersion` major
   compaction so `legacy_allocated_size` fields are split into `ObjectKeyData::AllocatedSize` before
   mounting.
3. **Flush remaining mutable-layer mutations:** Unconditionally flush the mutable layer (covering
   journal replay, initial graveyard reaping, and `CreateRemote` store setup, not only encrypted
   mutations files) and assert that it is empty.

This ensures the initial `LayerSet` gives the client a complete, up-to-date view without needing a
separate mechanism to transfer an initial in-memory layer. (Sealing the replayed mutable layer into
a VMO without flushing is a possible future optimization if boot-time flush cost ever matters.)

## Alternatives Considered

### Shared Memory for the LSM Tree

Putting the mutable skip-list layer in a shared VMO would eliminate maintaining two copies of the
LSM tree, but significantly expands the attack surface and complexity:

* The client would need to write transactions to the journal before committing them to the mutable
  layer, exposing other volumes to corruption unless per-volume journal buffers were introduced.
* Both synchronous locks (guarding skip-list writes) and asynchronous fine-grained object locks
  would have to cross process boundaries, making it trivial for the client to DoS Fxfs.
* Shared in-memory data structures require Fxfs to copy out and re-verify structural integrity on
  every access to preserve memory safety.
* Journal backpressure and wakeup coordination would still converge on a cross-process queue very
  similar to the transaction FIFO.

### Zircon IOBuffers for the LSM Tree

A kernel-enforced IOBuffer discipline could maintain skip-list integrity and synchronize skip-list
access across processes, and splitting extents/writeback metadata into a separate LSM tree could
isolate concurrent writers. However, this still leaves journaling and fine-grained cross-process
object locking unsolved, and still requires a cross-process queue to feed journaled mutations into
Fxfs.

### Moving Shared Logic into the Kernel

Moving layer files and the journal into Zircon would make mutation insertion atomic across
processes, but requires pulling almost all of Fxfs into the kernel: the reservation system (journal
pacing, compaction triggers, borrowed-space accounting), the allocator (journal extension and
flushing), and the block client. That is a massive architectural change disproportionate to the
metadata-latency problem, though worth keeping in mind if future writeback or driver-pager write
work motivates deeper kernel integration.

## Iteration Decisions

This section records notable design decisions made during implementation and iteration.

### Separate `FxRemoteVolume` and stateless RPCs (replacing `OpenFile`)

The initial design wrapped `FxVolume` and proposed `OpenFile(object_id, file_server_end)` returning
a stateful `fuchsia.io.File` connection backed by an `FxFile`. Decoupling `FxRemoteVolume` from
`FxVolume` avoids allocating server-side VFS caches (node and dirent caches, outgoing directory,
root directory, and profile state) when metadata lives in the client.

Replacing `OpenFile` with stateless object-ID RPCs (`GetBackingMemory`, `Truncate`, `Allocate`,
`Sync`, `WriteAttribute`, `ReadAttribute`, `EnableVerity`, `GetVerityDescriptor`, and
`TakeModified`) eliminates per-file FIDL channels and server-side VFS connection state. The client
constructs a `zx::Stream` directly on a `REFERENCE` child VMO -- leaving `RemoteVmo` lifetime driven
solely by `VMO_ZERO_CHILDREN` and dirty-page pinning -- and remote-only operations that do not fit
`fuchsia.io.File` have a clean home.

### Standalone `GetVerityDescriptor` RPC

`GetVerityDescriptor` was kept as a standalone RPC rather than folded into `GetBackingMemory` or
`ReadAttribute`: `open`/`stat` only inspect `VERITY_ENABLED` (answered locally from the client's
LSM tree with zero IPCs), cold `FS_IOC_MEASURE_VERITY` queries should not add Merkle-tree I/O or
driver-pager registration to `GetBackingMemory`, and `ReadAttribute` is capped at 64 KiB and does
not parse `FsverityMetadata` or compute the root digest.

### Inline `Purge` over the transaction FIFO

Separate FIDL `Purge` and `PurgeAsync` calls in the original design had to block in Fxfs until the
preceding unlink drained from the FIFO and dropped the object's refcount. That introduced
FIFO-vs-FIDL ordering races and a DoS vector where a client could wedge server tasks indefinitely by
calling `Purge` on live objects.

Wrapping FIFO payloads in `WireCommand` (`Transaction` and `Purge`) orders purges strictly behind
the graveyard insertion in the same ring buffer. Spurious purges of non-graveyarded objects fail
immediately, and object and out-of-line extended attribute purges share the same ordered path. For
objects with active data VMOs, in-flight open placeholders, or concurrent `EnableVerity` VMO
replacements, Fxfs defers tombstoning until all open references drop.

### Skipping FIFO drains on untouched-object RPCs

Per-object `RemoteVolume` RPCs must observe prior FIFO mutations targeting `object_id` (such as
creating a newly opened file), but draining the whole FIFO unconditionally on every RPC stalls
unrelated data operations behind queued metadata traffic.

Scanning queued FIFO entries first (`drain_batch_if_any_match`, checking mutation key object IDs
plus child, graveyard, and purge target object IDs) lets RPCs targeting untouched objects skip
draining altogether while draining bounded prefix chunks in FIFO order whenever a queued entry
matches (until no matching pre-existing entry remains). Directory `Sync` (`syncfs`) escalates to a
volume-wide drain after confirming the target is a directory.

### Trimmed FIFO validation and hardened graveyard cleanup

Benchmarking showed that full per-mutation LSM lookups during FIFO drains -- checking live
extents/attributes for direct tombstones, verifying `GraveyardEntry` and `GraveyardAttributeEntry`
state transitions, and re-reading `ObjectValue::Object` on every attribute update -- added
significant CPU overhead on metadata bursts.

Rather than paying full tree lookups on every metadata commit, Fxfs trims hot-path validation while
preserving core safety: direct `Merge(Object, None)` tombstones are disallowed so deletions always
go through `Purge`; `ObjectStore::tombstone_object`, `tombstone_attribute`, and `graveyard_entries`
tolerate missing targets without panicking or underflowing so graveyard tree checks can be omitted
from FIFO validation; and `DrainReservations` accelerates `ObjectKind` stability checks via a
bounded 16,384-entry `live_object_kinds` cache paired with reused scratch buffers and an
`AtomicUsize` fast path for purging checks.

### Lock-free FIFO commits and two-window journal headroom

FIFO commits cannot take `LockKey::object` or await `check_journal_space()` while holding the FIFO
drain lock. Server shrink and continuing transactions hold object locks while waiting on journal
compaction, and compaction itself acquires the FIFO drain lock in `begin_flush`, so either would
deadlock.

Instead, FIFO commits rely on client-side locking and sequential drain execution
(`skip_lock_checks` with `LockKeys::None`). Normal drains check journal space before taking the
drain lock and bound chunk sizes by `available_journal_space() / TRANSACTION_MAX_JOURNAL_USAGE`
(24 KiB per slot, 768 KiB per 32-slot window). Full-FIFO drains during `begin_flush` and `Close`
(plus `BORROW_METADATA` fallback on full disks) safely bypass journal checks by reserving per-window
`ObjectManager::extra_journal_bytes` for one full FIFO window on mount (doubled inside
`journal::reserved_space_with_extra` across both compaction windows, failing mount with `NoSpace` if
unfunded; on unmount the requirement drops immediately while excess reservation bytes are returned
to the allocator on the next compaction so replayed `M_total` stays valid, and remounts reuse any
unreclaimed excess).

### Deferred `read_ptr` commit and bounded strong-CAS retries

Advancing `read_ptr` inside a synchronous consume callback woke blocked writers before Fxfs
committed the batch asynchronously to the journal and replenished metadata credits. Splitting
consumption into `drain_batch` and `commit_batch` defers advancing `read_ptr` until commit and
credit replenishment finish.

In addition, `FifoReader` bounds all CAS retry loops to `capacity_slots + 1` attempts using strong
`compare_exchange`. This prevents a hostile shared-VMO peer from livelocking Fxfs without tripping
on maximum honest writer contention or spurious ARM64 LL/SC failures.

### Per-layer `EventPair` leases instead of `VMO_ZERO_CHILDREN`

Persistent layer VMOs cannot be vended as `REFERENCE` children because child VMO dispatchers have
independent user signals and would hide `ZX_USER_SIGNAL_0` I/O error signals asserted on the root
VMO by the driver pager. Since the driver pager uses `SUPPLY_ZEROES_ON_ERROR`, missed error signals
would let zeroed pages silently parse as valid data or corruption.

Because layer handles must therefore be duplicated read-only handles to the root VMO,
`VMO_ZERO_CHILDREN` cannot track when the client releases a superseded layer. Each `LayerFile`
instead carries an `EventPair` lease whose peer closure tells Fxfs when it is safe to close and
tombstone compacted-away layers. Capping the number of pinned superseded layers (closing the FIFO
and reaping inline if exceeded) prevents a stalled or misbehaving client from leaking disk space
indefinitely.

### Server-leased batched object IDs (`AllocateObjectIds`)

Leasing object IDs in batches from Fxfs was chosen over client-managed allocation to avoid encrypted
cipher-roll races when an epoch rolls before older FIFO entries drain, `Low32Bit` collision races
against Fxfs's in-flight reservations and background purges under a lagging client layer view, and
duplicated trust-boundary validation.

### V68 key split for `AllocatedSize` and `GraveyardTrimEntry`

Splitting `AllocatedSize` out of `ObjectAttributes` and `GraveyardTrimEntry` out of `GraveyardEntry`
was chosen over synchronizing `GraveyardEntry` against FIFO drains. Taking `truncate_guard` or
`LockKey::object` inside drains inverts lock ordering with `begin_flush` (shrink and continuing
transactions hold those locks while waiting on compaction), whereas disjoint server-only keys
eliminate clobbered unlinks, dropped trims, and `graveyard_entries` counter drift structurally.

### `MANAGE_TIMESTAMPS = false` and `TakeModified` for `mmap` timestamps

On in-process volumes, pager writeback consumes Zircon's kernel VMO modified flag
(`was_vmo_modified`) to update timestamps during background flushes. Setting
`MANAGE_TIMESTAMPS = false` on `FxRemoteVolume` both stops writeback from clobbering client-driven
timestamps and preserves that kernel modified flag across background flushes.

`RemoteVolume.TakeModified` queries and resets the kernel flag directly on the cached `RemoteVmo`,
detecting writable `mmap` modifications after background writeback has cleaned the pages without
spuriously updating timestamps on unmodified `PROT_WRITE` mappings. To avoid unbounded server-side
tracking for ordinary `zx::Stream::write` files, clean VMO eviction does not preserve an unconsumed
`modified` bit; clients must drain `TakeModified` before releasing their last writable-mapped child
VMO. `Truncate` and size-extending `Allocate` reset `TakeModified` state on success (leaving
in-bounds `Allocate` untouched), and callers setting an explicit `mtime` (`utimensat(2)`) serialize
`utimensat` with `zx::Stream::write` and drain `TakeModified` before committing the transaction
updating the timestamps (discarding `TakeModified` only when setting `mtime`, not `UTIME_OMIT`) so
earlier or concurrent stream or `mmap` writes do not lose updates or later clobber the explicit
timestamp (matching in-process `PagedObjectHandle::update_attributes`).

### `SyncMode` (`DATA_ONLY` vs. `FULL`)

Under write-behind `close(2)`, in-process Fxfs preserves `auto_da_alloc` crash-safety (preventing
zero-length files after a crash on write-then-rename/link) by flushing dirty file data inside
`rename` and `link`. Because remote-volume `rename` and `link` travel over the transaction FIFO,
Fxfs cannot intercept them server-side.

`DATA_ONLY` lets the client trigger that data flush before queuing the FIFO mutation without
paying full journal and block-device sync latency, while `FULL` serves `fsync(2)` and directory
`syncfs(2)`.

### Native synchronous `LockManager` locks (`Condvar`)

Because `remote_volume` runs directly on Starnix threads without a `fuchsia_async` executor,
client-side locking could not depend on async executor primitives or `fuchsia_async::Timer`. Adding
native `Condvar`-backed synchronous lock methods to `LockManager` keeps uncontended locks fast
while sharing lock queue management with async Fxfs callers.
