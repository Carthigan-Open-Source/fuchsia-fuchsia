# Everything between power on and your component

WARN: This document has not been reviewed recently and many details may be
stale.

This document aims to detail, at a high-level, everything that happens between
machine power on and software components running on the system.

Outline:

- [Kernel](#kernel)
- [Initial processes](#initial-processes)
- [Component manager](#component-manager)
- [Initial system components](#v2-components)

## Kernel {#kernel}

The process for loading the Fuchsia kernel (zircon) onto the system varies by
platform. At a high level the kernel is stored in the
[ZBI][glossary.zircon boot image], which holds
everything needed to bootstrap Fuchsia.

[Once the kernel (zircon) is running on the system][bootloader-and-kernel] its
main objective is to start [userspace][userspace], where processes can be run.
Since zircon is like a [microkernel][micro-kernel], it doesn't have to do a whole
lot in this stage (especially compared to Linux). The executable for the first
user process is baked into the kernel, which the kernel copies into a new
process and starts. This program is called [userboot][userboot].

## Initial processes {#initial-processes}

Userboot is carefully constructed to be [easy for the kernel to
start][userboot-loading], because otherwise the kernel would have to implement a
lot of [process bootstrap functionality][process-bootstrap] (like a library
loader service) that would never be used after the first process has been
started.

Userboot’s job is really straightforward, to find and start the next process.
The kernel gives userboot a handle to the ZBI, inside of which is the
[bootfs][glossary.bootfs] image. Userboot reads through the ZBI to find the bootfs image,
decompresses it if necessary, and copies it to a fresh
[vmo][glossary.virtual memory object]. The bootfs
image contains a read-only filesystem, which userboot then accesses to find an
executable and its libraries. With these it starts the next process, which is
[component manager][component-manager].

Userboot may exit at this point, unless the userboot.shutdown option was given
on the [kernel command line][kernel-command-line].

Component manager, the next process, is [dynamically linked][dynamic-linking] by userboot. This
makes it a better home than userboot for early boot complex logic, as it can use
libraries. Because of this component manager runs various FIDL services for its children,
the most notable of which for boot purposes is bootfs, a [FIDL-based filesystem][fuchsia-io]
backed by the bootfs image that userboot decompressed. It also finishes parsing the ZBI and
decommits unnecessary pages, and uses the extracted information to host item, item factory, and
argument services.

Component manager marks its process as [critical][critical-processes], which means that if
something goes wrong and it crashes, the [job][job] that it is in is killed. As it runs in
the root job which has the special property that if it is killed the kernel force restarts the
system, component manager crashing will cause a reboot.

## Component manager {#component-manager}

[Component manager][component-manager] is the program that drives the
component framework. This framework controls how and when programs are run and
which capabilities these programs can access from other programs. A program run
by this framework is referred to as a [component][glossary.component].

The components that component manager runs are organized into a tree. There is a
root component, and it has two children named bootstrap and core. Bootstrap's
children are the parts of the system needed to get the system functional enough
to run higher-level software that includes the user experience.

The root, bootstrap, and core components are non-executable components, which
means that they have no program running on the system that corresponds to them.
They exists solely for organizational purposes.

![A diagram showing that fshost and driver manager, are children of the
bootstrap component and core and
bootstrap are children of the root component](images/v2-topology.png)

## Initial system components {#v2-components}

### Background

There are two important components under bootstrap, fshost and driver manager.
These two components work together to bring up a functional enough system for
the [session](/docs/glossary/README.md#session-component), which then starts
up all the user-facing software.

#### driver manager

[Driver manager][glossary.driver manager] is the component responsible for finding
hardware, running drivers to service the hardware, and exposing a handle for
[devfs][devfs] to Fuchsia. Devfs is being deprecated in favor of services,
which a driver exposes directly. (see [Driver Communication][driver-communication])

Drivers are run by [driver hosts][glossary.driver host], which are child processes that
driver manager starts. Each driver is a dynamic library stored in either bootfs
or a package, and when a driver is to be run it is dynamically linked into a
driver host and then executed.

The drivers stored in packages aren't available when driver manager starts, as
those are stored on disk and drivers must be running before block devices for
filesystems can appear. Before the filesystems are loaded, only drivers in the
Zircon Boot Image (ZBI) can be loaded and run. The Driver Index is a component
that knows where all of the drivers live in the system. The Driver Index will
let Driver Manager know when base packages have finished loading and it has
found base drivers.

#### fshost

[`fshost`][fshost] is responsible for finding block devices, starting partition
and volume manager components, and [exposing storage capabilities][fshost-exposes]
to the rest of Fuchsia. It watches `fuchsia.hardware.block.volume.Service`
instances published by boot storage drivers under `#boot-drivers`.

As `fshost` discovers non-removable block devices, it inspects partition labels,
type GUIDs, and [on-disk magic headers][fshost-magic-headers]. When a disk
contains a GPT, `fshost` starts a `gpt2` component and watches its
`fuchsia.storage.partitions.PartitionService` for individual partitions. It then
mounts the system storage container:

* **Fxfs (default)**: Starts [Fxfs][fxfs], mounts the `blob` volume (Fxblob),
  and unlocks and mounts the encrypted `data` volume using `fxfs-crypt`.
* **FVM**: On [FVM][glossary.fuchsia-volume-manager] builds, starts `fvm2` with
  integrated [zxcrypt][zxcrypt] encryption when enabled, and mounts
  [blobfs][blobfs] and a data filesystem such as [minfs][minfs].

### Startup sequence

Component manager generally starts components lazily on-demand in response to
something accessing a capability provided by the component. Components may also
be marked as "eager", which causes the component to start at the same point its
parent starts.

During boot, `#boot-drivers` publishes block devices via
`fuchsia.hardware.block.volume.Service`, and `fshost` starts GPT and Fxfs (or
`fvm2`) while queuing incoming capability requests until `blob` and `data`
mount. `pkg-cache` then connects to `fshost`'s `blob-exec` directory and blob
protocols, loads `system_image`, and serves base packages via `base_resolver`
so component manager can start `core` and the rest of userspace.

TODO(https://fxbug.dev/42053321): This diagram is no longer accurate as of
https://cs.opensource.google/fuchsia/fuchsia/+/124f955ae0d1db1c7e991684c7e8a9b4528d6806.

![A sequence diagram showing the startup sequence between fshost and driver
manager.](images/boot-sequence-diagram.png)

## Boot complete

At this point, the system is ready to launch additional components through FIDL
protocols and services, or by directly launching them with services provided by
component_manager.

[glossary.bootfs]: /docs/glossary/README.md#bootfs
[glossary.virtual memory object]: /docs/glossary/README.md#virtual-memory-object
[glossary.zircon boot image]: /docs/glossary/README.md#zircon-boot-image
[glossary.component]: /docs/glossary/README.md#component
[glossary.driver manager]: /docs/glossary/README.md#driver-manager
[glossary.driver host]: /docs/glossary/README.md#driver-host
[glossary.fuchsia-volume-manager]: /docs/glossary/README.md#fuchsia-volume-manager
[glossary.realm]: /docs/glossary/README.md#realm
[glossary.outgoing-directory]: /docs/glossary/README.md#outgoing-directory
[blobfs]: /docs/concepts/filesystems/blobfs.md
[bootloader-and-kernel]: /docs/concepts/process/userboot.md#boot-loader-and-kernel-startup
[component-manager]: /docs/concepts/components/v2/component_manager.md
[critical-processes]: /reference/syscalls/job_set_critical.md
[devfs]: /docs/development/drivers/concepts/device_driver_model/device-model.md
[driver-communication]: /docs/concepts/drivers/driver_communication.md
[dynamic-linking]: https://en.wikipedia.org/wiki/Dynamic_linker
[fs-mount]: /docs/concepts/filesystems/filesystems.md#mounting
[fshost]: /docs/concepts/filesystems/fshost.md
[fshost-exposes]: /src/storage/fshost/meta/base_fshost.cml
[fshost-magic-headers]: /src/storage/lib/fs_management/rust/src/format.rs
[fuchsia-io]: https://fuchsia.dev/reference/fidl/fuchsia.io
[fxfs]: /docs/concepts/filesystems/filesystems.md#fxfs
[job]: /docs/reference/kernel_objects/job.md
[kernel-command-line]: /docs/reference/kernel/kernel_cmdline.md
[memfs]: /docs/concepts/filesystems/filesystems.md#memfs_an_in-memory_filesystem
[micro-kernel]: https://en.wikipedia.org/wiki/Microkernel
[minfs]: /docs/concepts/filesystems/minfs.md
[process-bootstrap]: /docs/concepts/process/program_loading.md
[userboot-loading]: /docs/concepts/process/userboot.md#kernel-loads-userboot
[userboot]: /docs/concepts/process/userboot.md
[userspace]: https://en.wikipedia.org/wiki/User_space
[wait-for-system]: /src/devices/bin/driver_manager/driver_loader.cc?l=123&drc=62174108e02c85feb7a18df5cc03dcf8ec7d8625
[zxcrypt]: /docs/concepts/filesystems/zxcrypt.md
