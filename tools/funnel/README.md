# funnel

The `funnel` tool is no longer supported and has been removed from the Fuchsia
source tree.

This removal is due to the move to `ffx` over USB by default (which `funnel`
cannot support) and because there are fewer than 3 active users of `funnel`.

## Downloading from CIPD

If `funnel` is still needed, previously published binaries can still be
downloaded from CIPD under `fuchsia/tools/funnel/${platform}` (published for
`linux-amd64`, `mac-amd64`, and `mac-arm64`), though they are no longer updated
or supported.

Using `cipd` (for example, from `depot_tools` or `fx cipd`):

```sh
cipd install 'fuchsia/tools/funnel/${platform}' latest -root <destination-dir>
```

Or using a CIPD ensure file:

```sh
echo 'fuchsia/tools/funnel/${platform} latest' > funnel-cipd-manifest
cipd ensure -ensure-file funnel-cipd-manifest -root <destination-dir>
```
