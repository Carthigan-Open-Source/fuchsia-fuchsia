# Demand-Paged Compressed EROFS Files

## Overview

This document describes the architecture for demand-paging LZ4-compressed files inside
[EROFS](/src/storage/erofs) images on Fuchsia without double-paging, without a new resident
decompression component, and without pinning zmap metadata in memory.

It covers both:

* **Verified mode (active end-to-end):** EROFS images stored as Fxfs package blobs and served
  through `pkg-cache` ([blob\_pager\_and\_verifier](/src/storage/lib/blob_pager_and_verifier)) and
  the block driver ([block\_server](/src/storage/lib/block_server) +
  [mapping](/src/storage/lib/mapping)).
* **Direct mode (block-driver side implemented in `block_server::DirectPager`):** EROFS images
  stored as regular read-only files on `/data` (such as runtime-downloaded APEX updates), which
  can plug into the block driver's direct-paging path once Fxfs supports mapping read-only `/data`
  files and dm-verity support is added.

## Motivation

Starnix mounts Android APEX payloads and system images as EROFS filesystems. For uncompressed
EROFS files (`FlatPlain` and `FlatInline`), Starnix's [VolumeMapper](/src/storage/erofs/src/mapper.rs)
maps each file via `fuchsia.storage.mapping/FileSession.CreateVmo`, allowing the block driver and
`pkg-cache` to page directly from disk into a single pager-backed VMO without double-paging.

Although blob-level compression generally outperforms EROFS compression for Fuchsia-built blobs,
we cannot avoid compressed EROFS images:

* Externally built and signed Android APEXes (which can contain large, ~220 MiB uncompressed APKs)
  and runtime APEX/Mainline updates ship with LZ4-compressed EROFS files (`CompressedFull` and
  `CompressedCompact`). Repacking them would invalidate their signatures.
* Eagerly decompressing a ~220 MiB file into an anonymous VMO on open consumes ~220 MiB of
  **non-reclaimable** physical RAM for the lifetime of the mapping, even though the file is
  read-only and should be kernel-evictable under memory pressure.

## Goals and Non-Goals

### Goals

* **Kernel-evictable demand paging:** Back compressed EROFS files with read-only pager-backed VMOs
  so only faulted working-set pages occupy RAM and clean pages (including filesystem metadata) can
  be evicted by the kernel under memory pressure.
* **No double-paging and no extra component:** Reuse the existing `FileMapper` ->
  `block_server` -> `blob_pager_and_verifier` pipeline with a shared library
  ([erofs\_zmap](/src/storage/erofs/zmap)) instead of introducing a separate decompression service.
* **Preserve verification boundaries:**
  * For **verified blobs** (`pkg-cache`), never feed unverified disk bytes into the LZ4
    decompressor: `pkg-cache` must Merkle-verify every parent blob chunk before decompressing.
  * Runtime-downloaded Android APEX payloads on `/data` use **dm-verity**; dm-verity
    verification in the direct-paging path is deferred to follow-up work.
* **Support both verified and direct paths:** Share zmap decoding, run planning, and window
  decompression across `blob_pager_and_verifier` (verified mode) and `block_server::DirectPager`
  (direct mode).
* **Broad EROFS format coverage:** Support `CompressedFull`, `CompressedCompact` (4-byte and
  2-byte packs), all EROFS block sizes `512..=4096`, `ZERO_PADDING`, sparse clusters, and
  duplicate or out-of-order physical block addresses within a zmap. (Note: `mkfs.erofs -E dedupe`
  images that set `EROFS_FEATURE_INCOMPAT_DEDUPE` or `Z_EROFS_LI_PARTIAL_REF` are still rejected at
  mount time by [//src/storage/erofs](/src/storage/erofs).)

### Non-Goals

* **Supporting `BIG_PCLUSTER` (>1-block physical clusters), `ZTAILPACKING`, `FRAGMENTS`, or
  non-LZ4 compression algorithms (ZSTD, LZMA, DEFLATE).** Android's compressed APEX payloads
  currently use LZ4 (`lz4`/`lz4hc`) with 4 KiB single-block physical clusters
  (`PRODUCT_DEFAULT_APEX_PAYLOAD_EROFS_COMPRESSOR := lz4`,
  `PRODUCT_DEFAULT_APEX_PAYLOAD_EROFS_PCLUSTER_SIZE := 4096`), and `apexer` does not enable
  `ZTAILPACKING` or `FRAGMENTS`. In addition, Fuchsia's [//src/storage/erofs](/src/storage/erofs)
  parser itself does not currently support these features and rejects them at mount/parse time, so
  this scope covers 100% of compressed EROFS images Fuchsia can mount. (Full Android OS partitions
  sometimes use larger pclusters, and `apexer` exposes a pcluster-size knob; if APEX payloads adopt
  `BIG_PCLUSTER` or other compressors later, the compressed-child descriptor and delivery wire
  format can be extended without changing the overall paging architecture.)
* **End-to-end paging for compressed EROFS images stored as regular files on `/data` (such as
  runtime-downloaded APEX/Mainline updates) and dm-verity support.** Serving those images
  end-to-end requires Fxfs to allow read-only `/data` files to be mapped directly by the block
  driver, plus dm-verity verification support. Those pieces are not yet implemented; the block
  driver's direct-paging path (`DirectPager`) already supports compressed EROFS decompression so
  they can plug into it once ready.

## High-Level Architecture

### Shared Crate Topology

All EROFS zmap parsing, parent-run planning, wire encoding, and LZ4 window decompression live in a
single shared crate, [//src/storage/erofs/zmap](/src/storage/erofs/zmap):

```mermaid
flowchart LR
    zmap["src/storage/erofs/zmap"]
    erofs["src/storage/erofs"]
    mapping["src/storage/lib/mapping"]
    block_server["src/storage/lib/block_server"]
    bpv["src/storage/lib/blob_pager_and_verifier"]

    zmap -->|"zmap spec and sync decode"| erofs
    zmap -->|"zmap resolution and run planning"| mapping
    zmap -->|"wire encode and DirectPager LZ4"| block_server
    zmap -->|"wire decode and pkg-cache LZ4"| bpv
    mapping -->|"page requests and FIFO protocol"| block_server
```

### Mounting an EROFS Image

When Starnix mounts a read-only EROFS image backed by a package blob, it obtains a `FileToken`
for the underlying blob (accounting for any `fsoffset`), opens a `FileSession` on `pkg-cache`'s
`FileMapper`, and parses EROFS metadata in-process over the backing VMO:

```mermaid
sequenceDiagram
    participant Client as Linux / Android Process
    participant Starnix as Starnix (erofs module)
    participant PkgCache as pkg-cache (BlobPagerAndVerifier)
    participant BlockDriver as block_server

    Client->>Starnix: mount(source, erofs, fsoffset)
    Starnix->>Starnix: Open source & get backing VMO + FileToken
    Starnix->>PkgCache: FileMapper.OpenSession(file_token, FileSession)
    PkgCache->>PkgCache: Resolve token & retain parent blob in cache
    opt First FileSession on BlobPagerAndVerifier
        PkgCache->>BlockDriver: MapperSession.OpenChildSession(child_mapping_vmo, child_port)
        BlockDriver->>BlockDriver: Spawn shared child-pager thread
    end
    PkgCache-->>Starnix: Ok (FileSession bound to parent key)
    Starnix->>Starnix: Parse EROFS superblock over backing VMO
    Starnix->>Starnix: Create VolumeMapper(FileSession, file_offset)
    Starnix-->>Client: Mount complete
```

For images stored as regular files on `/data` (not backed by a blob), Starnix currently falls back
to the out-of-process `fuchsia.erofs.Erofs` component. Once Fxfs exposes `FileMapper` for
read-only `/data` files, mounting will follow the same `FileToken` -> `FileMapper.OpenSession`
flow against Fxfs, opening a child session over Fxfs's direct-pager `MapperSession` in
`block_server`.

### Opening a Compressed File

#### Blob-Backed Images (Verified Mode)

On the first open of a compressed EROFS inode, `VolumeMapper` registers the file's zmap descriptor
with `pkg-cache` via `FileSession.CreateCompressedVmo` and caches the returned read-only
pager-backed VMO so subsequent opens reuse it without additional RPCs:

```mermaid
sequenceDiagram
    participant Client as Linux / Android Process
    participant Starnix as Starnix (ErofsFile / VolumeMapper)
    participant PkgCache as pkg-cache (BlobPagerAndVerifier)
    participant BlockDriver as block_server

    Client->>Starnix: open(compressed_file)
    alt VMO already cached for this inode
        Starnix-->>Client: Return file wrapping cached VMO
    else First open of this inode
        Starnix->>Starnix: Extract ErofsCompressedSpec from inode metadata
        Starnix->>PkgCache: FileSession.CreateCompressedVmo(size, spec)
        PkgCache->>PkgCache: Validate spec against parent blob size
        opt Parent blob VMO not yet registered with block driver
            PkgCache->>BlockDriver: MapperSession.RegisterVmo(parent_key, ro_parent_vmo)
            BlockDriver-->>PkgCache: Ok
        end
        PkgCache->>PkgCache: Create child pager VMO bound to shared child port
        PkgCache->>BlockDriver: Push MappingPayload::ChildCompressed over child mapping FIFO
        PkgCache-->>Starnix: Return (child_key, read_only_child_vmo)
        Starnix->>Starnix: Cache VMO for subsequent opens
        Starnix-->>Client: Return file wrapping child_vmo
    end
```

#### Non-Blob `/data` Images (Direct Mode, Planned Fxfs Integration)

Today, EROFS images stored as regular files on `/data` fall back to the out-of-process
`fuchsia.erofs.Erofs` component. Once Fxfs exposes `FileMapper` for read-only `/data` files,
opening a compressed EROFS file will follow the same `FileSession.CreateCompressedVmo` RPC against
Fxfs instead of `pkg-cache`. Because `DirectPager` inside `block_server` already owns the parent
file's pager-backed VMO locally, no `RegisterVmo` RPC is needed:

```mermaid
sequenceDiagram
    participant Client as Linux / Android Process
    participant Starnix as Starnix (ErofsFile / VolumeMapper)
    participant Fxfs as Fxfs (FileMapper)
    participant BlockDriver as block_server (DirectPager)

    Client->>Starnix: open(compressed_file)
    alt VMO already cached for this inode
        Starnix-->>Client: Return file wrapping cached VMO
    else First open of this inode
        Starnix->>Starnix: Extract ErofsCompressedSpec from inode metadata
        Starnix->>Fxfs: FileSession.CreateCompressedVmo(size, spec)
        Fxfs->>Fxfs: Validate spec against parent file size
        Fxfs->>BlockDriver: Create child pager VMO
        BlockDriver-->>Fxfs: Return (child_key, child_vmo)
        Fxfs->>BlockDriver: Push MappingPayload::ChildCompressed over child mapping FIFO
        Fxfs-->>Starnix: Return (child_key, read_only_child_vmo)
        Starnix->>Starnix: Cache VMO for subsequent opens
        Starnix-->>Client: Return file wrapping child_vmo
    end
```

### Page Fault Flow: Verified Mode (`pkg-cache` + `block_server::Verifier`)

When a client faults on a compressed child VMO, `block_server` reads the EROFS zmap from the
registered parent blob VMO, reads the required verification-aligned parent runs from disk, and
delivers them to `pkg-cache` for Merkle verification and LZ4 decompression:

```mermaid
sequenceDiagram
    participant Client as Client / Kernel
    participant ChildPager as block_server (child-pager)
    participant BlobPager as block_server (blob-pager)
    participant PkgCache as pkg-cache (blob-delivery)

    Client->>ChildPager: Page fault on child_vmo
    ChildPager->>Client: Read zmap from parent_vmo
    opt Zmap page evicted from parent_vmo
        Client->>BlobPager: Page fault on parent_vmo
        BlobPager->>PkgCache: Read parent chunk & send Data delivery
        PkgCache-->>Client: Merkle-verify & supply parent_vmo page
    end
    Client-->>ChildPager: Verified zmap bytes
    ChildPager->>ChildPager: Resolve zmap & plan aligned parent runs
    ChildPager->>ChildPager: Reserve delivery_vmo & read parent runs from device
    ChildPager->>PkgCache: DeliveryCommand::ChildCompressedData
    Note over PkgCache: Transfer payload into private VMO (zero-copy) & release FIFO slot
    Note over PkgCache: Merkle-verify parent runs, then LZ4 decompress
    PkgCache-->>Client: zx_pager_supply_pages(child_vmo, transfer)
    Note over PkgCache: Decommit staging + scratch
```

### Page Fault Flow: Direct Mode (`block_server::DirectPager`)

In a direct-pager session, `DirectPager` owns the `zx::Pager` and both parent and child VMOs
inside `block_server`, and any parent decryption runs inside the parent read pipeline (with
dm-verity verification to be added in follow-up work). Decompressing directly in `block_server`
avoids an extra IPC hop:

```mermaid
sequenceDiagram
    participant Client as Client / Kernel
    participant ChildPager as block_server (child-pager)
    participant ParentPager as block_server (pager)
    participant Device as Block Device / Completion

    Client->>ChildPager: Page fault on child_vmo
    ChildPager->>Client: Read zmap from parent_vmo
    opt Zmap page evicted from parent_vmo
        Client->>ParentPager: Page fault on parent_vmo
        ParentPager->>Device: Read parent blocks
        Device-->>ParentPager: Decrypted parent blocks
        ParentPager-->>Client: Supply parent_vmo page
    end
    Client-->>ChildPager: Zmap bytes
    ChildPager->>ChildPager: Resolve zmap & plan aligned parent runs
    ChildPager->>ChildPager: Pre-allocate transfer & staging buffers
    ChildPager->>Device: Submit parent block reads
    Note over Device: Final run completes: LZ4 decompress into transfer
    Note over Device: Decommit & release staging buffer
    Device-->>Client: zx_pager_supply_pages(child_vmo, transfer)
```

## Key Design Decisions and Component Responsibilities

### Supporting Protocols

* **`fuchsia.storage.mapping` ([mapping.fidl](/src/storage/fidl/fuchsia.storage.mapping/mapping.fidl)):**
  `FileSession.CreateCompressedVmo` accepts a compact per-inode descriptor (`ErofsCompressedSpec`:
  image offset, zmap table offset/length, block size, zmap layout, and `ZERO_PADDING` flag) rather
  than enumerating flat block extents.
* **`fuchsia.storage.block/MapperSession` ([block.fidl](/sdk/fidl/fuchsia.storage.block/block.fidl)):**
  `RegisterVmo(key, vmo)` (root external-verifier sessions only) lets `pkg-cache` register a
  read-only handle to a parent blob VMO for child zmap lookups, and `CloseVmo(key)` unregisters a
  registered parent VMO (or closes a direct-pager VMO). Direct-pager sessions already own their
  parent VMOs locally and do not use `RegisterVmo`.
* **Shared-memory mapping and delivery FIFOs ([protocol.rs](/src/storage/lib/mapping/src/protocol.rs)):**
  * `MappingPayload::ChildCompressed` registers a compressed child's `parent_key` and zmap
    descriptor over `mapping_vmo`.
  * `DeliveryCommand::ChildCompressedData` delivers concatenated verification-aligned parent runs
    followed by a trailing metadata page describing the runs and extents over `delivery_vmo`.
    `ChildCompressedData` is data-only; range failures use `DeliveryCommand::FailRange`.

### Zmap Resolution and Parent-Run Planning ([erofs/zmap](/src/storage/erofs/zmap), [mapping](/src/storage/lib/mapping))

Rather than copying zmap index tables into a separate per-mount VMO, zmaps remain in the backing
`parent_vmo` and are read on demand during child page faults so they are demand-paged and evicted
alongside other filesystem metadata.

On a child page fault, `mapping` reads only the zmap slice covering the faulting window, resolves
the EROFS extents, and plans parent reads via `erofs_zmap`:

* **Alignment:** Parent reads are aligned to satisfy both the storage block/page size and the
  parent's verification or blob-compression chunk alignment.
* **Coalescing and deduplication:** Referenced parent ranges are sorted, deduplicated, and
  coalesced into contiguous parent runs before I/O is issued, with each extent's source offset
  rewritten into the concatenated run buffer. Duplicate or out-of-order physical block addresses
  within a zmap are read once and shared cleanly across extents (note that images setting
  `EROFS_FEATURE_INCOMPAT_DEDUPE` are still rejected at mount time).
* **Bounded sub-windows:** Large or high-expansion faults are split into bounded sub-windows so
  parent read buffers, delivery reservations, and trailing metadata pages remain within fixed
  upper limits. Sparse-only sub-windows skip disk I/O altogether.

### Verified Mode Delivery and Decompression ([block\_server](/src/storage/lib/block_server), [blob\_pager\_and\_verifier](/src/storage/lib/blob_pager_and_verifier))

* **Block driver (`Verifier`):** For each planned sub-window, reserves one contiguous slice of
  `delivery_vmo` upfront (parent runs + trailing metadata page), populates the metadata page, and
  reads the parent runs in parallel into disjoint slices. Once all runs complete, it commits a
  single `ChildCompressedData` command. If any run fails, it waits for sibling reads to finish so
  memory stays valid, drops the `delivery_vmo` reservation, and sends a header-only `FailRange`.
* **`pkg-cache` (`BlobPagerAndVerifier`):** Each delivery worker lazily initializes a private
  trusted VMO (stripped of `ZX_RIGHT_TRANSFER`) partitioned into staging, on-demand boundary
  scratch, and decompression transfer regions. On receiving `ChildCompressedData`, the worker:
  1. Moves the payload out of `delivery_vmo` via `zx_vmo_transfer_data` and immediately releases
     the FIFO slot before CPU-bound work begins (preventing shared-memory TOCTOU and avoiding extra
     copies or a separate `delivery_vmo` decommit).
  2. Parses the trailing metadata page and Merkle-verifies every parent run against the parent
     blob's Merkle tree *before* invoking LZ4.
  3. Decompresses into the transfer region in bounded chunks (decoding full interior clusters
     directly into transfer memory and using scratch only for boundary-straddling clusters) and
     calls `zx_pager_supply_pages`.
  4. Decommits staging and scratch pages on completion (and any unsupplied transfer pages on error,
     failing any unsupplied child range via `ZX_PAGER_OP_FAIL`), leaving zero committed physical
     bytes when idle.

### Direct Mode Decompression ([block\_server](/src/storage/lib/block_server))

`DirectPager` pre-allocates the output transfer buffer and a lazily initialized staging buffer on
the child-pager thread, splits staging across concurrent parent reads, and decompresses inside the
final completion callback. It decommits and drops the staging buffer before calling
`zx_pager_supply_pages` (and decommits on error paths) so idle staging RAM returns to zero.

### EROFS Client Integration ([erofs/src/mapper.rs](/src/storage/erofs/src/mapper.rs))

`VolumeMapper` routes compressed inodes (`CompressedFull` and `CompressedCompact` across all EROFS
block sizes `512..=4096`) to `FileSession.CreateCompressedVmo` and caches the returned read-only
VMO per inode for the lifetime of the mount (matching uncompressed files). Empty files return an
uncached read-only 0-byte anonymous VMO directly.

## Concurrency, Deadlock Freedom, and Lifecycle

### Evicted Zmap Re-entrancy

Because zmap tables live in `parent_vmo`, reading a zmap during a child page fault can itself fault
if the kernel evicted that page from `parent_vmo`. Two invariants prevent deadlocks:

* **Separate parent and child pager threads:** Root sessions run on `"blob-pager"` (verified mode)
  or `"pager"` (direct mode), while child sessions run on a distinct `"child-pager"` thread. A
  zmap read on `"child-pager"` faults onto the root pager thread, never re-entering itself.
* **Delivery queue always drains (`pkg-cache`):** `DeliveryQueueProcessor` runs multiple worker
  threads and serializes re-entrant `ChildInlineTail` reads so at most one worker ever waits on a
  parent VMO page, guaranteeing another worker remains free to drain `delivery_vmo` and supply the
  evicted parent zmap page.

### Resource Acquisition Ordering

* **No locks or buffer reservations across zmap reads:** Zmap lookup from `parent_vmo` completes
  before acquiring any internal `Files` lock, `delivery_vmo` reservation, or staging/transfer
  buffer.
* **Verified mode:** `delivery_vmo` is always reserved *before* submitting parent block reads
  (preserving the driver-wide `delivery_vmo` -> block-buffer order), and dropped *before* pushing
  a header-only `FailRange` on error so a full ring cannot deadlock.
* **Direct mode:** Transfer and staging buffers are always pre-allocated on `"child-pager"`
  (in fixed transfer -> staging order) *before* submitting parent reads so completion callbacks
  never block on buffer allocation.

### Parent VMO Registration and Mandatory `zx::Pager::detach_vmo` Contract

In verified mode, `BlobPagerAndVerifier` lazily registers a read-only duplicated handle to each
parent blob VMO on the root `MapperSession` the first time a compressed child is opened for that
blob. It duplicates the handle (with `READ | BASIC` rights) rather than creating a `REFERENCE`
child VMO so the driver's handle does not inhibit `ZX_VMO_ZERO_CHILDREN` cache eviction.

Because `"child-pager"` reads `parent_vmo` outside locks, retiring a parent VMO or tearing down a
session while `"child-pager"` is mid-read could otherwise hang `"child-pager"` forever if a zmap
page faults on an unserviced pager port. Pager owners therefore enforce a strict teardown contract:

1. **Parent cache eviction:** Before unregistering a parent VMO via `CloseVmo`, the pager owner
   calls `zx::Pager::detach_vmo`, synchronously failing any in-flight or future `parent_vmo.read()`
   with `ZX_ERR_BAD_STATE`.
2. **Session teardown:** When the root `MapperSession` closes (e.g., driver unbind), both
   `BlobPagerAndVerifier` (for registered parent blobs) and `block_server` (clearing registered
   VMOs and detaching all `DirectPager` VMOs before cancelling child tasks) detach parent VMOs
   synchronously so `"child-pager"` unblocks and shuts down cleanly.

## Security, Performance, and Trade-offs

### Security and Trust Boundaries

* **Verify before decompress:** For verified blobs, every parent run is verified against the
  parent blob's Merkle tree in `pkg-cache` before entering LZ4 decompression. For dm-verity APEX
  images on `/data`, dm-verity verification in the direct-paging path will be added in follow-up
  work.
* **Child-to-parent mapping trust boundary:** In verified mode, `pkg-cache` consumes the
  driver-populated trailing metadata page (resolved parent runs and extents) rather than re-reading
  the EROFS zmap, matching the trust model of uncompressed child mappings (`ChildData` /
  `ChildInlineTail`), where `pkg-cache` tracks only `parent_key` and child length. Merkle
  verification prevents a compromised block driver from injecting unverified disk bytes or bytes
  from another blob, but the driver is still trusted for the child-to-parent mapping within
  `parent_key` (for example, it could remap or reorder already-verified blocks from elsewhere in the
  same parent blob, mark a range sparse, or tag verified plain blocks from that blob as
  LZ4-compressed).
* **No shared-memory TOCTOU:** `zx_vmo_transfer_data` moves payload pages out of the shared
  `delivery_vmo` into a private trusted VMO (with `ZX_RIGHT_TRANSFER` stripped) before Merkle
  verification and decompression. Per `zx_vmo_transfer_data` semantics, transfer is not
  all-or-nothing atomic across a range (on failure, an unspecified subset of pages may have already
  moved, so the staging region is decommitted on error); TOCTOU is prevented because once
  `zx_vmo_transfer_data` returns `ZX_OK`, the transferred pages are detached from `delivery_vmo`
  and exclusively owned by the private VMO before verification starts.
* **Untrusted input bounds:** Wire structures are validated and bounds-checked against parent and
  child sizes, and single-cluster decompressed length is capped above LZ4's theoretical maximum
  expansion to reject corrupt zmaps that could otherwise cause unbounded scans or OOM.
* **LZ4 decoder boundary:** Decoding currently delegates to `//third_party/lz4/rust`, encapsulated
  behind `erofs_zmap` so a pure-Rust decoder can be swapped in later without protocol changes.

### Memory and Binary Size Trade-offs

* **Reclaimable working set:** For a large (~220 MiB uncompressed) compressed file inside an APEX,
  non-reclaimable anonymous RAM drops from ~220 MiB to ~0 MiB, replaced by kernel-evictable clean
  pages in the pager-backed child VMO. Lazily initialized staging and scratch VMOs decommit back to
  0 committed bytes when idle.
* **Binary size:** Statically linking `erofs_zmap` and the LZ4 decoder into `block_server` (for
  `DirectPager`) and `pkg-cache` (`blob_pager_and_verifier`) adds code size to block drivers and
  `pkg-cache`. Extracting a shared library was considered and rejected because C++ block drivers
  are being retired in favor of Rust drivers and Rust dynamic libraries (`dylib`) are not well
  supported on Fuchsia.

## Alternatives Considered

* **Keep eager anonymous-VMO decompression:** Simple, but imposes hundreds of MiB of
  non-reclaimable RAM on large compressed APEXes and runtime APEX/Mainline updates.
* **Separate decompression component:** Would avoid putting LZ4 in `pkg-cache` / `block_server`,
  but re-introduces double-paging, adds an extra IPC hop on every page fault, and adds a new
  resident component with its own memory overhead.
* **Dedicated `zmap_vmo` per EROFS mount:** Avoids parent VMO reads from `"child-pager"`, but
  duplicates metadata already in the backing image, adds per-mount VMO lifecycle complexity, and
  pins zmap pages instead of letting the kernel evict them naturally.
* **`ZX_VMO_CHILD_REFERENCE` for `RegisterVmo`:** Would give the driver a distinct child handle
  to the parent VMO, but holds a kernel child reference that prevents `ZX_VMO_ZERO_CHILDREN`
  eviction in `BlobPagerAndVerifier`'s cache.
* **Decompress EROFS inside the block driver for verified blobs:** Avoids `ChildCompressedData`
  delivery overhead, but cannot work with blob Merkle verification. Unlike blob-level
  (`delivery_blob`) compression (which `block_server` *does* decompress before `pkg-cache` verifies
  it because the Merkle tree covers the decompressed blob bytes), here the parent blob's Merkle
  tree covers the raw (still LZ4-compressed) EROFS image bytes. If `block_server` decompressed
  EROFS files itself, `pkg-cache` could not Merkle-verify the resulting plaintext child pages at
  all, in addition to exposing the LZ4 decoder to unverified disk bytes.
