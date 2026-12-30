# Atomic file updates and safe migrations

When a Fuchsia component updates persistent state or migrates data between
formats, a process crash or sudden power loss can interrupt the operation at
any point. Writing directly over an existing file (for example, opening it with
`O_TRUNC` or `FILE_TRUNCATE`) risks leaving a truncated, empty, or partially
written file.

This guide describes how to perform crash-safe atomic file updates and
multi-file or schema migrations on Fuchsia filesystems such as [Fxfs][fxfs-doc].

In this guide:

* [Atomic single-file replacement](#atomic-single-file-replacement)
* [Language helpers](#language-helpers)
* [Manual atomic replacement patterns](#manual-atomic-replacement-patterns)
* [Durability and sync semantics](#durability-and-sync-semantics)
* [Safe multi-file and schema migrations](#safe-migrations)
* [Common pitfalls](#common-pitfalls)

## Atomic single-file replacement {#atomic-single-file-replacement}

To replace a single file so readers always observe either the complete old file
or the complete new file (never a partial or empty file), stage the new contents
in a separate temporary file in the same directory and then swap it into place:

1. **Create a temporary file** in the target parent directory. When supported
   by the filesystem, prefer an unnamed temporary file so no orphaned temporary
   entry remains on disk if the process crashes before committing.
2. **Write the complete new contents** to the temporary file.
3. **Sync the temporary file** (`fuchsia.io/Node.Sync` or `fsync`) so its data
   is flushed before the directory entry changes.
4. **Atomically publish the file** at the target path:
   * For an unnamed temporary file, link it into place with
     `fuchsia.io/Linkable.LinkInto` and `LinkIntoFlags::REPLACE_EXISTING`.
   * For a named temporary file, replace the target with
     `fuchsia.io/Directory.Rename` (or POSIX `rename` / `renameat`).
5. **Sync the parent directory** (`Node.Sync` or `fsync` on the directory
   descriptor) if you need the directory entry update itself to survive an
   immediate power loss (for example, before acknowledging the write to a
   caller or deleting old external state).

## Language helpers {#language-helpers}

Whenever possible, use the standard Fuchsia library helpers instead of
implementing the staging and swap sequence manually.

### Rust: `fuchsia_fs::directory::atomic_write_file` {#rust-helper}

On Fuchsia (API level `HEAD`),
[`fuchsia_fs::directory::atomic_write_file`][fuchsia-fs-dir] opens an unnamed
temporary file in the target's parent directory using
`FLAG_CREATE_AS_UNNAMED_TEMPORARY`, writes and syncs the data, and links it
over the destination with `LinkIntoFlags::REPLACE_EXISTING`:

```rust
use fidl_fuchsia_io as fio;

async fn save_config(
    dir: &fio::DirectoryProxy,
    bytes: &[u8],
) -> Result<(), anyhow::Error> {
    fuchsia_fs::directory::atomic_write_file(dir, "config.bin", bytes).await?;

    // Sync the parent directory if the replacement must be durable immediately
    // across power loss.
    dir.sync().await?.map_err(zx::Status::err_from_raw)?;
    Ok(())
}
```

Keep two details in mind when using `atomic_write_file`:

* **Parent directory durability**: `atomic_write_file` syncs the temporary file
  before linking, so a crash never produces a half-written file, but it does
  not call `sync()` on the parent directory afterwards. Call `dir.sync()` if
  you require immediate durability of the updated directory entry.
* **Filesystem support**: `atomic_write_file` requires
  `FLAG_CREATE_AS_UNNAMED_TEMPORARY` and `LinkIntoFlags::REPLACE_EXISTING`.
  Fxfs supports both, while some other filesystems (such as in-memory VFS test
  directories) return `ZX_ERR_NOT_SUPPORTED`.

### C++: `files::WriteFileInTwoPhases` {#cpp-helper}

In C++, [`files::WriteFileInTwoPhases`][files-h] atomically creates or
overwrites a single-component `filename` inside an open directory descriptor
`dirfd` (not `AT_FDCWD`):

```cpp
#include <fcntl.h>

#include <string_view>

#include <fbl/unique_fd.h>

#include "src/lib/files/file.h"

bool SaveConfig(const char* dir_path, std::string_view data) {
  fbl::unique_fd dir_fd(open(dir_path, O_RDONLY | O_DIRECTORY));
  if (!dir_fd.is_valid()) {
    return false;
  }
  return files::WriteFileInTwoPhases(dir_fd.get(), "config.bin", data);
}
```

On Fuchsia (API level `HEAD`), `WriteFileInTwoPhases` attempts the unnamed
temporary file path (`FLAG_CREATE_AS_UNNAMED_TEMPORARY`, `fsync`, and
`LinkInto` with `REPLACE_EXISTING`). If the underlying filesystem returns
`ZX_ERR_NOT_SUPPORTED`, it automatically falls back to creating
`<filename>.tmp`, writing and calling `fsync` on it, closing it, and calling
`renameat`. In both paths, it finishes with `fsync(dirfd)` so the directory
update is durable before returning.

Do not call `WriteFileInTwoPhases` concurrently for the same `(dirfd, filename)`
pair. On the fallback path, a crash before `renameat` can leave `<filename>.tmp`
in `dirfd` until the next call for the same filename or startup cleanup.

## Manual atomic replacement patterns {#manual-atomic-replacement-patterns}

If you stream large files, set custom attributes, or need portable POSIX or
FIDL code outside the helpers above, follow one of the two patterns below.

### Unnamed temporary file with `LinkInto` {#unnamed-temp-linkinto}

On Fxfs (preferred), using an unnamed temporary file avoids leaving stray `.tmp`
files behind if the component crashes before committing, because the file has
no directory entry until `LinkInto` succeeds and the filesystem reclaims
unlinked objects automatically.

In Rust over [`fuchsia.io`][fuchsia-io-node]:

```rust
use fidl_fuchsia_io as fio;

async fn atomic_replace_unnamed(
    dir: &fio::DirectoryProxy,
    filename: &str,
    contents: &[u8],
) -> Result<(), anyhow::Error> {
    let flags = fio::Flags::PROTOCOL_FILE
        | fio::PERM_READABLE
        | fio::PERM_WRITABLE
        | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY;
    let tmp = fuchsia_fs::directory::open_file(dir, ".", flags).await?;
    fuchsia_fs::file::write(&tmp, contents).await?;
    tmp.sync().await?.map_err(zx::Status::err_from_raw)?;

    // Keep `dir` open while `token` is in use.
    let token = dir.get_token().await?.map_err(zx::Status::err_from_raw)?;
    tmp.link_into(
        token,
        filename,
        &fio::LinkIntoOptions {
            flags: Some(fio::LinkIntoFlags::REPLACE_EXISTING),
            ..Default::default()
        },
    )
    .await?
    .map_err(zx::Status::err_from_raw)?;

    // Ensure the directory entry update is durable across power loss.
    dir.sync().await?.map_err(zx::Status::err_from_raw)?;
    Ok(())
}
```

Note: Do not set `FLAG_TEMPORARY_AS_NOT_LINKABLE` (`FLAG_MUST_CREATE`) alongside
`FLAG_CREATE_AS_UNNAMED_TEMPORARY` if you intend to link the file into a
directory; that flag marks the temporary object as permanently unlinkable.

### Named temporary file with `Rename` (portable fallback) {#named-temp-rename}

When targeting filesystems or API levels that do not support
`FLAG_CREATE_AS_UNNAMED_TEMPORARY` or `LinkIntoFlags::REPLACE_EXISTING`, create
a named temporary file in the same directory, sync it, and replace the target
with `Rename` or `renameat`:

```rust
use fidl_fuchsia_io as fio;

async fn atomic_replace_rename(
    dir: &fio::DirectoryProxy,
    filename: &str,
    contents: &[u8],
) -> Result<(), anyhow::Error> {
    let tmp_name = format!("{filename}.tmp");
    let flags = fio::Flags::FLAG_MAYBE_CREATE
        | fio::Flags::FILE_TRUNCATE
        | fio::PERM_READABLE
        | fio::PERM_WRITABLE;
    let tmp = fuchsia_fs::directory::open_file(dir, &tmp_name, flags).await?;
    fuchsia_fs::file::write(&tmp, contents).await?;
    tmp.sync().await?.map_err(zx::Status::err_from_raw)?;
    fuchsia_fs::file::close(tmp).await?;

    fuchsia_fs::directory::rename(dir, &tmp_name, filename).await?;
    dir.sync().await?.map_err(zx::Status::err_from_raw)?;
    Ok(())
}
```

In C++ using POSIX APIs:

```cpp
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

#include <string>
#include <string_view>

#include <fbl/unique_fd.h>

#include "src/lib/files/eintr_wrapper.h"
#include "src/lib/files/file_descriptor.h"

bool AtomicReplaceRename(int dirfd, const std::string& filename,
                         std::string_view data) {
  const std::string tmp_name = filename + ".tmp";
  fbl::unique_fd fd(HANDLE_EINTR(
      openat(dirfd, tmp_name.c_str(), O_CREAT | O_TRUNC | O_WRONLY, 0666)));
  if (!fd.is_valid()) {
    return false;
  }
  if (!fxl::WriteFileDescriptor(fd.get(), data.data(),
                                static_cast<ssize_t>(data.size())) ||
      HANDLE_EINTR(fsync(fd.get())) != 0) {
    fd.reset();
    unlinkat(dirfd, tmp_name.c_str(), 0);
    return false;
  }
  fd.reset();
  if (renameat(dirfd, tmp_name.c_str(), dirfd, filename.c_str()) != 0) {
    unlinkat(dirfd, tmp_name.c_str(), 0);
    return false;
  }
  return HANDLE_EINTR(fsync(dirfd)) == 0;
}
```

Make sure your startup code ignores or removes any leftover `.tmp` files created
before an unexpected restart.

## Durability and sync semantics {#durability-and-sync-semantics}

Understanding how `fuchsia.io/Node.Sync` (and POSIX `fsync` / `fdatasync`,
which `fdio` forwards to `Node.Sync`) behaves helps you avoid subtle crash bugs:

* **Ordering file data before rename or link**: Always call `Sync` (or `fsync`)
  on the temporary file before calling `Rename` or `LinkInto`. Although Fxfs
  flushes dirty cached file pages before committing `Rename`, `Link`, and
  `LinkInto` so an unsynced write-and-replace does not produce a zero-length
  file after power loss, calling `Sync` explicitly keeps your code portable
  across filesystems and establishes clear ordering.
* **Making directory updates durable**: `Rename` and `LinkInto` are atomic
  metadata transactions, meaning a crash leaves either the old entry or the new
  entry, never a corrupt directory. However, the metadata change may remain in
  memory until the filesystem flushes its journal. Calling `Sync` (or `fsync`)
  on the parent directory flushes pending file data, commits the journal, and
  flushes the underlying block device on Fxfs so the update survives immediate
  power loss.
* **Batching directory syncs**: Directory syncs are significantly more expensive
  than in-memory operations because they flush to hardware. When writing many
  independent files during a migration, write and sync each file first, then
  perform a single directory `Sync` at the commit barrier rather than after
  every file.

## Safe multi-file and schema migrations {#safe-migrations}

Filesystem rename and link operations only update a single directory entry
atomically. You cannot atomically replace a non-empty directory or update
multiple files in one operation. Design migrations so every step is idempotent
and recovery on restart can always determine which version is active.

### Multi-file and directory migrations {#multi-file-migrations}

The safest pattern for migrating a set of files or an entire directory tree is
versioned staging with a single atomic pointer (or manifest) file:

1. **Stage into a new versioned directory**: Create a staging directory (for
   example, `v2.staging/` or `state-v2/`) inside the same parent directory as
   the existing data (`v1/`).
2. **Write and sync all migrated files**: Populate the staging directory with
   all transformed files. Call `Sync` / `fsync` on each newly written file and
   on the staging directory itself.
3. **Commit via an atomic pointer file**: Atomically write a small pointer or
   manifest file (for example, `current` containing `"v2"`, or a versioned
   metadata record) using `atomic_write_file` or `WriteFileInTwoPhases`, and
   `Sync` the parent directory. This single atomic replacement is the
   linearization point of the migration.
4. **Clean up the previous version**: Only after the pointer file and parent
   directory are durably synced, recursively delete the old `v1/` directory.
5. **Handle interrupted migrations on startup**:
   * Read the pointer file (`current`) first.
   * If `current` still references `v1` (or does not exist yet), treat any
     existing `v2.staging/` directory as an incomplete migration: delete it and
     re-run the migration from `v1/`.
   * If `current` references `v2`, delete any leftover `v1/` directory if it
     still exists and continue normal startup using `v2/`.

This approach keeps the old data completely intact until the new version is
written, verified, and synced, and leaves no window where neither version is
available to readers.

Note: Versioned staging temporarily requires roughly 2x storage space while
`v1/` and `v2.staging/` coexist. Components running under storage quotas or
tight disk budgets should handle `ZX_ERR_NO_SPACE` (`ENOSPC`) and remove the
partial `v2.staging/` directory on failure so space is reclaimed promptly.

### Single-file schema migrations {#single-file-migrations}

When migrating a single file from format `v1` to `v2`:

1. Embed an explicit schema version in the file format (for example, a header
   or versioned FIDL/JSON field).
2. Read and validate the `v1` file into memory.
3. Serialize the `v2` representation and write it using `atomic_write_file` or
   `WriteFileInTwoPhases`, followed by syncing the parent directory if
   immediate durability is required.

If the migration also rotates or deletes external state (such as cryptographic
keys or separate files), use a two-step durable state machine:

1. Atomically persist the new state together with a pending-cleanup record
   identifying the old external resource, and sync the parent directory.
2. Delete the old external resource (treating "already deleted" as success so
   retries after a crash are idempotent).
3. Atomically rewrite the state file with the pending-cleanup record cleared
   and sync the parent directory.

On startup, if the persisted state still contains a pending-cleanup record,
repeat steps 2 and 3 before resuming normal operation.

### Avoiding directory swap races {#avoiding-directory-swap-races}

`fuchsia.io/Directory.Rename` (and POSIX `rename`) only replaces a destination
directory if the destination is **empty**. Renaming a staging directory over a
populated directory fails with `ZX_ERR_NOT_EMPTY` (`ENOTEMPTY`).

Because of this, you can only publish a staged directory directly via `Rename`
when the target directory does not exist yet (for example, initializing a fresh
directory by staging into `data.tmp/` and renaming `data.tmp/` to `data/`).

Avoid trying to swap populated directories with a two-rename sequence such as
`rename("data", "data.old")` followed by `rename("data.tmp", "data")`. A crash
between the two renames leaves `"data"` missing completely and requires fragile
recovery logic; using a versioned directory with an atomic pointer file avoids
that window altogether.

## Common pitfalls {#common-pitfalls}

* **Renaming across storage capabilities or filesystems**: `Rename` and
  `LinkInto` only work within a single filesystem volume. Different
  [storage capabilities][storage-capabilities] (for example, `/tmp` and
  `/data`) may be backed by different filesystems, causing cross-capability
  renames to fail. Always create temporary files and staging directories inside
  the same storage capability -- and preferably the same directory -- as the
  final destination.
* **Forgetting to sync the parent directory**: Syncing only the temporary file
  prevents torn contents, but without syncing the parent directory after
  `Rename` or `LinkInto`, a sudden power loss can roll back the directory entry
  so the old file (or no file) reappears on the next boot.
* **Replacing a directory with a file or vice versa**: Both `Directory.Rename`
  and `LinkInto` with `REPLACE_EXISTING` enforce node-type compatibility.
  Replacing a directory with a file fails (`ZX_ERR_NOT_FILE` / `EISDIR`), and
  replacing a file with a directory fails (`ZX_ERR_NOT_DIR` / `ENOTDIR`).
  Directories do not implement `Linkable`.
* **Insufficient directory or file rights**:
  * [`Directory.Rename`][fuchsia-io-dir] requires `Rights.MODIFY_DIRECTORY` on
    both source and destination directories. If the source and destination
    directories differ, the source directory connection must also hold
    `RW_STAR_DIR` rights (to prevent rights escalation).
  * [`Linkable.LinkInto`][fuchsia-io-node] requires the maximal rights
    supported by the filesystem on the file handle (typically `PERM_READABLE |
    PERM_WRITABLE`) and `Rights.MODIFY_DIRECTORY` on the destination directory
    connection that produced the token via `Node.GetToken`. That directory
    connection must stay open until `LinkInto` completes.
* **Concurrent updates to the same named temporary file**: Fixed temporary
  names such as `<filename>.tmp` collide if two tasks or threads update the
  same target concurrently. Serialize writes to a given path, use unnamed
  temporary files, or generate unique temporary filenames.
* **Encrypted directory policy mismatches**: On Fxfs, renaming or linking
  between directories with different encryption policies fails, and encrypted
  directories must be unlocked. Staging temporary files in the target directory
  itself guarantees matching policy.

<!-- Reference links -->

[fxfs-doc]: /docs/concepts/filesystems/fxfs.md
[storage-capabilities]: /docs/concepts/components/v2/capabilities/storage.md
[fuchsia-fs-dir]: /src/lib/fuchsia-fs/src/directory.rs
[files-h]: /src/lib/files/file.h
[fuchsia-io-node]: /sdk/fidl/fuchsia.io/node.fidl
[fuchsia-io-dir]: /sdk/fidl/fuchsia.io/directory.fidl
