# Protocols in drivers

## What is a protocol?

A protocol is a strict interface definition. In Fuchsia, drivers define and
expose protocols using [FIDL](/docs/concepts/fidl/overview.md), grouped into
FIDL services.

Different classes of devices expose different FIDL services and protocols:

*   A block driver serves the
    [`fuchsia.hardware.block.volume.Service`](/sdk/fidl/fuchsia.hardware.block.volume/volume.fidl)
    FIDL service, whose `volume` protocol
    ([`fuchsia.storage.block.Block`](/sdk/fidl/fuchsia.storage.block/block.fidl))
    includes methods that return the size of the device in blocks and open
    sessions for I/O.
*   A PCI bus driver serves the
    [`fuchsia.hardware.pci.Service`](/sdk/fidl/fuchsia.hardware.pci/pci.fidl)
    FIDL service (`fuchsia.hardware.pci.Device`) to child PCI device drivers.
*   A network hardware driver serves the
    [`fuchsia.hardware.network.driver.Service`](/sdk/fidl/fuchsia.hardware.network.driver/network-device.fidl)
    FIDL service (`fuchsia.hardware.network.driver.NetworkDeviceImpl`) so that
    the generic network device driver can bind to it and serve the
    client-facing [`fuchsia.hardware.network.Device`](/sdk/fidl/fuchsia.hardware.network/device.fidl)
    protocol.

Drivers advertise FIDL services to child drivers using node offers and to
non-driver components using component capability routing (see
[Driver communication](/docs/concepts/drivers/driver_communication.md)).
For high-throughput or low-latency driver-to-driver interfaces, FIDL protocols
can use `@transport("Driver")` over the driver runtime between colocated
drivers, or shared VMOs and non-RPC signaling alongside FIDL control channels.

Note: Legacy drivers also published class aliases under `/dev/class/<class>/...`
in `devfs`. New drivers should advertise FIDL services directly rather than
exposing `devfs` nodes.

## Platform-dependent vs. platform-independent

In many subsystems, a generic core driver sits between applications and the
hardware-specific driver to handle common functionality and avoid duplicating
code across hardware drivers.

For example, the generic `network-device` driver binds to hardware drivers that
implement `fuchsia.hardware.network.driver.NetworkDeviceImpl` and handles
shared functionality such as buffer management, session lifecycle, and client
multiplexing while serving `fuchsia.hardware.network.Device` to clients.

This decoupling keeps hardware-agnostic logic in one core driver while each
hardware driver implements only the platform-specific control and data path.
The same architecture is used across other subsystems, including display
controllers, I<sup>2</sup>C buses, and serial drivers.

## Process and protocol mapping

To understand how Fuchsia isolates drivers while keeping driver-to-driver
communication efficient, compare it with other operating system models:

*   **Monolithic kernels** (such as Linux) run many drivers inside the kernel
    address space. A buggy driver can crash the entire kernel, and a
    compromised driver has privileged access to kernel memory and resources.
*   **Strict single-process-per-driver microkernels** isolate every driver in
    its own process, but require cross-process IPC and context switches even
    between tightly coupled drivers in the same stack.

Fuchsia balances fault isolation and performance using **driver hosts**. A
driver host is a userspace process that hosts one or more driver components.
By default, each driver starts in its own driver host for fault isolation. A
driver can opt into sharing its parent's driver host by setting
`colocate: "true"` in its component manifest (see
[Driver runner](/docs/concepts/components/v2/driver_runner.md#colocation)),
allowing a protocol stack of tightly coupled drivers to run in one process and
communicate over the driver runtime without cross-process overhead.

You can inspect the live node topology, driver host process IDs, and bound
driver component URLs using `ffx driver dump`:

```sh
$ ffx driver dump
[root] pid=4766 fuchsia-boot:///#meta/platform-bus.cm
   [sys] pid=4766
      [platform] pid=4766
         [pt] pid=4766 fuchsia-boot:///#meta/platform-bus-x86.cm
            [acpi] pid=4766
               [acpi-pwrbtn] pid=4766 fuchsia-boot:///#meta/hid.cm
               ...
            [PCI0] pid=4766 fuchsia-boot:///#meta/bus-pci.cm
               [bus] pid=4766
                 ...
                 [00_04_0] pid=4766 fuchsia-boot:///#meta/virtio_ethernet.cm
                    [virtio-net] pid=4766 fuchsia-boot:///#meta/netdevice-migration.cm
                       [netdevice-migration] pid=4766 fuchsia-boot:///#meta/network-device.cm
                          [network-device] pid=4766
        ...
```

Each node in the tree lists the PID of the driver host process and the
component manifest URL of the driver bound to that node.
