# Storage Cookbook

This document contains a list of tasty^W handy recipes for developing Fuchsia's storage stack.  The
intended audience is members of the Storage team, filesystem developers, et cetera.

## Attach a host file as a block device to QEMU

```shell
touch /tmp/blk.bin
truncate -s $((1024 * 1024 * 64)) /tmp/blk.bin
fx qemu -kN -- -drive file=/tmp/blk.bin,index=0,media=disk,cache=directsync
```

The above 64M block device will then appear as a block device in Fuchsia (and can be found using
`lsblk`).

## Reformatting a block device

Note that this is destructive and can only be done on a block device which isn't currently mounted.
`mkfs` (via `fs_realm`) currently requires a legacy devfs `device_controller` path, which modern
DFv2 block drivers (including QEMU's AHCI driver) do not expose.

Note: These commands are all run from the Fuchsia shell.

```shell
# First, list known block devices.
lsblk
...
001  64M                                              /svc/fuchsia.hardware.block.volume.Service/001
...

# Format a legacy devfs block device:
mkfs <DEVFS_PARTITION_PATH>/device_controller <fs_type>
```

## Mounting a filesystem

A limited version of command line filesystem mounting is supported on Fuchsia for debugging
purposes. The mount command can launch filesystems and place them in the `/mnt` directory, where
they can be accessed with that path prefix.

Note that this can only be done on a block device which isn't currently mounted, and which is
formatted appropriately. Like `mkfs`, `mount` via `fs_realm` currently requires a legacy devfs
`device_controller` path.

Note: These commands are all run from the Fuchsia shell.

```shell
# First, list known block devices.
lsblk
...
001  64M                                              /svc/fuchsia.hardware.block.volume.Service/001
...

# Mount a legacy devfs block device:
mount <DEVFS_PARTITION_PATH>/device_controller /mnt/minfs

# Use it!
echo "hello world!" >> /mnt/minfs/file
mkdir /mnt/minfs/dir
cat /mnt/minfs/file
ls /mnt/minfs

# When you're done, you can unmount it.
umount /mnt/minfs
```

## Increasing the size of QEMU images

```shell
$ IMAGE_SIZE=… fx qemu …
```
