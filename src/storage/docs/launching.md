# Launching Filesystems on Fuchsia

Filesystems on Fuchsia are regular programs that run in userspace. They consume a block device and
a set of options, and produce an export directory with several protocols, first and foremost a
fuchsia.io.Directory representing the root of the filesystem at `/root`.

Platform filesystems are launched as components via the component framework. This is supported by
`fs_management` libraries in both C++ and Rust.

All platform filesystems share a common export directory structure. For single-volume filesystems,
the basic entries are:

```
/fuchsia.fs.Admin
/root
```

`fuchsia.fs.Admin` provides the ability to shut down a filesystem instance, and `root` is the root
of the filesystem (multi-volume filesystems such as Fxfs expose `volumes` and
`fuchsia.fs.startup.Volumes` instead of a single `root`). Inspect data is published via
`fuchsia.inspect.InspectSink`. Other platform filesystems may include additional entries; for
example, legacy blobfs provides `/fuchsia.update.verify.ComponentOtaHealthCheck`.

## Launching filesystems with fs_management

Filesystems are launched using the `fs_management` libraries in C++ or Rust (see
`//src/storage/lib/fs_management`), which take a block device handle, component configuration, and
mount options. Mounting returns an RAII handle to the running filesystem with which you can unmount
and access the export directory or data root (or individual volumes, for multi-volume filesystems
such as Fxfs).

The block device should be opened as read-write unless you configure the filesystem to be in
read-only mode. One option for block device paths to open is in `/block` (or `/debug_block`), which
is an enumerated list of block devices Fuchsia knows about (starting at `000` and counting up).
It's populated in the order that the drivers are bound, which is _not_ consistent across boots. You
can inspect discovered block devices and their source paths using `lsblk` on the command line.

If you are launching a filesystem on a ramdisk, you can use the ramdisk functions to get the
ramdisk path.

To bind the filesystem root into your local namespace, create a namespace binding at a non-existing
path in your namespace. Note: This path is process local! Only your process sees the namespace, and
a new one is created for every process. See `//docs/concepts/process/namespaces.md` for more
information.

Mount options contain a union of all possible filesystem configuration. That is, not all filesystems
support all options, so make sure that the filesystem you are launching supports the options you use
or it may fail to launch.

Filesystems can be configured as either dynamic children in a collection or static children in the
realm. For a dynamic child, `fs_management` connects to its exposed directory via
`fuchsia.component.Realm` and creates a new instance if one with the given name does not exist. For
a static child, `fs_management` connects directly to its exposed directory.

A shard is provided for cml files to include if they plan to launch filesystems as dynamic children
at `//src/storage/lib/fs_management/client.shard.cml`. The default collection name using this
shard is `fs-collection`.

Launching a filesystem using a component collection:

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

## Launching a filesystem as a component

This section has a detailed description of how fs_management launches platform filesystem
components. It's intended for filesystem developers - if you just want to mount a filesystem, in
code, see the previous section.

Platform filesystems (such as fxfs, f2fs, fatfs, and legacy blobfs, minfs, and fvm) are launched as
components. For an example component manifest, see `//src/storage/fxfs/meta/fxfs.cml` (or
`//src/storage/blobfs/bin/meta/blobfs.cml` for a single-volume example).

When a filesystem component is launched, it starts in a partially configured state and exposes
`fuchsia.fs.startup.Startup` in its exposed directory. Filesystems need two things to run - a set
of options and a block device handle. This protocol provides methods for `Start`, as well as
`Format` and `Check`, which take the block device and a set of options as arguments.

`Start` returns once the filesystem is launched. Before this point, it's expected that filesystems
queue incoming open requests to be processed once `Start` is called. In blobfs, this is done by
selectively calling Serve on parts of the export directory at a time. If a `Start` call fails,
`fs_management` returns the error to the caller.

Filesystems that are launched as components are also expected to consume an extra startup handle,
PA_LIFECYCLE. This handle is the server end of a fuchsia.process.lifecycle.Lifecycle protocol,
which the component framework can use to send shutdown requests.
