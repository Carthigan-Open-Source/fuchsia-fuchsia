# bt-snoop

`bt-snoop` is a standalone tool that monitors Bluetooth packets sent to & received by the
local controller. It makes this data available through the `fuchsia.bluetooth.snoop.Snoop`
capability.

## Build

There are two main ways to include the `bt-snoop` package in your build.

1. If complete Bluetooth functionality is required, include it via the
[`core` Bluetooth group](//src/connectivity/bluetooth/BUILD.gn). Also include the
[snoop core shard](//src/connectivity/bluetooth/tools/bt-snoop/meta/bt-snoop.core_shard.cml).

2. If only `bt-snoop` is required, include the package in your build. For example, if using
`fx set`, add:
`--with //src/connectivity/bluetooth/tools/bt-snoop`.
Also include the [snoop eager core shard](//src/connectivity/bluetooth/tools/bt-snoop/meta/bt-snoop-eager.core_shard.cml)
so that the component starts on boot.

## Configuration

`bt-snoop` uses
[structured configuration](https://fuchsia.dev/fuchsia-src/development/components/configuration/structured_config)
capabilities declared in [meta/bt-snoop.cml](meta/bt-snoop.cml):

- `fuchsia.bluetooth.snoop.LogSizeSoftKib` (`uint32`, default `32`): per-device soft buffer limit in KiB (must not exceed `LogSizeHardKib` when `LogSizeHardKib` is non-zero).
- `fuchsia.bluetooth.snoop.LogSizeHardKib` (`uint32`, default `256`): per-device hard buffer limit in KiB (`0` disables the limit).
- `fuchsia.bluetooth.snoop.LogTimeSeconds` (`uint64`, default `60`): per-device minimum packet retention time in seconds.
- `fuchsia.bluetooth.snoop.MaxDeviceCount` (`uint32`, default `8`): maximum number of devices logged (must be non-zero).
- `fuchsia.bluetooth.snoop.TruncatePayload` (`int64`, default `-1`): max retained payload length in bytes (negative disables truncation; `0` truncates to 0 bytes).
