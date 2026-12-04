# Intel Framebuffer Display Driver

This is a simple display driver for Intel GPUs that uses the framebuffer
configured by the bootloader. It is a fallback driver used when
`intel-display` does not bind (for unsupported GPUs, or when `intel-display`
is disabled).

## Manual testing

We do not currently have automated integration tests. Behavior changes in this
driver must be validated using this manual test.

Start with a [supported Intel device][fuchsia-hardware-support].

Because `framebuffer-intel-display` is a fallback driver, it binds to any Intel
PCI display device automatically whenever `intel-display` (or another
non-fallback driver) does not bind.

1. Prevent `intel-display` from binding, either by disabling it (`ffx driver
   disable`) or by replacing the PCI device IDs in
   `src/graphics/display/drivers/intel-display/meta/intel-display.dml` with
   `"0xFFFF"`:

   ```
   {
       name: "pci",
       service: "fuchsia.hardware.pci.Service",
       primary: true,
       bind: {
           pci: {
               vid: "fuchsia.pci.VID.INTEL",
               did: [
                   // Only keep a placeholder. No Intel display device will bind to this driver.
                   "0xFFFF",
               ],
           },
       },
   }
   ```

2. Build Fuchsia, and flash or OTA the target.

   ```posix-terminal
   fx build
   ffx target flash # or `fx ota`
   ```

3. Launch the `squares` demo in the `display-tool` test utility.

   ```posix-terminal
   ffx target ssh -- display-tool squares
   ```

4. Add the following footer to your CL description, to document having
   performed the test.

   ```
   Test: ffx target ssh -- display-tool squares
   ```

These instructions will work with a `workbench_eng.x64` build that includes the
`//src/graphics/display:tools` GN target. The `//src/graphics/display:tests`
target is also recommended, as it builds the automated unit tests. Debug
assertions, which are extensively used in display drivers, are only enabled in
debug builds.

```posix-terminal
fx set workbench_eng.x64 --debug --with //src/graphics/display:tools \
    --with //src/graphics/display:tests
```

[fuchsia-hardware-support]: https://fuchsia.dev/fuchsia-src/reference/hardware/support-system-config
