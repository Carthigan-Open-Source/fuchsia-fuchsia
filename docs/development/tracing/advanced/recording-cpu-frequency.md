# Recording CPU frequency in a trace

## Overview

Fuchsia tracing can capture CPU frequency changes (referred to as "Processing
Rate" in the kernel) on devices that support Dynamic Voltage and Frequency
Scaling (DVFS). These changes appear as counters in the trace data.

Note: The kernel emits starting values when tracing begins and emits subsequent
samples whenever an operating point (OPP) or processing rate changes.

These tracks are particularly useful when analyzing performance on devices using
RPPM (Relative Performance Power Management), because frequency changes can
significantly affect execution duration.

## Capture the trace

The Zircon kernel handles CPU frequency tracking, which is part of the
`kernel:power` category. Specify this category when starting the trace:

```posix-terminal
ffx trace start --categories "kernel:power"
```

## Understand CPU frequency counters

After you have captured the trace, you can view and analyze the CPU frequency
data in [Perfetto](https://ui.perfetto.dev/):

1.  Open the trace file in Perfetto.
2.  Under the `kernel` process, look for the per-domain power counter tracks
    (where *M* is the decimal 64-bit CPU bitmask for the domain, for example
    `15` for CPUs 0-3):

    *   **`CpuMask:Rate:M`**: Normalized processing rate on a 0-1000 scale
        (where **1000** represents the reference maximum processing rate, and
        lower values scale linearly, for example 524 = 52.4%).
    *   **`CpuMask:Freq:M`**: Nominal clock frequency in **kHz** (for example,
        `1800000` for 1.8 GHz, or `0` if unspecified by the board energy model).
    *   **`CpuMask:OPP:M`**: Active operating performance point control argument
        for the domain.

3.  For CPUs not managed by a power domain (and in older traces), look for the
    legacy per-CPU **`Rate:CPU:N`** counters (where *N* is the CPU core index,
    for example `Rate:CPU:0`).

The normalized "Rate" values are derived from the kernel's internal processing
rate multiplier, scaled by 1000. When only normalized rates are available (such
as legacy `Rate:CPU:N` tracks), multiply the percentage by the maximum frequency
of the CPU to estimate the clock frequency (for example, on a 2.7 GHz core, a
value of 524 corresponds to roughly 1.4 GHz).

## Understand bandwidth demand counters

The `kernel:power` category also includes counters for bandwidth demand, which
are the **Constant BW Demand:CPU:N** counters (where *N* is the CPU core index).

The "Constant BW Demand" counters represent the **Total Deadline Utilization**
(requested CPU bandwidth) for a core. This is the fraction of CPU time requested
by threads with specific timing requirements.

Similar to the processing rate, these counters display values relative to a
normalized scale:

*   A value of **1000** represents the CPU core at **maximum utilization**
    (100%).
*   Lower values represent lower utilization (for example, a value of 750
    represents deadline threads requesting 75% of the core's total capacity).

### Relationship between demand and processing rate

These two counters typically move together:

*   **Constant BW Demand** is the *requirement*: It shows how much work the
    scheduled threads are asking to perform.
*   **Processing Rate** is the *response*: The kernel adjusts the CPU frequency
    based on this demand.

When the bandwidth demand increases, the kernel generally increases the
processing rate (frequency) to ensure the deadlines can be met. When demand
decreases, the processing rate may be lowered.
