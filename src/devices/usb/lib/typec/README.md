# `typec`: USB Type-C CC & Port Policy Engine

`//src/devices/usb/lib/typec` implements a hardware-agnostic USB Type-C R2.5 non-PD Configuration Channel (CC) decoder, debounce timer engine, and port state machine (`TypecPort`) wrapped in an optional single-task async actor (`PortHandle`). Higher-level USB PD message handling belongs in a separate layer above this crate.

> **Scope note:** `PortType::Source` (`Unattached.SRC` / static `Rp`) and configurable Source `Rp` levels are deferred until a driver requires them (<https://fxbug.dev/575661321>); currently `PortType::Sink` and `PortType::Drp(TryRole::{None, Sink})` are supported.

## Architecture & Threading Model

`typec` isolates all port state behind **single-owner exclusivity** so drivers avoid cross-task lock-ordering hazards.

### Ownership & Direct Embedding

- **Single-task actor:** `spawn_port`, `spawn_port_with`, or `PortActorSetup` spawns one task on the caller's `fuchsia_async::ScopeHandle` owning `(TypecPort, C, I)`. All `PortController`, `Typec`, `IrqHandler`, timer, and `with_controller` work runs sequentially with `&mut self` — no driver mutex is held across `.await`.
- **Auxiliary timers (`IrqHandler`):** Drivers can schedule auxiliary deadlines (such as backoff, retry, or wake-lease expiry) on the same single-task actor by implementing `IrqHandler::next_aux_deadline` and `IrqHandler::handle_aux_timer` without extra locks or spawned tasks; deadlines are re-read after actor turns (so they must only be armed or moved earlier inside actor turns).
- **Direct `TypecPort` embedding (future `usb-pd` seam):** A PD policy engine needing shared mutable ownership can drive `TypecPort` directly inside one `select_biased!` loop polling `TypecPort::wait_next_timer` (`wait_next_timer` is cancel-safe, unlike mutating turns).

### Actor Scheduling

| Priority | Lane | Behavior & Rules |
| :--- | :--- | :--- |
| **1 (Highest)** | **IRQ lane (`service_irq`)** | Coalesces queued calls into one `IrqHandler::handle_irq` turn, then yields for one turn if a command, due timer, or `with_controller` task is waiting so bursts cannot starve other work. |
| **2** | **Timers & FIFO commands** | Any timer due on or before the front command's `enqueued_at` (`BootInstant`) runs before that command; policy commands otherwise run FIFO. |
| **3 (Lowest)** | **`with_controller`** | External `&mut C` closures run after queued IRQs, policy commands, and due timers. **Do not** mutate `ROLE_CONTROL`, VBUS source/sink, VCONN, VBUS discharge, or attached controller state — or call `PortController` directly — from `with_controller` or outside `TypecPort` turns in `IrqHandler`, or tracked state will desynchronize. |

### Non-Blocking Status & Wake Leases

- **Status snapshot (`PortHandle::status`, `PortStatusReader`):** Reads an immutable `TypecInspectSnapshot` plus queued/active-turn state without waiting for the actor loop (obtain via `port.status_reader()`, `spawn_port_with`, or `PortActorSetup`). `status().busy` clears its turn and queue contribution before waking completed commands, staying `true` while `TypecPort` debounce, hold, `ErrorRecovery`, or `vSafe0V` timers are armed (excluding `IrqHandler` auxiliary timers, which do not block `wait_for_debounce`). Because `PortStatusReader` holds no mpsc sender, keeping one in callbacks or lazy Inspect never blocks actor shutdown.
- **Wake-lease lifetimes:** Passed `Option<zx::EventPair>` leases stay alive for the full turn and across active attach/disconnect/`vSafe0V`/`tErrorRecovery` holds (except passive `try_snk_cooldown`). For coalesced IRQs, all queued leases stay alive through completion and the last non-`None` lease passes to `handle_irq`; leases drop synchronously if the actor is closed (`Error::ActorClosed`). Auxiliary deadlines (`IrqHandler::next_aux_deadline`) hold no actor-managed wake lease; drivers needing suspend protection across an auxiliary delay must retain their own lease through `handle_aux_timer` and pass it into any `TypecPort` turn they invoke.

### Shutdown, Cancellation & Re-entrancy

- **No re-entrant awaits:** Never await `PortHandle` methods (directly or over FIDL) inside `PortController`, `Typec`, `IrqHandler`, or `with_controller`; read live state via `PortStatusReader` instead to avoid deadlocking the actor.
- **Self-powered shutdown:** Call `handle.set_enabled(false, None).await` to cut VBUS/VCONN and force CC open before dropping the final `PortHandle` or canceling the actor scope (see the battery-less VBUS-powered warning below).
- **Dropping caller `PortHandle`s:** Drains already-queued work without waiting for future debounce timers. `set_enabled(true, ..)` holds a cloned handle across any remaining `tErrorRecovery` hold, resolving to `Ok(())`, `Error::EnableCancelled` (`set_enabled(false, ..)` intervened), `Error::TurnAborted`, `Error::ActorClosed`, or `Error::Driver` / `Error::SourceStuck`.
- **Canceling the actor scope:** Retires the actor (`actor_running = false`), closes and discards the queue (failing waiting and later callers with `Error::ActorClosed`), aborts any in-flight turn, and clears held wake leases.
- **Aborted `TypecPort` turns:** Dropping any direct mutating future mid-`.await` poisons **all** subsequent turns — including read-only `refresh_role_control` and `sample_attachable_role` — with `Error::TurnAborted` (`turn_aborted = true`) until `recover_from_reset` runs (`on_partner_detached` if attach/detach aborted, then `on_port_reset`).

## Driver Integration

Implement `PortController` and `Typec` on your driver struct, then spawn the actor:

| Component | Role |
| :--- | :--- |
| `PortController` | Asynchronous hardware primitives (`read_cc_status`, `is_vbus_present`, `is_vbus_safe0v`, `read_role_control`, `write_role_control`, `look_for_connection`, `write_vbus_sink`, `write_vbus_source`, optional `write_vbus_discharge`, `write_vconn`, `configure_attached`, `clear_attached`). |
| `Typec` | Product/board policy hooks (`on_unattached`, `on_partner_attached`, `on_sink_rp_changed`, `on_partner_detached`, `on_vsafe0v`, `on_port_disabled`, `on_port_enabling`, `on_port_reset`). |
| `IrqHandler<C>` | Optional priority IRQ and auxiliary timer handler (`handle_irq`, plus optional `next_aux_deadline` / `handle_aux_timer`) when customizing dispatch via `PortActorSetup::spawn_with_irq`. Implement `clone_error` to preserve error details across coalesced callers. |
| `TypecConfig` | Timing and feature configuration (`with_port_type`, `with_vconn_source`, `with_sink_debug_accessory_mode`, `with_try_snk_cooldown`, `with_reset_error_recovery`, and `zx::BootDuration` debounce overrides including `ZERO` / `INFINITE` for tests). |

Drivers wiring custom interrupts into `TypecPort` / `PortHandle` map hardware events as follows:

| Hardware event | Call on `TypecPort` / `PortHandle` |
| :--- | :--- |
| CC status change (call after clearing HW IRQ) | `handle_cc_status` |
| VBUS present / `vSafe0V` change | `handle_vbus_change` |
| VBUS OCP / OVP / RCP fault | `handle_vbus_fault` |
| VCONN OCP fault (clear fault status *after* it stops VCONN) | `handle_vconn_fault` |
| External Source VBUS rail droop / recovery | `handle_source_supply_lost` / `retry_source_attach` |
| Unexpected controller register reset | `recover_from_reset` |

### Callback & Power-Safety Rules

- **Keep hooks fast (`<= 60 ms`):** Stay within the `tSinkAdj` budget and offload slow FIDL or charger policy work off-turn.
- **Error & idempotency contracts:** If `on_partner_attached` returns `Err`, the port holds the partner (`partner_held = true`) without calling `on_partner_detached`. Both `on_unattached` and `on_partner_detached` must be idempotent across reset and error-recovery paths.
- **VBUS limits & battery-less safety:** Keep Sink input current at `<= 500 mA` (default USB) until `on_partner_attached` provides `RpValue`. Because `set_enabled(false)` closes `write_vbus_sink` (`DisableSinkVbus` on TCPCI also discharges VBUS), **never** disable the port on battery-less systems powered solely from VBUS.

```rust
let handle = typec::spawn_port_with(&scope.to_handle(), config, |reader| MyController::new(reader));
handle.sync_initial_state(boot_lease).await?;
let reader = handle.status_reader();
inspect_root.record_lazy_child("typec", move || {
    let reader = reader.clone();
    Box::pin(async move {
        let inspector = fuchsia_inspect::Inspector::default();
        reader.record_typec_inspect(inspector.root());
        Ok(inspector)
    })
});
```

## Intentional Spec Extensions & Hardware Contracts

### Attach & Detach Sequencing

- **Source attach (R2.5 §4.5.2.2.9):** `configure_attached` -> `write_vconn(Some(..))` (when `with_vconn_source(true)` and `SRC.Ra`) -> `write_vbus_source(true)` -> `on_partner_attached`.
- **Sink attach (R2.5 §4.5.2.2.5 / §4.5.2.2.19, TCPCI Fig. 4-24):** Commit `DRP = 0` static `Rd` -> disarm discharge -> `write_vbus_sink(true)` -> `configure_attached`. `write_vbus_sink(true)` runs **before** `configure_attached` (so initial inrush cannot trip `AutoDischargeDisconnect`) and runs **even if `DRP = 0` failed** (so role-write errors cannot block charging). `configure_attached` is skipped for unoriented `DebugAccessory.SNK`, failed `clear_attached`, or failed static `Rd` commit.
- **Unattached & reset:** `clear_attached` precedes `ROLE_CONTROL` writes and `look_for_connection` restarts, except best-effort before `FORCE_OPEN` on stuck sourcing or after a hardware register reset (`recover_from_reset` assumes reset cleared attached controller state).
- **`AutoDischargeDisconnect` & USB PD / external boost:** External-boost Source drivers enabling `AutoDischargeDisconnect = 1` must cut boost early or opt out (routing `SRC.Open` disconnect via `handle_cc_status`, not `handle_source_supply_lost`); USB PD layers must clear `AutoDischargeDisconnect` before `PR_Swap`, `FR_Swap`, or Hard Reset.

### Silicon Workarounds & Safety Rules

| Area | Spec Reference | Behavior |
| :--- | :--- | :--- |
| **`Try.SNK` single-pin `Rd` & cooldown** | Extends R2.5 §4.5.2.2.12 | If live VBUS appears in `Try.SNK` while `CC_STATUS` stays `Open` / `Looking4Connection` under dual-pin `Rd`, switches once to single-pin `Rd` on the candidate pin for up to an extra `tDRPTry`. A `500 ms` `try_snk_cooldown` starts when `TryWait.SRC` exits to `Unattached.SNK` to prevent cycling against non-compliant peers. |
| **`TryWait.SRC` & stuck VBUS** | Extends R2.5 §4.5.2.2.13.2 | Defaults `try_wait_src_debounce` to `170 ms` (within Table 4-34 `tCCDebounce` 100–200 ms) and caps stuck-VBUS waits with the `650 ms` discharge timeout (`ErrorRecovery`, then held until unplug on a second consecutive timeout). |
| **`SourceStuck` self-disable** | Protects R2.5 §4.5.2.2.9.2 `tVBUSOFF` | If cutting Source VBUS or VCONN fails (during detach, fault teardown, `set_enabled(false)`, or boot/reset sync), enters `Disabled(SourceStuck)`, runs `clear_attached` best-effort before `FORCE_OPEN`, rejects `set_enabled(true)` until cleared, and retries stopping sourcing on subsequent CC/VBUS alerts, resets, or `set_enabled`. |
| **Extended `tErrorRecovery` hold** | R2.5 Table 4-34, §4.5.2.2.1–2 | Enforces the spec's `240 ms` minimum `tErrorRecovery` (`T_ERROR_RECOVERY_VCONN_MIN`) after sourcing (or attempting to source) VCONN, and extends `tErrorRecovery` (unless overridden to `0 ms` in tests) to every `set_enabled(false)` -> `set_enabled(true)` disable/enable transition as well as `error_recovery` and reset recovery while disabled. |
| **Boot vs. reset recovery** | Extends R2.5 §4.5.2.2.3 / §4.5.2.2.7 | Call `sync_initial_state` once at startup (adopts/refreshes bootloader `ROLE_CONTROL`, cuts leftover Source VBUS/configured VCONN before sampling VBUS, and commits powered Sink attaches without `on_port_reset`). Call `recover_from_reset` on hardware register resets (restores `Unattached` directly by default for fixed-`Rd`/bus-powered ports, or pulses `FORCE_OPEN` for `tErrorRecovery` when `with_reset_error_recovery(true)` is set) or aborted turns. |
| **Failed `Unattached` resync (`role_control_synced`)** | Driver transport boundary | Transient bus/I2C retries belong in `PortController` or driver-owned `IrqHandler::next_aux_deadline` timers rather than `typec` backoff timers. If `Unattached` `ROLE_CONTROL` or `look_for_connection` fails, `role_control_synced` clears and subsequent CC/VBUS alerts, `set_enabled(true)`, or `recover_from_reset` resync it. |

## Inspect Telemetry

Expose a lazy Inspect child calling `reader.record_typec_inspect(inspector.root())` (never call once directly on `inspect_root` — which freezes a static snapshot — or twice on the same node — which appends duplicate properties):

| Group (`src/inspect.rs`) | Properties / Nodes |
| :--- | :--- |
| **State & status** | `typec_state`, `is_connected`, `last_updated_time_ns`, `cc1_state`, `cc2_state`, `active_debounce_direction`, `port_type`, `try_role` (DRP only), `orientation` (attached oriented), `sink_rp_level` (Sink `Rp` committed), `role_control`, `role_control_synced`, `needs_clear_attached`, `vbus_source_enabled`, `vconn_enabled`, `vbus_discharge_armed`, `vbus_sink_enabled`, `disabled_reason` (when disabled), `pending_timer`, `partner_held`, `partner_held_reason`, `turn_aborted` |
| **Lifecycle & failure counters** | `attach_count`, `source_attach_count`, `disconnect_count`, `debounce_cancelled_count`, `rp_change_count`, `sink_attach_failure_count`, `sink_role_commit_failure_count`, `source_attach_failure_count`, `vbus_fault_count`, `vconn_fault_count`, `source_supply_lost_count`, `source_stuck_count`, `disable_failure_count`, `enable_failure_count`, `reset_recovery_count`, `discharge_timeout_count`, `vsafe0v_count`, `try_snk_count`, `try_snk_sink_count` |
| **`actor` child node (monotonic clock)** | `actor_running`, `active_turn` (`"irq" \| "command" \| "timer" \| "aux" \| "controller" \| "none"`), `active_turn_started_ns` (int, monotonic start timestamp; absent while idle), `queued_messages`, `max_turn_duration_ns`, `slow_turn_count` (turns `>= 50 ms`; warns on first slow turn and each new max), `irq_count` |

## Testing

```bash
fx test //src/devices/usb/lib/typec:typec-tests
```

Unit tests run deterministically with `fuchsia_async::TestExecutor::new_with_fake_time()`, `Gate` synchronization in callbacks, zero `Timer`/sleep calls, `TypecConfig` zero/infinite duration overrides, and `typec::testing::PortTestExt::wait_for_debounce()` for actor quiescence.
