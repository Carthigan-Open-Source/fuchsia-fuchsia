# Fxblob

**Fxblob** ([`/src/storage/fxfs/platform/src/fuchsia/fxblob`][fxblob-src]) is
Fuchsia's content-addressable blob filesystem, implemented as the `blob` volume
in [Fxfs][fxfs-section]. It is optimized for write-once, read-often files such
as binaries, libraries, and read-only package data.

When mounted, Fxblob presents a single flat logical directory containing all
files (a.k.a., blobs):

```
blob/
 ├── 00aeb9b5652a4adbf630d04a6ca22668f9c8469746f3f175687b3c0ff6699a49
 ├── 01289d3e1d2cdbc7d1b4977210877c5bbdffdbad463d992badc149152962a205
 ├── 018951bcf92091fd5d294cbd1f3a48d6ca59be7759587f28077b2eb754b437c0
 └── 01bad8536a7aee498ffd323f53e06232b8a81edd507ac2a95bd0e819c4983138
```

Files in Fxblob are:

*   **Immutable**: Once created and verified, a blob cannot be modified (it can
    only be unlinked for garbage collection or atomically replaced when
    explicitly overwritten).
*   **Content-Addressable**: Blob names are deterministically derived from their
    contents (the lowercase hex encoding of the 32-byte Merkle root).
*   **Verified**: Cryptographic checksums are used to ensure integrity of blob
    data both on write and when pages are faulted into memory.

These properties of blobs make Fxblob a key component of Fuchsia's security
posture, ensuring that software packages' contents are verified before they are
executed.

## Design and implementation

### Storage layout in Fxfs

Fxblob runs as an Fxfs volume managed by [`fshost`][fshost-doc]. Rather than
maintaining a separate partition format, Fxblob builds directly on Fxfs's
log-structured object store, extent allocator, journaling, and space
reclamation.

Each blob is stored as an Fxfs file object in the volume's flat root directory
(subdirectories are not supported):

*   **Payload**: Stores the blob's contents, either uncompressed or compressed
    using chunked compression (zstd or LZ4) with the archive header stripped.
*   **Metadata**: Stores the blob's Merkle tree leaf hashes and, for compressed
    blobs, the compression format and chunk seek table (see
    [Random access compression in Fxblob][compression-doc]). Small uncompressed
    blobs that fit in a single Merkle block omit this metadata because the sole
    leaf hash equals the Merkle root.

### Writing and managing blobs

Blobs are written as [RFC-0207 delivery blobs][rfc-0207]
([`delivery_blob`][delivery-blob-src]) through Fxblob's
[FIDL interfaces][fxfs-fidl]. Fxblob validates the delivery blob header and seek
table, streams and decompresses chunks as needed to compute the Merkle tree,
writes the payload and metadata to Fxfs, and verifies the computed Merkle root
against the expected hash before atomically linking the blob into the root
directory.

Incomplete or invalid blobs are never linked into the directory and cannot be
observed by readers. The volume's directory interface supports listing blobs and
unlinking them for garbage collection, rather than opening individual blobs
directly as regular files.

### Reading and demand paging

Fxblob decouples page-fault servicing from Fxfs via driver-level blob paging:
clients such as `pkg-cache` establish a shared mapping channel between Fxblob
and the underlying block driver, ask Fxblob to register a blob's extents with
the block driver, and create read-only VMOs backed by a Zircon user
[pager][pager-doc]. On a page fault, the block driver reads and (for compressed
blobs) decompresses the relevant chunks directly from disk, and the
[blob pager][blob-pager-src] cryptographically verifies the pages against the
blob's Merkle tree before supplying them via
[zx_pager_supply_pages](/reference/syscalls/pager_supply_pages.md).

### Merkle tree

A blob's Merkle Tree is constructed as follows (for more details, see
[Fuchsia Merkle Roots](/docs/concepts/security/merkleroot.md)):

*   Each leaf node is a sha256 hash of a single block's worth of data.
*   Each non-leaf node is a sha256 hash combining its children's hashes.
*   The tree terminates at the level where there is a single sha256 hash.

The hash value at the top-most node is known as the **Merkle Root** of the blob.
This value is used as the name of the blob.

![A simplified example Merkle Tree](images/blobfs-example-merkle.svg "example_merkle")

Figure 1: A simplified example Merkle Tree. Note that in practice more
information is included in each hash value (such as the block offset and
length), and each non-leaf node is significantly wider (in particular, each
non-leaf node can contain up to 8192 / 32 == 256 children).

[fxblob-src]: /src/storage/fxfs/platform/src/fuchsia/fxblob
[fxfs-section]: /docs/concepts/filesystems/filesystems.md#fxfs
[fshost-doc]: /docs/concepts/filesystems/fshost.md
[compression-doc]: /docs/concepts/filesystems/random-access-compression.md
[rfc-0207]: /docs/contribute/governance/rfcs/0207_offline_blob_compression.md
[delivery-blob-src]: /src/storage/lib/delivery_blob
[fxfs-fidl]: /src/storage/fxfs/fidl/fuchsia.fxfs/fxfs.fidl
[blob-pager-src]: /src/storage/lib/blob_pager_and_verifier
[pager-doc]: /docs/reference/kernel_objects/pager.md
