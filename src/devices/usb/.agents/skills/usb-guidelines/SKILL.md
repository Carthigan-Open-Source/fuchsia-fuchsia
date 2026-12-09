---
name: usb-guidelines
description: >
  Authors and reviews Fuchsia USB, USB-VSOCK, FFX-over-USB, Type-C/TCPC, PHY,
  and USB end-to-end changes for teardown safety, DMA and barrier correctness,
  USB specification and hardware databook invariants, reference implementation
  parity, power and wake-lease balance, and test determinism. Use when editing
  or reviewing USB drivers, USB FIDL, USB-VSOCK/FFX USB transports, vendor USB
  or TCPC drivers, Honeydew USB/fastboot/FFX-over-USB code, or USB E2E tests.
  Do NOT use as a standalone review orchestrator (use /review instead), for
  ADB-only framing or host-ADB rules (use adb-guidelines), or for general C++,
  Rust, Python, or Lacewing style covered by dedicated language skills.
---

# Fuchsia USB guidelines

Apply these rules when authoring or reviewing USB controllers, PHYs, Type-C and
TCPC drivers, `usb-peripheral`, `usb-bus`, USB function and class drivers,
USB-VSOCK and FFX-over-USB components, Honeydew USB transports and affordances,
and USB end-to-end tests across `fuchsia.git` and `vendor/google`.

Defer general C++, Rust, Python, DFv2 file layout, generic suspendable
boilerplate, Starnix kernel core rules, and general Lacewing or Honeydew
scaffolding to their dedicated skills.

## Trace beyond the diff

Most severe USB driver and state-machine bugs live in unchanged neighbors or
callers:

- **Unchanged callers:** For every modified function, field, or helper, check
  existing callers in the tree to see if they now execute more often, in a new
  power or connection state, or with changed semantics.
- **Stack neighbors:** Trace the chain the change sits in (`TCPC/PMIC -> PHY ->
  controller -> usb-peripheral / usb-bus -> function or class drivers ->
  host/userspace transports such as FFX, VSOCK, ADB, and Honeydew`) and verify:
  - A real neighbor invokes any newly added API or handler (not dead code on
    hardware driven only by unit tests).
  - No neighbor silently resets or undoes the state programmed by this change.
  - Neighbors recover cleanly if this component tears down, resets, or switches
    roles.
- **Power-resource state table:** On every behavioral USB driver CL (even when
  no power code appears in the diff), trace `state -> held resources (clocks,
  resets, power domains, regulators, wake leases, bandwidth votes, external
  chips) -> release site`, confirm every error and early-return path releases
  what it acquired, and verify whether system suspend is intended in each state.
- **Dispatchers and teardown continuations:** Justify any `allow_sync_calls` or
  extra dispatcher with the concrete blocking call requiring it, and prefer
  continuing work after teardown completes rather than interleaving new work
  with an in-flight teardown.

## Teardown, unbind, and async lifecycle

- **Parent-outlives-child teardown:** In DFv2 `Stop()`, DFv1 `DdkUnbind()`, and
  destructors, cancel and drain every pending transfer, callback context
  (`complete.ctx`), raw pointer, and pinned VMO handed to parent HCI or DCI
  drivers before destroying driver state. Verify both top-down teardown and
  bottom-up child-first teardown.
- **DMA-safe buffer lifetimes:** Never complete requests or call
  `UnregisterVmos` / unpin BTI pages while hardware DMA may still touch the
  buffer. Before writing a new controller or endpoint command, check its
  command-active busy bit (such as `CMDACT == 0`), and distinguish a skipped
  command write from a post-write poll timeout: roll back TRB/DMA software state
  when the write was skipped, and quarantine in-flight requests (retaining BTI
  pins without zeroing descriptors) when hardware may still execute a written
  command or an endpoint halt times out until a full controller reset completes.
- **Ordered endpoint and configure transitions:** Serialize overlapping
  configure, unconfigure, alt-interface, and `Stop()` transitions. Enforce
  `CancelAll -> DisableEndpoint -> UnregisterVmos` ordering with idempotent
  `DisableEndpoint` on already-disabled or tearing-down endpoints. Roll back
  partial multi-step resource or endpoint acquisition on error, keep lifecycle
  and power transitions symmetric (`stopping`/`stopped`, `configured`
  true/false, power on/off), commit state flags only after all fallible steps
  succeed, distinguish planned shutdown/stop from unexpected runtime
  disconnects, and reset retry or backoff counters only after a sustained
  healthy state rather than on a transient half-completed transition.
- **Disconnect completion handling:** Return requests to the free pool without
  re-queueing on disconnect, cancellation, or disabled-endpoint state
  (`ZX_ERR_IO_NOT_PRESENT`, `ZX_ERR_CANCELED`, `ZX_ERR_BAD_STATE`) so function
  drivers park requests instead of spinning in tight RX re-queue loops when
  unconfigured, and never submit new `QueueRequests` after `CancelAll`,
  `DisableEndpoint`, or during shutdown/unconfigure teardown. Reject requests on
  disabled or disconnected endpoints with `ZX_ERR_IO_NOT_PRESENT` (logged at
  debug, not error, when confirming expected teardown/disconnect state).
- **Async and sync FIDL client lifetimes:** Because one-way
  `Endpoint.QueueRequests` maps `ZX_ERR_PEER_CLOSED` to `ZX_OK`, hook one-shot
  `EndpointClient::SetOnUnbind` / `on_fidl_error` to reclaim popped requests.
  Never pass a stack-local or externally owned event handler pointer to an async
  `fidl::SharedClient` (or `fidl::WireSharedClient`) without
  `fidl::ObserveTeardown(...)` synchronization or explicit dispatcher/loop
  shutdown before scope exit; reserve `fidl::ShareUntilTeardown(shared_ptr)` for
  heap-allocated `std::shared_ptr` handlers (or transfer ownership via
  `std::unique_ptr`). Never discard async two-way `fidl::Client` or
  `fidl::SharedClient` calls, and never silently ignore (via `(void)`)
  `fidl::Result` errors from state-changing two-way `fidl::SyncClient` calls
  (`Configure`, `Deconfigure`, `DisableEndpoint`, `CancelAll`) unless failure is
  provably benign.

## Locking, concurrency, and hot-path performance

- **No locks across callbacks or awaits:** Never hold a controller or endpoint
  mutex across outgoing FIDL or Banjo notifications (`SetConnected`,
  `RequestComplete`, `Control`) or `.await` points where re-entrancy or
  cancellation can deadlock or clobber state. Avoid synchronous FIDL calls
  between colocated drivers sharing a synchronized dispatcher.
- **Stale peer isolation and async captures:** Scope state-mutating handlers to
  the active peer instance or generation counter so delayed messages from an
  unbound child or watcher cannot corrupt a newly bound instance. Never capture
  stack locals by reference across async operations that can return early on
  disconnect.
- **Allocation-free, lock-free data path:** Keep per-packet completion hot paths
  free of heap allocations and mutex contention. Use `std::memory_order_relaxed`
  on standalone transfer or diagnostic counters (never on atomics that
  synchronize non-atomic state). Expose hot-path metrics via lazy Inspect nodes
  ([usb-inspect](/src/devices/usb/lib/usb-inspect/), with `lazy_node_` declared
  as the last class member in C++, or `record_lazy_child` in Rust) rather than
  hot-path property writes, and never drive driver control flow from Inspect
  state.

## Non-coherent DMA, memory barriers, and buffers

- **Non-coherent DMA cache coherency:** Clean and invalidate newly allocated
  cached contiguous DMA buffers and rings
  (`dma_buffer::BufferFactory::CreateContiguous(..., CacheOptions::kEnabled)` /
  `zx::vmo::create_contiguous`) before exposing physical addresses to hardware
  so dirty zero cache lines cannot evict over device DMA writes. Invalidate CPU
  cache before reading device-written DMA memory on non-coherent platforms.
  Allocate structures where CPU and hardware write adjacent fields within the
  same cache line uncached (`CacheOptions::kDisabled`) or cache-line-isolated.
- **Explicit DMA and MMIO barriers:** `fdf::MmioBuffer::Write32` places its
  post-store `mmio_hw_mb()` barrier *after* the store only under its default
  synchronized ops, and `hwreg::RegisterBase::WriteTo(reg_io)` delegates
  directly to `reg_io->Write(...)` (emitting a post-store barrier only when
  backed by a synchronized `fdf::MmioBuffer`, and no barrier when backed by
  `hwreg::RegisterMmio` or `fdf::MmioBuffer::GetUnsynchronizedOps()`). Insert
  explicit barriers matching
  [`memory_barriers.h`](/sdk/lib/memory_barriers/include/lib/memory_barriers/memory_barriers.h)
  and Rust [`mmio`](/sdk/lib/driver/mmio/rust/src/mmio.rs)
  (`Mmio::write_barrier`, `Mmio::read_barrier`, `MmioExt::read_back`):
  - Use `DSB` barriers (`WriteDataSynchronizationBarrier`, `BarrierAfterFlush`,
    `ReadDataSynchronizationBarrier`, `BarrierBeforeInvalidate`,
    `BarrierBeforeRelease`) when ordering normal memory against MMIO doorbells,
    event-ring MMIO ACKs, cache maintenance, or BTI unpin/quarantine release.
  - Use `DMB` barriers (`WriteDataMemoryBarrier`, `ReadDataMemoryBarrier`) for
    memory-to-memory ordering inside coherent or uncached descriptor rings.
- **No side effects in debug asserts:** Flag any side effect (especially
  `zx_pmt_unpin()` / `zx::pmt::unpin()`, register writes, locks, or state
  transitions) inside `ZX_DEBUG_ASSERT(...)`, which compiles out in release
  builds.
- **Zero-copy FIDL buffers and Banjo sunset:** Keep data-plane transfers on
  pre-registered `vmo_id`s and do not add new Banjo
  (`//sdk/banjo/fuchsia.hardware.usb*`) dependencies. Recycle popped requests on
  every error path, reject unsupported multi-region scatter-gather (`data.size()
  > 1`, preserving valid 0-length transfers) when bypassing
  `EndpointServer::get_iter`, and avoid hardcoded 4 KiB page or 32-bit DMA
  assumptions.

## Untrusted wire input, descriptors, and security

- **Wire descriptor layout:** Never overlay C++ FIDL wire descriptor types onto
  raw USB byte buffers (`fidlgen_cpp` ignores `@packed`, padding structs such as
  `wire::UsbEndpointDescriptor`). Use packed structs from
  [`descriptors.h`](/src/devices/usb/lib/usb/include/usb/descriptors.h) for raw
  wire layouts and FIDL enums for constants.
- **Defensive bounds on wire and FIDL inputs:** Treat all USB descriptors,
  hardware TRB/event fields, userspace URBs, and FIDL `BufferRegion`s as
  untrusted:
  - Abort descriptor walks if `bLength < 2`, `bLength < min_len`, or `offset +
    bLength > size` (preventing infinite loops and out-of-bounds reads).
  - Use overflow-safe bounds checks (`length > size || offset > size - length`)
    and guard unsigned subtractions (such as DMA residual length) against
    underflow.
  - Validate endpoint addresses (`& 0x0F`), non-zero `wMaxPacketSize` before
    modulo or division, controller slot/port indices, byte-typed pointer
    arithmetic, iterator `!= end()`, flexible FIDL enum unknown variants, and
    per-endpoint BTI pinning quotas on custom `Endpoint` servers.
- **Policy and build-type gating:** Ensure `usb-policy` synthesizes
  `DeviceState::NotAttached` if the underlying controller unbinds so downstream
  wakeup sources release. In platform assembly, keep `BuildType::User` default
  peripheral functions empty, restrict `test` (`usb_zero_function_base`) and
  `ums` strictly to `BuildType::Eng`, gate `adb`, `vsock_bridge`, and `fastboot`
  out of `BuildType::User` (allowed on `BuildType::UserDebug` and
  `BuildType::Eng`), and gate `cdc`/`rndis` out of `Bootstrap`/`Embeddable`
  `BuildType::User`.

## USB spec, hardware databook, and reference implementation parity

- **USB specification invariants:** Verify protocol timings, enumeration and
  role-switch sequences, descriptor and transfer framing (including MPS-multiple
  and ZLP boundaries), stall/halt recovery, and Type-C/PD power safety (such as
  `vSafe0V` qualification before sourcing VBUS and bounded discharge) against
  the governing USB specification (USB 2.0, USB 3.x, USB Type-C/PD, xHCI, or
  class spec) using named constants and section citations.
- **Hardware databook invariants:** Verify register offsets, bitfield and
  RW1C/W1C semantics (masking RW1C change bits during RMWs so pending events are
  not silently cleared, and clearing all asserted status bits when handling
  events), `hwreg` bitfield width validation before `set_*` (since `hwreg` does
  not clamp), self-clearing trigger bits (`R_WS_SC`), fresh register re-reads
  after waits before read-modify-write sequences, command and DMA quiesce
  ordering (keeping control/EP0 paths valid while stopping data endpoints and
  clearing PHY clock-gating bits before endpoint commands), descriptor-ring
  boundaries, and restoration of every register cleared by soft resets or power
  collapse (plus restoring safe hardware and Type-C state across warm reboots).
- **Six-axis reference implementation parity:** Scope strictly to newly added or
  modified hardware register, power, reset, interrupt, or board-binding code.
  Compare against the hardware databook and the reference implementation across
  all six axes (when the databook or reference implementation is not available
  in context during review, only flag divergences against directly verified
  sources or ask the author for evidence rather than asserting register details
  from memory):
  1.  Register offsets, bitfield masks, set/clear polarities, and read-back
      flushes or status polling.
  2.  Power, clock, regulator, and reset sequencing on both init/resume and
      suspend/disconnect/power-off.
  3.  Settling delays and hardware poll timeouts.
  4.  Hardware quirks and errata gated by IP revision.
  5.  Wakeup interrupt masking/unmasking, latched status clearing, and
      Host/Peripheral/None role transitions.
  6.  Board and devicetree resource bindings (clock, reset, and IRQ IDs,
      regulator phandles, MMIO window sizes).
- **Challenge unverified hardware divergences:** Flag newly added "defensive"
  register readbacks, magic delays, or non-standard workarounds that diverge
  from the reference implementation unless justified by the hardware databook or
  on-device evidence.

## Power, clocks, reset ordering, and wake-lease batons

- **Balanced shared-resource ownership:** Store clock, power-domain, and
  regulator FIDL clients as struct or class members (never stack locals inside
  `Start()`, whose destruction drops the lease immediately). Never call
  `Disable()` or release a shared clock or power domain that this driver did not
  itself acquire.
- **PHY and controller power ordering:** Sequence PHY clock gating, reset
  assertion, and power-down strictly after controller quiesce and disconnect
  drain complete. Guard all MMIO, IRQ, and lazy Inspect MMIO read paths when the
  controller is powered off or suspended, mask level-triggered interrupts and
  flush posted MMIO writes before teardown or power-down, and restore safe
  hardware and Type-C state across warm reboots.
- **Continuous wake-lease batons:** Trace wake-lease handoffs across every async
  boundary (re-arming hanging-get watchers only after the prior transition
  finishes), every error or cancellation path, and both `suspend_enabled` /
  `enable_suspend` = `true` and `false` configurations.

## USB-VSOCK, FFX-over-USB, and Honeydew transport resilience

- **USB-VSOCK drivers, services, and host transports:** Components across
  `vsock-usb`, `usb-vsock-service`, `usb_vsock`, `usb_vsock_host`, `ffx` USB
  connectors/drivers, and `usb_rs` must preserve frame boundaries, handle
  protocol downgrade/reset and client hang-ups cleanly, drain in-flight requests
  without pool leaks, and survive peripheral/host role switches and USB
  unbind/rebind without panicking or wedging.
- **FFX and Honeydew USB target discovery and host bulk I/O:** Never cache stale
  USB target addresses or CIDs across reboots, configuration switches, or
  disconnects. Wait for target-monitor disconnect and reconnect observation
  before issuing follow-up commands, use Honeydew's `dut.usb` affordance across
  intentional drops, preserve compatibility across both network and USB-VSOCK
  FFX transports, and in host USB tooling pre-filter via sysfs where applicable
  to avoid cross-port device-lock stalls on multi-DUT hosts, drain unread bulk
  IN packets on reset, and keep bulk write timeouts bounded.

## USB testing and E2E hygiene

- **Deterministic unit and integration tests:** Forbid arbitrary real-time
  timeouts or sleeps (`zx::sec(N)`, `zx::nanosleep`, `std::thread::sleep`,
  `fuchsia_async::Timer`) in unit and hermetic integration tests; use unbounded
  event-driven synchronization or fake clocks, and reserve zero-duration waits
  strictly for negative assertions after a causal barrier (never polling
  immediately after spawning a thread before it reaches the wait point). Await
  all participating FIDL channels and drain async completions before stopping
  the driver, and shut down the driver dispatcher before resetting fake
  callbacks or unbinding test fixtures. Latch hardware busy bits (such as
  `CMDACT`) inside fake MMIO write callbacks rather than pre-setting them before
  the write, and verify W1C ack ordering and `max_severity_logs` expectations.
  Avoid wall-clock elapsed-time assertions, strict ordering assertions across
  concurrent Inspect or log events, unseeded RNGs, hash-map iteration order
  assumptions, and new `*_for_testing` production control-flow hooks when fakes
  or protocol events work.
- **Required regression tests for fixes and behavioral changes:** Require a
  targeted unit or integration regression test for every bug fix and behavioral
  change (or a brief note explaining why it is not testable), covering
  negative/error paths and concurrent reset, disconnect, and stop interleavings
  rather than only happy paths. Add shared peripheral function FIDL contract
  tests in
  [`usb-function-fidl-test`](/src/devices/usb/testing/usb-function-fidl-test/).
- **Clean normal-path device logs:** Downgrade `ZX_ERR_CANCELED`,
  `ZX_ERR_IO_NOT_PRESENT`, and `ZX_ERR_PEER_CLOSED` out of `WARN`/`ERROR` only
  when both the status code and lifecycle state (stopping, disconnecting, or
  canceling) confirm an expected transition. Avoid blanket catch-all downgrades,
  and keep `WARN`/`ERROR` for unexpected statuses, unexpected mid-session
  `ZX_ERR_PEER_CLOSED`/`ZX_ERR_IO_NOT_PRESENT`, and genuine hardware or protocol
  faults.
- **Python E2E and Honeydew USB tests:** Audit `await` on async Lacewing
  coroutines, check Mypy across all callers (including FYI tests) when changing
  return types, and use `Deadline` polling rather than bare `time.sleep()`.

## Do not flag

- Comment-only or formatting-only edits that do not change runtime behavior.
- Pre-existing `*_for_testing` hooks, pre-existing Banjo paths in dual-mode host
  drivers, or internal Banjo headers and atomics inside consumers of
  `//src/devices/usb/lib/usb-inspect`.
- Missing cache flushes on uncached (`CacheOptions::kDisabled`) buffers,
  `CachedCopyTo`/`CachedCopyFrom` callers, or mock test MMIO; or code using
  stronger `DSB` barriers where `DMB` would also suffice.
- Spec-mandated hardware settling delays, MMIO poll ceilings, fake-clock unit
  test time advances, or Lacewing `Deadline` budgets in E2E tests.
- Fuchsia-only FIDL/DFv2 plumbing under the six-axis hardware parity gate, or
  non-USB emulator/network-only changes under `honeydew/transports/ffx/`.
- Intentional `ZX_ERR_IO_NOT_PRESENT` rejections on disabled or disconnected
  endpoints.

## Further reading

- [usb-change-verification](/src/devices/usb/.agents/skills/usb-change-verification/SKILL.md)
- [usb-review-test-evidence](/src/devices/usb/.agents/skills/usb-review-test-evidence/SKILL.md)
- [adb-guidelines](/src/developer/adb/.agents/skills/adb-guidelines/SKILL.md)
- [USB driver
  concepts](/docs/development/drivers/driver_guides/usb/concepts/overview.md)
- [USB request
  lifecycle](/docs/development/drivers/driver_guides/usb/concepts/request-lifecycle.md)
