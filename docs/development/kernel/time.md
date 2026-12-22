# Time units

## Userspace exposed time units

*zx\_time\_t* is in nanoseconds.

Use [`zx_clock_get_monotonic()`] to get the current time as the number of nanoseconds since boot.

## Kernel-internal time units

Kernel time values are in nanoseconds.

When writing code that will run in the kernel, to read the current monotonic clock value, use
`current_mono_time()` from `//zircon/kernel/platform/timer.rs`:

```rust
use crate::platform_rs::timer::current_mono_time;

let now = current_mono_time();
```

[`zx_clock_get_monotonic()`]: /reference/syscalls/clock_get_monotonic.md
