# Block device testing

Warning: All of the following tests are destructive, and they may not
ask for confirmation before executing. Run at your own risk.

Note: Make sure the target block device is not mounted or in use by `fshost`
before running destructive tests against it.

## Protocol testing

`blktest` is an integration test that may be used to check adherence to the
block protocol.

```shell
$ blktest -d /block/000/fuchsia.storage.block.Block
```

## Filesystem testing

The filesystem integration test suites (`//src/storage/fs_test`) run as
hermetic component tests against ramdisk/ram-nand devices (for example,
`fxfs-fs-tests`, `minfs-fs-tests`, and `f2fs-fs-tests`) and can be run with
`fx test`:

```shell
$ fx test fxfs-fs-tests
```

## Correctness testing

`iochk` is a tool that pseudorandomly reads and writes to a block device to check for errors.

```shell
$ iochk -bs 32k -t 8 /block/000/fuchsia.storage.block.Block
```

## Performance testing

`iotime` is a benchmarking tool that tests the read and write performance of block devices.

```shell
$ iotime read fifo /block/000/fuchsia.storage.block.Block 64m 4k
```


