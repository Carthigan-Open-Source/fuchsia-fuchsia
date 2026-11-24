# zxcrypt

Note: `zxcrypt` is deprecated. Modern Fuchsia products use
[Fxfs][fxfs-section], which provides native encryption via `fxfs-crypt`.
`zxcrypt` is retained for [FVM][fvm-section]-based builds (`fxfs_blob = false`).

## Overview {#overview}

`zxcrypt` provides transparent, block-level [AES-256-XTS][aes-xts]{:.external}
encryption for FVM-backed mutable data volumes (such as [MinFS][minfs-doc] or
F2FS). It runs inside the Rust [FVM component][fvm-zxcrypt-rs] (`fvm2`) and
unwraps keys via [`zxcrypt-crypt`][zxcrypt-crypt-src], an in-process Rust
library compiled into [`fshost`][fshost-doc].

When creating, checking, or mounting an encrypted FVM volume, `fshost` reads
the key policy from `/boot/config/zxcrypt` (`tee`, `tee-transitional`,
`tee-opportunistic`, or `null`; KeyMint is not supported), spawns a scoped
`zxcrypt-crypt` task implementing `fuchsia.fxfs.Crypt`, and passes its handle
to `fvm2` via [`fuchsia.fs.startup.Volumes.Create`][startup-fidl],
`Volume.Check`, or `Volume.Mount`. Encryption is skipped when `no_zxcrypt` is
set or when FVM runs on `fshost`'s ephemeral ramdisk. During factory reset
(`ShredDataVolume`), `fshost` calls `fuchsia.fvm.Reset.ShredEncryptedVolumes`,
overwriting block 0 of slice 0 with random bytes to destroy key metadata.

## On-disk format and cryptography {#on-disk-format-and-cryptography}

`fvm2` reserves the entire first FVM slice (slice 0, `slice_blocks` blocks) of
an encrypted volume for `zxcrypt`, allocating slice 0 for `zxcrypt` metadata and
slice 1 for client slice 0. At the start of block 0 of slice 0 (with the rest of
block 0 filled with random bytes), `fvm2` writes the 132-byte
`ZxcryptHeaderAndKey` ([`src/storage/fvm/src/zxcrypt.rs`][fvm-zxcrypt-rs]):

```none {:.devsite-disable-click-to-copy}
+------------------+------------------+----------+-----------------------+
| Magic            | Instance GUID    | Version  | Wrapped Key (slot 0)  |
| 16 bytes         | 16 bytes         | 4 bytes  | 96 bytes              |
+------------------+------------------+----------+-----------------------+
```

* **Magic** (16 bytes): `0x74707972_63787a80_e7116db3_00f8e85f`.
* **Instance GUID** (16 bytes): Random per-volume [GUID][guid]{:.external} used
  as the HKDF salt.
* **Version** (4 bytes): Format version (`0x01000000`).
* **Wrapped key** (96 bytes): An 80-byte payload encrypted with AES-128-GCM-SIV
  (80 bytes ciphertext + 16-byte tag), using the 36-byte header as AAD (slot 0).

In `PartitionInterface` ([`src/storage/fvm/src/main.rs`][fvm-main-rs]), `fvm2`
hides slice 0 from clients: client block offsets shift by `+ slice_blocks`
(client block 0 maps to underlying block `slice_blocks`), slice queries/resizes
shift by `+ 1`, and reported slice counts subtract 1. Encrypted I/O bounces
through private staging buffers in `fvm2` rather than attaching plaintext client
VMOs to the underlying block driver.

Each block is encrypted independently with [AES-256-XTS][aes-xts]{:.external} so
identical plaintext at different offsets yields distinct ciphertext. The
unwrapped 80-byte key payload holds a 64-byte AES-256-XTS key (two 32-byte keys
for sector data and tweak encryption) and a 16-byte initial tweak (IV)
incremented by the underlying block offset (`client_block_offset + slice_blocks`).
`zxcrypt-crypt` derives the 16-byte AES-128-GCM-SIV wrap key and 12-byte wrap IV
via [RFC 5869 HKDF][hkdf]{:.external} (SHA-256) over the root key with the
instance GUID salt and `"wrap key 0"` / `"wrap iv 0"` info labels.

Note: HKDF performs no [key stretching][stretch]{:.external}. Because an
attacker with raw disk access can attempt offline key derivation, production
devices must use rate-limited hardware-backed root keys (such as a TEE).

[fxfs-section]: /docs/concepts/filesystems/filesystems.md#fxfs
[fvm-section]: /docs/concepts/filesystems/filesystems.md#fvm
[fshost-doc]: /docs/concepts/filesystems/fshost.md
[minfs-doc]: /docs/concepts/filesystems/minfs.md
[fvm-zxcrypt-rs]: /src/storage/fvm/src/zxcrypt.rs
[fvm-main-rs]: /src/storage/fvm/src/main.rs
[zxcrypt-crypt-src]: /src/storage/crypt/zxcrypt
[startup-fidl]: /src/storage/fidl/fuchsia.fs.startup/startup.fidl
[aes-xts]: https://en.wikipedia.org/wiki/Disk_encryption_theory#XEX-based_tweaked-codebook_mode_with_ciphertext_stealing_.28XTS.29
[guid]: https://en.wikipedia.org/wiki/Universally_unique_identifier
[hkdf]: https://tools.ietf.org/html/rfc5869
[stretch]: https://en.wikipedia.org/wiki/Key_stretching
