# Stressor

This stressor is designed to be run as a component. It continually stresses the filesystem
(whatever persistent storage happens to be configured) with various random operations.

There are three runtime modes (`Gentle`, `Aggressive`, and `Mobile`) within the same
binary/component, selected via `/data/config.json`. By default the `Gentle` mode is used.

## Gentle variant

This is the default variant designed to exercise the filesystem continuously on long-running
systems. It concurrently opens, closes, creates, unlinks, reads, writes (including sparse offsets
and middle-of-file overwrites), truncates, and syncs ~3,000 files (`> DIRENT_CACHE_LIMIT`), cycling
volume usage between 80% and 100% (`ENOSPC`) so average disk utilization stays near 90%.

`StorageFull` (`ENOSPC`) is tolerated only on potentially space-allocating operations; any other
unexpected I/O error (including failures to unlink, read, or truncate to zero at `ENOSPC`) panics
immediately. Pair with a `data` volume byte limit (`data_maximum_bytes`) on shared Fxfs partitions
when `/blob` needs guaranteed headroom for OTAs.

To include it, you will need to use a product that includes a session, such as `workbench_eng`.
Make sure the package is included in the package set, e.g. add the following to your `fx set`
invocation:

```
--with //src/storage/stressor
```

You can then launch it with:

```
ffx session add fuchsia-pkg://fuchsia.com/storage_stressor#meta/storage_stressor.cm \
    --name storage_stressor
```

You can add the `--persist` option to make it launch after a reboot.

You can monitor its progress using `fx log`.

## Aggressive variant

This is designed to run in the background and induce significant device activity that is not cache
friendly. This will perform open-read-close, open-write-close and truncate operations.
This version creates 4000 files to stay above `DIRENT_CACHE_LIMIT` (2000) and selects randomly from
the oldest files outside `DIRENT_CACHE_LIMIT` to ensure that reads don't end up hitting cached
handles which may have warm page caches.

The aim of this variant here is to provide a load source that exacerbates fragmentation of files and
free space to allow for benchmarking of improvements in this area. It is enabled the same as the
default (gentle) variant above.

This variant is configured with a target amount of free space by writing a JSON file to disk:

```
# Replace the number  with an appropriate amount of free bytes to affect free-space fragmentation.
# The following values have been used in benchmarks.
$ echo '{"Aggressive":{"target_free_bytes":0}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Aggressive":{"target_free_bytes":4194304}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Aggressive":{"target_free_bytes":16777216}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Aggressive":{"target_free_bytes":67108864}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Aggressive":{"target_free_bytes":268435456}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Aggressive":{"target_free_bytes":1073741824}}' > /data/persistent/storage_stressor:0/data/config.json
$ power reboot
```

You can monitor its progress using `fx log`.

Note that this variant is designed to fill up the disk.
If you don't make the disk large enough, it is unlikely that many files will be large enough to
write out all 4000 files with a sufficiently large size.
It may be useful to start the emulator with a larger image size. e.g. 800MB-2GiB:

```
$ fx build
$ IMAGE_SIZE=838860800 fx qemu -k -N -a x64 # 800MiB
$ IMAGE_SIZE=4294967296 fx qemu -k -N -a x64 # 4GiB
```

You can inspect the logical and device IO ratios for the data partition via:

```
$ ffx inspect show bootstrap/fshost/fxfs
```

## Mobile variant

This variant models empirical mobile storage workloads to reproduce
real-world fragmentation even at low-to-moderate disk utilization:

- **Cold immutable anchors (~55% of target used bytes):** Larger files (`128 KiB..16 MiB`) written
  in `512 KiB` batches and never deleted once created, pinning blocks across the address space.
- **Hot-skewed churn (~3% of mutable files receive ~90% of mutations):** Mix of SQLite-like
  `4..16 KiB` random in-place overwriters, `data`-like small incremental appenders, and large
  `256 KiB..1.75 MiB` churn files.
- **Bimodal write sizes (~72% `<= 16 KiB`, ~9% `>= 252 KiB`):** Matching typical mobile allocation
  histograms.

Enable via `/data/config.json` at different fill targets (e.g. 20%, 60%, 85%). When switching from
`Gentle` or `Aggressive` mode, clear any existing numeric stressor files in `/data` first so cold
anchor and mutable fill quotas start cleanly:

```
$ echo '{"Mobile":{"target_fill_percent":20,"cold_bytes_percent":55}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Mobile":{"target_fill_percent":60,"cold_bytes_percent":55}}' > /data/persistent/storage_stressor:0/data/config.json
$ echo '{"Mobile":{"target_fill_percent":85,"cold_bytes_percent":55}}' > /data/persistent/storage_stressor:0/data/config.json
```
