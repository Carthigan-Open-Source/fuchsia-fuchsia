# Launching Filesystems on Fuchsia

Filesystems on Fuchsia are userspace components launched via the Component
Framework and controlled over FIDL. They consume a
`fuchsia.storage.block.Block` channel and startup options, and serve their
filesystem root (or, for multi-volume containers, their volume management
interfaces) through their exposed directory.

For high-level architectural concepts, see
`//docs/concepts/filesystems/filesystems.md`,
`//docs/concepts/filesystems/fshost.md`, and
`//docs/concepts/filesystems/fxfs.md`.

## Launching filesystems with fs_management

Use the `fs_management` libraries in C++ or Rust
(`//src/storage/lib/fs_management`) to format, check, mount, and unmount
filesystems. Mounting returns an RAII handle to the running filesystem (and, for
multi-volume filesystems, handles to individual mounted volumes).

### Block devices, namespaces, and children

* Open the block device read-write unless configuring the filesystem read-only.
  Block devices published by `fshost` can be opened under `/block` (or
  `/debug_block` in `eng` builds), such as
  `/block/000/fuchsia.storage.block.Block`; order depends on driver binding and
  is not stable across boots (inspect with `lsblk`). In tests, use
  `ramdevice_client` to obtain a `Block` channel directly.
* To access a mounted filesystem via POSIX paths, bind its root directory into
  your process-local namespace with `NamespaceBinding` (see
  `//docs/concepts/process/namespaces.md`).
* `MountOptions` / `StartOptions` are a union of options across filesystems;
  check `//src/storage/fidl/fuchsia.fs.startup/startup.fidl` for which options
  a given filesystem supports.
* **Dynamic child (default)**: Include
  `//src/storage/lib/fs_management/client.shard.cml` to declare the default
  `fs-collection` transient collection and required offers. `fs_management`
  creates a child via `fuchsia.component.Realm` and opens its exposed directory.
* **Static child**: Declare the child statically in your `.cml` and pass
  `FsComponent::StaticChild(...)` (C++) or `ComponentType::StaticChild` (Rust).

### C++ examples

Launching a single-volume filesystem in `fs-collection`:

```cpp
auto block_client = component::Connect<fuchsia_storage_block::Block>(
    "/block/001/fuchsia.storage.block.Block");
ASSERT_EQ(block_client.status_value(), ZX_OK);

auto component = fs_management::FsComponent::FromDiskFormat(fs_management::kDiskFormatMinfs);
fs_management::MountOptions options;
auto fs = fs_management::Mount(std::move(*block_client), component, options);
ASSERT_EQ(fs.status_value(), ZX_OK);

auto data = fs->DataRoot();
ASSERT_EQ(data.status_value(), ZX_OK);
auto binding = fs_management::NamespaceBinding::Create("/fs", std::move(*data));
ASSERT_EQ(binding.status_value(), ZX_OK);
// Now /fs points at the root of the filesystem.
```

For a multi-volume filesystem (Fxfs), use `MountMultiVolume` and create or open
a volume before obtaining `DataRoot()` (passing `block_client` and binding with
`NamespaceBinding::Create` as above):

```cpp
auto component = fs_management::FsComponent::FromDiskFormat(fs_management::kDiskFormatFxfs);
auto fs = fs_management::MountMultiVolume(std::move(*block_client), component, options);
ASSERT_EQ(fs.status_value(), ZX_OK);

// Pass .crypt(std::move(crypt_client)) in MountOptions for an encrypted volume,
// or call fs->OpenVolume(...) for an existing volume.
fidl::Arena arena;
auto create_options = fuchsia_fs_startup::wire::CreateOptions::Builder(arena).Build();
auto mount_options = fuchsia_fs_startup::wire::MountOptions::Builder(arena).Build();
auto volume = fs->CreateVolume("my-volume", create_options, mount_options);
ASSERT_EQ(volume.status_value(), ZX_OK);

auto data = (*volume)->DataRoot();
ASSERT_EQ(data.status_value(), ZX_OK);
```

For tests that only need one volume inside a multi-volume filesystem,
`fs_management::MountMultiVolumeWithDefault` starts the container and opens a
single named volume (defaulting to `"default"`), returning a
`zx::result<StartedSingleVolumeMultiVolumeFilesystem>` (which implements
`SingleVolumeFilesystemInterface`). Production callers should prefer
`MountMultiVolume`.

### Rust examples

Launching Fxfs as a multi-volume filesystem in Rust:

```rust
use fidl_fuchsia_fs_startup::{CreateOptions, MountOptions};
use fs_management::filesystem::Filesystem;
use fs_management::Fxfs;

let mut fxfs = Filesystem::new(block_connector, Fxfs::default());
fxfs.format().await?;
let fs = fxfs.serve_multi_volume().await?;

// Create a new volume (or call fs.open_volume("my-volume", ...) if it exists).
// Set MountOptions { crypt: Some(crypt_client), ..Default::default() } for an
// encrypted volume, or as_blob: Some(true) for an Fxblob volume.
let mut vol = fs
    .create_volume("my-volume", CreateOptions::default(), MountOptions::default())
    .await?;
vol.bind_to_path("/fs")?;
// Use /fs or vol.root()...

// Unmount just this volume, then shut down the Fxfs container.
vol.shutdown().await?;
fs.shutdown().await?;
```

For single-volume filesystems (such as `F2fs`, `Minfs`, or `Blobfs`), call
`filesystem.serve().await?` instead of `serve_multi_volume().await?`.

## Implementing a filesystem component

This section describes the component contract expected by `fs_management` and
`fshost`. For reference manifests, see `//src/storage/fxfs/meta/fxfs.cml` and
`//src/storage/fvm/meta/fvm2.cml` (multi-volume), or
`//src/storage/f2fs/bin/meta/f2fs.cml` and
`//src/storage/blobfs/bin/meta/blobfs.cml` (single-volume).

All major persistent filesystem components (such as Fxfs, F2FS, legacy MinFS,
legacy BlobFS, and FVM) publish Inspect metrics via
`fuchsia.inspect.InspectSink` and expose `fuchsia.fs.startup.Startup` and
`fuchsia.fs.Admin`. (Lightweight components differ: `fatfs` omits Inspect, and
`memfs` exposes only its `memfs` directory.) Component Manager flattens exposed
protocols to the root of a component's exposed directory (no `svc/` prefix).

### Startup and exposed directory layouts

Components start unconfigured and expose `fuchsia.fs.startup.Startup` (`Start`,
`Format`, and `Check`, defined in
`//src/storage/fidl/fuchsia.fs.startup/startup.fidl`). `Start` supplies the
`fuchsia.storage.block.Block` handle and options and replies once the
filesystem is serving. Single-volume components should queue incoming open
requests until `Start` completes.

* **Single-volume components (`f2fs`, `fatfs`, legacy `minfs`, legacy
  `blobfs`)** expose their root directory directly at `/root` (alongside any
  filesystem-specific capabilities such as legacy `blobfs`'s `/blob-exec` and
  `/fuchsia.fxfs.BlobCreator`):

  ```
  /fuchsia.fs.startup.Startup
  /fuchsia.fs.Admin
  /root
  ```

* **Multi-volume components (`fxfs`, `fvm2`)** do not serve user data at a
  top-level `/root`. Instead, they expose `fuchsia.fs.startup.Volumes` (`Create`
  and `Remove`) and populate `/volumes` on `Start`, where each `/volumes/<name>`
  entry speaks `fuchsia.fs.startup.Volume` (`Mount`, `Check`, limits, and info):

  ```
  /fuchsia.fs.startup.Startup
  /fuchsia.fs.startup.Volumes
  /fuchsia.fs.Admin
  /volumes
  ```

### Per-volume outgoing directory

Creating a volume (`Volumes.Create`) or mounting one (`Volume.Mount`) binds a
caller-provided `outgoing_directory`. Because this directory is served directly
by the container rather than flattened by Component Manager's `expose` routing,
per-volume protocols live under `/svc/`:

```
/root                       # Volume root directory (fuchsia.io.Directory)
/svc/fuchsia.fs.Admin       # Unmounts and locks only this volume
...                         # Additional volume-specific protocols
```

Note that when `fvm2` mounts a partition as a raw block device
(`MountOptions.uri` omitted), `outgoing_directory` contains only
`/svc/fuchsia.storage.block.Block` (no `/root` or `/svc/fuchsia.fs.Admin`). See
`//docs/concepts/filesystems/fxfs.md` for Fxfs-specific services and
`//src/storage/fidl/fuchsia.fs.startup/startup.fidl` for all protocol options
and error semantics.

### Shutdown and PA_LIFECYCLE

Components implement `fuchsia.fs.Admin.Shutdown`
(`//sdk/fidl/fuchsia.fs/admin.fidl`) to flush and stop the running filesystem
instance. Multi-volume containers also expose per-volume `Admin.Shutdown` at
`/svc/fuchsia.fs.Admin` in each mounted filesystem volume's outgoing directory.
In `fvm2`, `Admin.Shutdown` does not shut down child filesystem components
launched via `MountOptions.uri`, so callers must shut down each `fvm2`-hosted
child filesystem via its per-volume `/svc/fuchsia.fs.Admin` before shutting
down `fvm2` itself.

Components should also declare `lifecycle: { stop_event: "notify" }` and handle
`fuchsia.process.lifecycle.Lifecycle.Stop` on `PA_LIFECYCLE` (`fvm2` does not
currently do so).
