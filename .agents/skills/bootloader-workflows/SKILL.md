---
name: bootloader-workflows
description: >
  Flashes, RAM-boots, or performs one-time bootstrap setup of physical Fuchsia
  devices with the board-agnostic fx and ffx tools, and describes what a new
  board needs to support flashing. Use when flashing a Fuchsia product bundle
  to hardware, preparing a new board for Fuchsia, or writing docs and skills
  that tell users or agents how to flash. Don't use for emulators (use the
  `manage-emulator` skill) or for updating a device that is already running
  Fuchsia (use an OTA).
---

# Bootloader workflows

Flashing is the same on every board. The product bundle's flash manifest
describes the board's partitions, so the flashing tools themselves don't need
any board-specific logic.

* One-time board setup (bootloader, partition layout): `fx bootstrap` (see
  [One-time bootstrap](#one-time-bootstrap)).
* Flash the current in-tree build: `fx flash`.
* Flash a specific product bundle: `ffx target flash -b <product_bundle>`.
* RAM-boot without writing to storage: `ffx target bootloader boot`, or `ffx
  target bootloader -b <product_bundle> boot` for a specific product bundle.
  Note that `-b` goes before `boot`, not after it.
* Update a device that is already running Fuchsia: `fx ota`.

## fx flash vs ffx target flash

Prefer `fx flash` when flashing an in-tree `fx` build. It runs `ffx target
flash` underneath, but also:

* Ignores a default target that isn't currently discoverable, for example when a
  device in fastboot enumerates without its Fuchsia nodename.
* Builds incrementally first, if the incremental workflow is enabled.
* Finds the current build's product bundle even if `ffx` has no product
  configured.

Both the in-tree `ffx` and `fx flash` use the device chosen with `fx
set-device`. One exception: `fx flash` treats a `serial:<serial>` device as
undiscoverable and ignores it, so pass the serial explicitly with `fx flash -s
<serial>` in that case.

Use `ffx target flash -b <product_bundle>` to flash an explicit product bundle,
such as one from outside the current build.

When more than one device is connected, use `fx flash -s <serial>`, or put `-t
<serial>` before the `target` subcommand for `ffx`:

```posix-terminal
ffx -t <serial> target flash -b <product_bundle>
```

## Avoid board-specific flashing scripts

Don't run, recommend, or create new board-specific wrappers such as `fx
flash-<board>` or `fx boot-<board>` to flash or RAM-boot a Fuchsia product
bundle. Some boards previously created custom scripts, but they are brittle and
tend to fall out of sync. `ffx` is the source of truth for how to flash or boot
a product bundle. If a device needs new functionality in order to flash, add it
to `ffx` rather than to a custom script.

## One-time bootstrap

Note: `fx bootstrap` is currently only available in internal checkouts. In a
public checkout, follow the board's setup guide under
`//docs/development/hardware/` instead. If an open-source board ever needs it,
`fx bootstrap` can be moved to `fuchsia.git`.

Some boards need a one-time setup step before `ffx target flash` works, such as
installing a Fuchsia-compatible bootloader or setting up the partition table.
`fx bootstrap` does this in one command:

```posix-terminal
fx bootstrap --board <board>
```

`fx bootstrap` requires an active `fx set` build directory. If `--board` is
omitted, it uses the build's board name, which doesn't always identify the
hardware. For example, a generic board used with `--main-pb` won't match any
bootstrap backend. Pass `--board` explicitly when in doubt. To see a board's own
options, put them after `--`:

```posix-terminal
fx bootstrap --board <board> -- --help
```

Bootstrap only needs to run once per device, or again after the device has been
reflashed with a non-Fuchsia image. Don't run it before every flash.

## Flashing

1.  Put the device in fastboot mode. If it is already running Fuchsia:

    ```posix-terminal
    ffx target reboot -b
    ```

    Otherwise, use the board's button combination or serial console as described
    in its setup guide.

2.  Make sure the device is visible in fastboot mode:

    ```posix-terminal
    ffx target list
    ```

3.  Flash it:

    ```posix-terminal
    fx flash
    ```

`ffx target flash` stages the host's SSH key automatically, and the device
reboots into Fuchsia once flashing finishes.

## Agent notes

* Flashing erases all userdata on the device. To update device software without
  erasing userdata, perform an OTA instead.
* Flashing can take several minutes. Run it as a background task with a long
  notification timeout instead of polling.
* If flashing fails, check `ffx target list` and the device's serial console
  before retrying. A device that dropped out of fastboot mid-flash usually needs
  to go back into fastboot manually.

## Board bringup

To make a new board flashable with the standard tools, it needs:

1.  **An `fx bootstrap` backend**, if the board needs one-time setup before `ffx
    target flash` can work.
2.  **All updatable partitions in the product bundle.** For very early bringup
    it's fine to leave out firmware and flash only the Fuchsia images. Before
    the board is widely used, the product bundle should also include firmware,
    so that every board ends up in the same state.
3.  **A way to pass in SSH keys during flashing**, specified by the product
    bundle. If the board needs a new mechanism, extend `ffx` to support it.

## References

* [Flash a device](/docs/development/tools/ffx/workflows/flash-a-device.md)
* [Hardware setup guides](/docs/development/hardware/README.md)
