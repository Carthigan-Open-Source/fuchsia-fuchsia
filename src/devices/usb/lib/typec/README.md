# `typec`: USB Type-C CC and Port State Machine

`//src/devices/usb/lib/typec` implements a hardware-agnostic USB Type-C Configuration Channel (CC)
decoder and non-PD port connection state machine per the **USB Type-C Cable and Connector
Specification (R2.5, §4.5.2, Table 4-34, Appendix B)**.

## State Machine

States are named as in USB Type-C R2.5 §4.5.2.2 (`TypecState`, and Inspect `typec_state`).

```text
                     +------------------------+
                     |        Disabled        |<--- set_enabled(false)
                     |      (FORCE_OPEN)      |
                     +------------------------+
                                 | set_enabled(true), after tErrorRecovery
                                 v
             +------------------------------------------+
             |  Unattached.SNK  /  Unattached.SRC       |<--- ROLE_CONTROL, then Look4Connection
             +------------------------------------------+
                  |  ^                         |  ^
     partner Rp   |  | SNK.Open (tPDDebounce;  |  | SRC.Open
     detected     v  |  a DRP -> .SRC)         v  |        partner Rd (or Ra/Ra) detected
            +-----------------+      +-----------------+
            +-----------------+      +-----------------+--- no vSafe0V within 650ms ---+
            | AttachWait.SNK  |      | AttachWait.SRC  |                                |
            +-----------------+      +-----------------+                                |
                     |                        |                     +----------+--------+
         tCCDebounce |            tCCDebounce | (+ vSafe0V)         | set_port_type     |
    (+ VBUS present) v                        v                     v                   |
  +---------------------------+  +-----------------+       +-----------------+          |
  | Attached.SNK /            |  |  Attached.SRC   |------>|  ErrorRecovery  |<---------+
  | DebugAccessory.SNK (Rp/Rp)|  |  (Role: Host)   |       | (CC open for    |
  +---------------------------+  +-----------------+       | tErrorRecovery) |
                     |                        |            +-----------------+
                     |                        |                     |
                     |                        |                     v
                     |                        |            Unattached.{SNK,SRC}
                     |                        |        (2nd timeout -> Held until unplug)
    VBUS loss        |                        | SRC.Open (tSRCDisconnect)
    (vSinkDisconnect)|                        |
                     +-----------+------------+
                                 v
                     +------------------------+
                     |    Unattached.SNK      |
                     +------------------------+
```

`recover_from_reset()` tears down any non-`Disabled` state back to `Unattached.SNK` (or keeps
`Disabled` with `FORCE_OPEN`).

When configured with `PortType::Drp(TryRole::Sink)`, a `PortType::Drp` port prefers the Sink role
and steps through `Try.SNK` once per connection (R2.5 §4.5.2.2.8.2, §4.5.2.2.12-13; skipping
repeats for `500ms` by default after a `TryWait.SRC` timeout via `with_try_snk_cooldown`):

1. `AttachWait.SRC` after `tCCDebounce` + `vSafe0V` -> `Try.SNK` (`Rd/Rd`, VBUS off).
2. `Try.SNK` after `tDRPTry` with `SNK.Rp` on one pin for `tTryCCDebounce` + VBUS -> `Attached.SNK`
   (library extension deviating from R2.5 §4.5.2.2.12.1's `Rd/Rd` requirement and §4.5.2.2.12.2:
   if live VBUS is present while `CC_STATUS` still reads `Open` or `Looking4Connection` under dual
   `Rd`, switches once to single-pin `Rd` on the initially sampled pin and polls `tTryCCDebounce` up
   to an additional `tDRPTry`).
3. `Try.SNK` after `tDRPTry` with no `SNK.Rp` for `tTryCCDebounce` (and past any VBUS-wait bound)
   -> `TryWait.SRC` (`Rp/Rp`, VBUS off).
4. `TryWait.SRC` with `SRC.Rd` on one pin for `try_wait_src_debounce` (170ms default) + `vSafe0V` ->
   `Attached.SRC`.
5. `TryWait.SRC` exits to `Unattached.SNK` after `tDRPTry` without `SRC.Rd`, parks without a timer
   on `SRC.Rd/SRC.Rd` until CC changes, or exits through `ErrorRecovery` once and holds an
   attachable Sink in `AttachWait.SRC` on a second consecutive timeout if VBUS stays above `vSafe0V`
   past the 650ms discharge bound.

The state machine lives in `Machine::transition` (`src/state.rs`), matching on its private phase
(`Unattached`, `AttachWait`, `AttachedSnk`, `AttachedSrc`, `ErrorRecovery`, `TrySnk`,
`TryWaitSrc`) and incoming `Event`. Each transition returns a runner-level `Step` (`Absorbed`, or
`Advanced(Option<Effect>)` with `EnterUnattached`, `EnterAttachWait`, `EnterAttached`,
`NotifySinkRp`, `EnterTrySnk`, or `EnterTryWaitSrc`), while `Machine::debounce_timer` reports
the active debounce window. The runner in `src/runner.rs` (`execute_step`) dispatches driver
callbacks, arms debounce timers, and holds partners whose attach failed; `src/source.rs` handles
Source VBUS faults, supply loss, `ErrorRecovery`, and self-disable recovery.

## Driver Integration

Implement `PortController` (the hardware operations) and `Typec` (the port's callbacks, receiving
`AttachInfo` on attach) on your driver struct, both taking `&mut self`. Own a `TypecPort::new(config)`
alongside `&mut driver` inside a single-task event loop (`select_biased!` over incoming
commands/IRQs and `port.wait_next_timer()` -> `port.run_timer(&mut driver, timer)`), or spawn the
built-in single-task actor via `spawn_port` / `spawn_port_with` / `PortActorSetup` (used directly
or wrapped by outer protocol layers):

```rust
use anyhow::Result;
use typec::{
    AttachInfo, CcStatus, DisableReason, Orientation, PortController, PowerRole, RoleControl,
    RpValue, Typec,
};

pub struct MyTcpc {
    hw: MyController,
}

impl PortController for MyTcpc {
    async fn read_cc_status(&mut self) -> Result<CcStatus> {
        // Read ROLE_CONTROL directly from hardware alongside CC_STATUS and decode comparators
        // using CC_STATUS.ConnectResult when DRP = 1, or static CC1/CC2 otherwise
        // (TCPCI Table 4-22).
        self.hw.read_cc().await
    }

    async fn is_vbus_safe0v(&mut self) -> Result<bool> {
        // Qualifies AttachWait.SRC -> Attached.SRC and ends VBUS discharge.
        self.hw.vbus_below_0v8().await
    }

    async fn is_vbus_present(&mut self) -> Result<bool> {
        // Qualifies AttachWait.SNK -> Attached.SNK and detects vSinkDisconnect.
        self.hw.vbus_present().await
    }

    async fn write_vbus_discharge(&mut self, armed: bool) -> Result<bool> {
        // Optional: returns whether hardware discharge is now armed (Ok(false) if unsupported;
        // if already armed on edge-triggered hardware, clear then set for a 0 -> 1 edge).
        self.hw.set_discharge(armed).await
    }

    async fn write_role_control(&mut self, role: RoleControl) -> Result<()> {
        // Required for port disable (FORCE_OPEN) and PortType::Drp; default only accepts
        // STATIC_RD.
        self.hw.set_terminations(role).await
    }

    async fn read_role_control(&mut self) -> Result<Option<RoleControl>> {
        // Optional: read back terminations left by bootloader when queried via
        // `refresh_role_control`.
        self.hw.read_terminations().await
    }

    async fn write_vbus_sink(&mut self, enable: bool) -> Result<bool> {
        // Optional: returns whether the sink path is now open (Ok(false) if managed externally);
        // `TypecPort` opens it on Attached.SNK and closes it on detach or AttachWait.SRC.
        self.hw.set_vbus_sink(enable).await
    }
    async fn look_for_connection(&mut self) -> Result<()> {
        // Required for TCPCI (both PortType::Drp toggling and fixed-role restart per TCPCI Rev 2.0
        // Ver 1.3 §4.4.8 Table 4-27); non-TCPCI fixed-role controllers can inherit the no-op
        // default. `TypecPort` calls it on entering Unattached.
        self.hw.look_for_connection().await
    }

    async fn write_vbus_source(&mut self, enable: bool) -> Result<()> {
        // Optional (DRP ports): switch the 5V VBUS source; refuses to source by default.
        self.hw.set_vbus_regulator(enable).await
    }

    async fn write_vconn(&mut self, orientation: Option<Orientation>) -> Result<()> {
        // Optional (DRP with `.with_vconn_source(true)`): switch VCONN when Attached.SRC sees
        // `SRC.Ra`; refuses `Some(_)` by default.
        self.hw.set_vconn(orientation).await
    }

    async fn configure_attached(
        &mut self,
        role: PowerRole,
        orientation: Orientation,
    ) -> Result<()> {
        // Optional: program controller attach state (`PlugOrientation` /
        // `AutoDischargeDisconnect`) after `ROLE_CONTROL` leaves DRP and before VBUS sourcing.
        self.hw.configure_attached(role, orientation).await
    }

    async fn clear_attached(&mut self) -> Result<()> {
        // Optional: clear attached controller state before `ROLE_CONTROL` or `Look4Connection`
        // updates.
        self.hw.clear_attached().await
    }
}

impl Typec for MyTcpc {
    async fn on_unattached(&mut self) {
        // Optional: TypecPort has already written ROLE_CONTROL; Look4Connection runs next.
    }

    async fn on_partner_attached(
        &mut self,
        partner: AttachInfo,
        _wake_lease: Option<&zx::EventPair>,
    ) -> Result<()> {
        // Enable Sink charging (reading `partner.sink_rp_level`) / USB device switch, or
        // (VBUS already on) Source host mode.
        Ok(())
    }

    async fn on_sink_rp_changed(&mut self, _rp: RpValue, _wake_lease: Option<&zx::EventPair>) {
        // Optional: a Source changed its Rp advertisement after attach (Default / 1.5A / 3.0A).
    }

    async fn on_partner_detached(&mut self, _wake_lease: Option<&zx::EventPair>) {
        // Tear down the USB data path (TypecPort has already stopped sourcing VBUS).
    }

    async fn on_port_disabled(
        &mut self,
        _reason: DisableReason,
        _wake_lease: Option<&zx::EventPair>,
    ) {
        // Optional: quiesce charger detection and data switches while CC is forced open.
    }

    async fn on_port_reset(&mut self, _is_disabled: bool, _wake_lease: Option<&zx::EventPair>) {
        // Optional: restore vendor state the reset cleared; TypecPort rewrites ROLE_CONTROL
        // next.
    }
}
```

| Lifecycle Event | `TypecConfig` / `TypecPort` Call |
| :--- | :--- |
| **Construction** | `TypecPort::new(config)` where `config` is `TypecConfig::new()` (or `default()`) chained with `.with_port_type(..)` (`PortType::Sink` default, or `PortType::Drp(TryRole::Sink)` / `PortType::Drp(TryRole::None)`), optional `.with_detection_retry(..)` (3 attempts: 250ms, 500ms, 1s by default), `.with_sink_debug_accessory_mode(true)`, or `.with_vconn_source(true)`, plus `.with_drp_try(..)` / `.with_try_cc_debounce(..)` / `.with_try_wait_src_debounce(..)` / `.with_try_snk_cooldown(..)` |
| **Boot `ROLE_CONTROL` & Initial Sync** | Call `port.sync_initial_state(&mut driver, lease).await?` (reads `ROLE_CONTROL` via `read_role_control()` if `status().role_control` is still `None`, calls `write_vbus_source(false)`, and calls `write_vconn(None)` when `with_vconn_source(true)` is configured (skipped otherwise so non-VCONN ports incur no extra bus I/O) before sampling CC and VBUS). A bootloader-attached Source partner commits `Attached.SNK` immediately if VBUS is present (otherwise debouncing `tCCDebounce`), while a Sink partner debounces `tCCDebounce` (R2.5 §4.5.2.2.8.2); with no partner, `on_unattached()` runs and detection starts (`Err` if cutting boot VBUS/VCONN, reading `ROLE_CONTROL`, initial `ROLE_CONTROL`, or `Look4Connection` fails, disabling via `DisableReason::SourceStuck` if sourcing stays stuck) |
| **CC change IRQ** (`ALERT.CCStatus`) | Clear the interrupt, then call `port.handle_cc_status(&mut driver, lease).await?`. Sink `Rp` level changes report `Typec::on_sink_rp_changed` after `tRpValueChange` (15ms default, R2.5 §4.5.2.3); `RpValue::typec_current_ua` returns the advertised current (R2.5 Table 4-20, Table B-2) |
| **VBUS change IRQ** (`ALERT.ExtendedStatus` / `PowerStatus`) | Clear the interrupt, then call `port.handle_vbus_change(&mut driver, lease).await?` (qualifies Source `vSafe0V` and Sink VBUS-present attaches, detaches `Attached.SNK` / `DebugAccessory.SNK` on VBUS loss, retries any stuck VBUS source cut, pending `ROLE_CONTROL` sync, or `Unattached` connection detection, and debounces `vSafe0V` to disarm discharge and call `Typec::on_vsafe0v` in `Unattached`) |
| **Port Type** | `port.set_port_type(&mut driver, port_type, lease).await?` updates `ROLE_CONTROL` immediately in `Unattached`, defers across a Sink session, and tears down an active Source / `Try.SNK` / `TryWait.SRC` session through `ErrorRecovery` |
| **Partner Attach** | `Typec::on_partner_attached(partner, lease)`: returning `Err` cuts any sourced VBUS and holds the partner in `AttachWait` until its CC terminations change (including across VBUS power cycles while `Rp` stays asserted) without calling `on_partner_detached` |
| **VBUS & VCONN Faults, Supply Loss** | `port.handle_vbus_fault(&mut driver, lease).await?` holds a Source partner until unplug; `port.handle_source_supply_lost(&mut driver, lease).await?` holds the partner (`supply_lost`) so `port.retry_source_attach(&mut driver, lease).await?` re-qualifies it once the supply returns; `port.handle_vconn_fault(&mut driver, lease).await?` stops VCONN without tearing down VBUS or `Attached.SRC` (or tears down and self-disables via `DisableReason::SourceStuck` if VCONN cannot be turned off) |
| **Port Disable / Enable** | `port.set_enabled(&mut driver, enabled, lease).await?` cuts VBUS sink and source power when disabled (details below) and returns `Ok(EnableStatus::Holding)` when waiting out `tErrorRecovery`. A hold ends when `run_timer()` returns `Some(TimerOutcome::EnableCompleted(res))`, when `set_enabled(false)` cancels it, when another `set_enabled(true)` after the deadline finishes inline (making the prior timer token return `None` from `run_timer()`), or when an aborted mutating turn sets `turn_aborted` (`recover_from_reset()` refreshes a non-aborted hold deadline without ending it) |
| **Register Reset** | `port.recover_from_reset(&mut driver, lease).await?` stops sourcing, detaches any partner, runs `on_port_reset`, updates discharge, rewrites `ROLE_CONTROL` (retrying once; `status().role_control_synced` stays `false` on `Err` so alerts refuse CC decode and self-heal on retry), and starts connection detection / re-samples `CC_STATUS` unless disabled |
| **Event Loop & Timers** | Drive timers with `port.wait_next_timer()` (cancel-safe for `select_biased!`), `port.next_due_timer(arrival)` (to prioritize timers due before a command's arrival timestamp), and `port.run_timer(&mut driver, timer)` (returning `Option<TimerOutcome>`). Dropping a mutating turn mid-await clears armed timers and their wake leases, clears any active `EnableHold` deadline, rolls back uncommitted attach state, preserves interrupted attach/detach callbacks for `recover_from_reset()` (which invokes `on_partner_detached` strictly before `on_port_reset`), clears `busy`, and sets `status().turn_aborted` (Inspect `turn_aborted`), causing every turn except `recover_from_reset()` to return `Err(Error::TurnAborted)` while hardware VBUS/VCONN may stay active until `recover_from_reset()` runs |
| **State Queries & Diagnostics** | Synchronous snapshots: `port.status()`, `port.inspect_snapshot()`, `port.with_snapshot_observer(\|snap\| ...)` (receiving `TypecInspectSnapshot` on turn boundaries and callbacks), and `port.record_typec_inspect(&node)`, plus async queries `refresh_role_control(&mut driver)` / `sample_attachable_role(&mut driver)`. When using `PortHandle`, `PortStatusReader` provides synchronous live snapshots and actor turns run in priority order (`service_irq` > commands/timers > `with_controller`, with 1-for-1 IRQ yield). `TypecState` is `#[non_exhaustive]`; use its query methods rather than matching variants |
| **Unit Tests** | Drive timing boundaries directly via `TypecPort` + `fuchsia_async::TestExecutor::new_with_fake_time()`, or configure zero debounce / `tErrorRecovery` durations and `zx::BootDuration::INFINITE` on `with_discharge_timeout` (use `typec::testing::PortTestExt::wait_for_debounce()` when testing `PortHandle`) |

### Power Path, Discharge, and Recovery Details

- **Sink & Source VBUS:** `Attached.SNK` opens `write_vbus_sink(true)` before `on_partner_attached`
  (TCPCI Figure 4-24; keep hardware input current `<= 500 mA` per R2.5 Table 4-20 until
  `on_partner_attached` applies `partner.sink_rp_level`); detach, `AttachWait.SRC`, disable, and
  `Unattached` close it (preserving live external VBUS on non-detach `Unattached` entries until VBUS
  drops, and skipping `AttachWait.SNK`, held Sink attaches, and enabled reset recovery because
  `DisableSinkVbus` also discharges VBUS on coupled controllers per TCPCI Table 4-27). `AttachWait`
  leaves `DRP = 1` untouched across `tCCDebounce` and commits `DRP = 0` upon attach (single-pin
  `Rd/Open` or `Open/Rd` for standard Sink, `Rd/Rd` for `DebugAccessory.SNK`, `Rp/Rp` for
  Source), then invokes `configure_attached` (before Source VBUS/VCONN and fatal on Source;
  after opening the Sink power path and warning-only on Sink, or deferred if `ROLE_CONTROL` commit
  failed). `Attached.SRC` closes the sink path first, enables `write_vbus_source(true)` before
  `on_partner_attached` with `AttachInfo { role: PowerRole::Source, .. }`, and cuts + bleeds VBUS on every exit (R2.5 §4.5.2.2.9.2). If a
  VBUS cut keeps failing, the port disables itself (`DisableReason::SourceStuck`) rather than
  looking for a connection or sinking VBUS while driving VBUS (alerts, resets, and `set_enabled`
  retry cutting it, and `set_enabled(true)` requires it to stop before re-enabling).
- **VBUS discharge & DRP detection:**
  - **Arming:** `TypecPort` arms `write_vbus_discharge(true)` when residual VBUS is above `vSafe0V`
    before `on_unattached`, on entering `AttachWait.SRC` (R2.5 §4.5.2.2.8.1) or `TryWait.SRC` (as a
    library extension matching `AttachWait.SRC`), and on disabling or reset-recovering from
    `Attached.SRC` (reflected in `TypecStatus::vbus_discharge_armed`). Non-detach
    `Unattached` and `TryWait.SRC` entries (plus late VBUS rises in `TryWait.SRC`) on live external
    VBUS skip arming hardware discharge so partner VBUS is not clamped (`Unattached` unless
    discharge is already confirmed armed without having observed VBUS below `vVBUSPresent`;
    `TryWait.SRC` keeps its unarmed `DischargeTimeout` bound). `Unattached` presents
    `RoleControl::STATIC_RD`, `RoleControl::DRP_RD`, or `RoleControl::DRP_RP` (TCPCI Figure 4-24)
    and calls `look_for_connection` (DRP drivers must override it).
  - **Disarming:** Discharge stops on `AttachWait.SNK`, `Try.SNK`, attach (blocking `Attached.SRC`
    if disarm fails, while warning and continuing on `Attached.SNK` and retrying on later CC/VBUS
    alerts or port disable), register reset when VBUS may belong to a partner, live external VBUS
    arriving in `Unattached` after VBUS was below `vVBUSPresent` (or after a failed disarm), or
    debounced `vSafe0V`, calling informational `Typec::on_vsafe0v` when still in `Unattached`
    (including while disabled).
  - **Timeout:** If `vSafe0V` does not arrive within 650ms (`with_discharge_timeout`, matching
    `tVBUSOFF` and `tVsafe0V` in R2.5 Table 4-32; `zx::BootDuration::INFINITE` disables it),
    discharge stops without calling `on_vsafe0v`, and `AttachWait.SRC` (R2.5 §4.5.2.2.8.2) or as
    a library extension `TryWait.SRC` (§4.5.2.2.13.2 defines no discharge timeout) exits through
    `ErrorRecovery` once and holds an attachable Sink partner in `AttachWait.SRC`
    (`discharge_timeout`) until unplug on a second consecutive timeout (or falls back to
    `ErrorRecovery` if no attachable Sink remains on CC). The timer holds a wake lease without
    keeping `TypecStatus::busy` active.
- **Disable (`set_enabled(false, lease)`):**
  1. Stops VCONN and Source VBUS (including unknown cold-boot VBUS) first. If stopping sourcing fails,
     enters `Disabled(SourceStuck)`, bleeds residual VBUS if VBUS stopped, attempts `clear_attached`
     best-effort before writing `RoleControl::FORCE_OPEN` *before* invoking `on_partner_detached`
     (so a reachable controller clears `AutoDischargeDisconnect` and avoids `Connected_Invalid`,
     while a failing `clear_attached` does not keep `Rp` presented and retries on later alerts,
     disables, or enables), calls `on_port_disabled(SourceStuck)`, and returns `Err`.
  2. Otherwise clears attached controller state (`clear_attached`) and writes
     `RoleControl::FORCE_OPEN` (`> zOPEN` without driving VBUS or VCONN, R2.5 §4.5.2.2.1). On
     `FORCE_OPEN` error, non-Source sessions keep attach configuration cleared for that session and
     otherwise stay unchanged, while an active Source session bleeds residual VBUS, detaches to stop
     external Source VBUS, and holds a steady Sink in `AttachWait.SRC` (or resets an
     already-disconnecting Source session to `Unattached`).
  3. Arms `write_vbus_discharge(true)` when tearing down `Attached.SRC` if VBUS stopped, detaches
     any partner, and closes the sink path via `write_vbus_sink(false)` (retrying once; on
     persistent `Err`, finishes `on_port_disabled` and returns `Err` so a later
     `set_enabled(false)` or VBUS alert retries). Because TCPCI `COMMAND.DisableSinkVbus` (`0x44`)
     also discharges VBUS (Table 4-27), avoid disabling a port that powers a battery-less system.
  4. Invokes `on_port_disabled(Requested)`.
- **Re-enable (`set_enabled(true, lease)`):**
  1. Cuts any boot-unknown or stuck VBUS/VCONN source (and clears attached controller state once
     sources stop), returning `Err` and incrementing `enable_failure_count` without calling
     `on_port_enabling` if stopping sourcing fails.
  2. Arms a non-blocking `EnableHold` timer for any remaining `tErrorRecovery` (100ms default, 25ms
     minimum in Table 4-34, or 240ms minimum when VCONN was sourced in the preceding state and
     `error_recovery > 0`).
  3. Calls `on_port_enabling`, clears attached state if needed, and restores `ROLE_CONTROL`
     (`on_port_disabled(EnableFailed)` on `Err`), keeping any active residual VBUS discharge
     running.
  4. Calls `on_unattached`, starts detection (`handle_cc_status`, `handle_vbus_change`,
     `set_enabled(true)`, or `set_port_type` automatically retry failed `Unattached` `ROLE_CONTROL`
     or `Look4Connection` writes while unattached), and re-samples `CC_STATUS`.

### Wake Leases

Every `TypecPort` turn taking `wake_lease: Option<&zx::EventPair>` (`handle_cc_status`,
`handle_vbus_change`, `sync_initial_state`, `set_port_type`, `set_enabled`, `recover_from_reset`,
`handle_vbus_fault`, `handle_vconn_fault`, `handle_source_supply_lost`, `retry_source_attach`)
holds that lease for the entire turn, passes it as `Option<&zx::EventPair>` to `Typec`
callbacks run on that turn, and duplicates the handle into any non-blocking `EnableHold`,
`ErrorRecovery`, debounce, `vSafe0V`, or initial `discharge_timeout` timer armed during the turn.
When a timer expires, its turn runs under the timer's stored lease and
releases it when the turn finishes (a single `discharge_timeout` disarm-retry window and `vSafe0V`
bounce re-arms run without holding a new turn lease). Disarming VBUS discharge forwards any
cancelled `vSafe0V` or `discharge_timeout` timer lease into `Typec::on_vsafe0v`, and
`recover_from_reset(None)` rescues any active `vSafe0V`, `discharge_timeout`, `ErrorRecovery`,
`debounce`, or `EnableHold` timer lease across a controller reset (aborted-turn recovery has already
cleared timer leases, so callers needing suspend protection should hold or pass a wake lease across
recovery).

### Inspect Properties

| Property | Type | Meaning |
| :--- | :--- | :--- |
| `is_connected` | bool | A partner is attached (`Attached.SNK`, `DebugAccessory.SNK`, or `Attached.SRC`) |
| `last_updated_time_ns` | int | Boot time of the last `typec_state` change |
| `cc1_state` / `cc2_state` | string | CC line state as TCPCI names it (e.g. `SNK.Power1.5`, `SRC.Rd`); `Open` while disabled |
| `typec_state` | string | Connection state as R2.5 names it (e.g. `AttachWait.SNK`) |
| `active_debounce_direction` | string | `attach`, `disconnect`, or `none` (including during `rp_value_change`) |
| `attach_count` | uint | Committed attaches |
| `source_attach_count` | uint | Committed Source attaches (`Attached.SRC`) |
| `disconnect_count` | uint | Confirmed detaches from an attached state (including disable, port-type, and reset teardown) |
| `debounce_cancelled_count` | uint | Attach or disconnect debounces cancelled or superseded before committing |
| `sink_rp_level` | string | `Default`, `1.5A`, or `3.0A`, as the attached Source advertises; absent unless attached as a Sink |
| `orientation` | string | Committed cable plug orientation (`normal` or `reverse`); absent when unattached or unoriented |
| `port_type` | string | `PortType` in effect: `sink` or `drp` |
| `try_role` | string | `TryRole` preference (`none` or `sink`); absent unless `port_type` is `drp` |
| `vbus_source_enabled` | bool | VBUS sourcing is active, or stopping / confirming VBUS sourcing off through `PortController::write_vbus_source` failed |
| `vconn_enabled` | bool | VCONN sourcing is active, or stopping VCONN sourcing through `PortController::write_vconn` failed |
| `vbus_discharge_armed` | bool | VBUS discharge is armed, or a disarm/re-arm write through `PortController::write_vbus_discharge` failed while armed |
| `vbus_sink_enabled` | bool | Controller-managed VBUS sink path is open, or closing through `PortController::write_vbus_sink` failed (`false` while `Unknown`, confirmed closed, or externally managed) |
| `role_control_synced` | bool | True unless a `recover_from_reset` or `set_enabled(true)` `ROLE_CONTROL` write failed and has not yet been re-synchronized by a subsequent write |
| `disabled_reason` | string | Why the port is disabled (`requested`, `enable_failed`, or `source_stuck`); absent unless `Disabled` |
| `role_control` | string | Last written or read `ROLE_CONTROL` terminations (e.g. `Rd/Rd`, `Rd/Open`, `DRP Rd`, `DRP Rp`, `open`), or `unknown` before the first write or read, or after a controller register reset (e.g. failed `recover_from_reset` rewrite) until rewritten or refreshed |
| `detection_pending` | bool | An `Unattached` `ROLE_CONTROL` write or `Look4Connection` failed and detection is pending automatic retry (`with_detection_retry`), or an enabled port is awaiting `ROLE_CONTROL` resynchronization |
| `turn_aborted` | bool | A mutating `TypecPort` turn was dropped mid-await; every turn except `recover_from_reset` returns `Err` until recovery runs |
| `pending_timer` | string | Name of the sleeping timer (e.g. `error_recovery`, `cc_attach`, `snk_exit`, `disconnect`, `rp_value_change`, `drp_try`, `try_cc_debounce`, `try_wait_src_debounce`, `bulk_discharge`, `vsafe0v`, `discharge_timeout`, `detection_retry`), or `none` |
| `partner_held` | bool | A partner is held in `AttachWait` until it is unplugged or its terminations change |
| `partner_held_reason` | string | `unsupported_accessory`, `attach_failed`, `disable_failed`, `vbus_fault`, `supply_lost`, `discharge_timeout`, or `none` |
| `rp_change_count` | uint | Sink `Rp` level changes reported through `Typec::on_sink_rp_changed` |
| `sink_attach_failure_count` | uint | Sink attaches whose sink path or `on_partner_attached` failed, holding the partner; not counted in `attach_count` |
| `sink_role_commit_failure_count` | uint | DRP Sink attaches whose `ROLE_CONTROL` commit (`DRP = 0`) failed after retry |
| `source_attach_failure_count` | uint | Source attaches whose `ROLE_CONTROL` commit, discharge disarm, sink path close, VBUS source enable, VCONN enable, or `on_partner_attached` failed, holding the partner; not counted in `attach_count` |
| `vbus_fault_count` | uint | VBUS faults reported in `Attached.SRC`, `TryWait.SRC` with `SRC.Rd` on one pin, `AttachWait.SRC` (unless held for `unsupported_accessory`, `vbus_fault`, `disable_failed`, or `discharge_timeout`), or while VBUS sourcing was on |
| `vconn_fault_count` | uint | VCONN overcurrent faults handled through `handle_vconn_fault` while VCONN sourcing was active or stuck |
| `source_supply_lost_count` | uint | Source sessions ended by `handle_source_supply_lost` |
| `source_stuck_count` | uint | Times VBUS or VCONN sourcing could not be cut, so the port disabled itself (`DisableReason::SourceStuck`) |
| `disable_failure_count` | uint | Failed `ROLE_CONTROL` `FORCE_OPEN` writes while disabling, entering `ErrorRecovery`, or recovering from reset |
| `enable_failure_count` | uint | Failed `set_enabled(true)` (stopping VBUS source or restoring `ROLE_CONTROL`), active `ROLE_CONTROL` / `Look4Connection` writes (including `Try.SNK` and `TryWait.SRC`), `ErrorRecovery` exit or qualify-error recovery rewrites, reset-recovery rewrites, or debounce-timer detection retries (excluding alert- and `detection_retry`-driven background retries) |
| `reset_recovery_count` | uint | Controller register resets recovered through `recover_from_reset` (failed `ROLE_CONTROL` / `Look4Connection` rewrites count in `disable_failure_count` / `enable_failure_count`) |
| `discharge_timeout_count` | uint | VBUS discharges or `AttachWait.SRC` / `TryWait.SRC` `vSafe0V` waits that expired without reaching `vSafe0V` |
| `try_snk_count` | uint | Entries into `Try.SNK` |
| `try_snk_sink_count` | uint | `Try.SNK` entries that ended in `Attached.SNK` |

The `actor` Inspect child exported by `PortHandle` / `PortStatusReader` records:

| Property | Type | Meaning |
| :--- | :--- | :--- |
| `actor_running` | bool | Whether the `PortActor` task is still running (`false` after retirement or cancellation) |
| `active_turn` | string | Currently executing actor turn (`"irq"`, `"command"`, `"timer"`, `"controller"`, or `"none"`) |
| `active_turn_started_ns` | int | Monotonic start timestamp of the active turn; absent while idle |
| `queued_messages` | uint | Count of queued `service_irq`, policy command, and `with_controller` requests |
| `max_turn_duration_ns` | uint | Maximum completed actor turn duration observed in monotonic time |
| `slow_turn_count` | uint | Count of completed actor turns taking `>= 50 ms` |

## Spec Notes

- **Try.SNK (`PortType::Drp(TryRole::Sink)`):** On `PortType::Drp(TryRole::Sink)`, `AttachWait.SRC`
  enters `Try.SNK` once per connection instead of `Attached.SRC` (R2.5 §4.5.2.2.8.2, §4.5.1.4.1),
  presenting `Rd/Rd` with VBUS and discharge off; after `TryWait.SRC` exits to `Unattached.SNK`,
  re-entering `AttachWait.SRC` within `with_try_snk_cooldown` (`500ms` default, `ZERO` to disable,
  `INFINITE` until attach/reset/disable) skips repeating `Try.SNK`.
  - After `tDRPTry` (100ms, `with_drp_try`; §4.5.2.2.12.2 uses `tDRPTry`, while `tDRPTryWait` only
    governs `Try.SNK -> Unsupported.Accessory`), single-pin `SNK.Rp` (`SNK.Rp` on both pins is
    treated as absent) held for `tTryCCDebounce` (15ms, `with_try_cc_debounce`) attaches as a Sink
    once VBUS is present. As a library extension deviating from R2.5 §4.5.2.2.12.1 (`Rd/Rd`) and
    §4.5.2.2.12.2, if live partner VBUS is present while `CC_STATUS` still reads `Open` or
    `Looking4Connection`, `Try.SNK` switches once to single-pin `Rd` on the pin sampled in
    `AttachWait.SRC` and polls `tTryCCDebounce` up to an additional `tDRPTry` before falling
    through.
  - While `SNK.Rp` holds without VBUS, `Try.SNK` waits without bound because a DRP partner may
    take `tCCDebounce` or longer to source VBUS (§4.5.3.1.4 CASE 3); lowest-`Rp` tracking carries
    across `Try.SNK` so an `Rp` rise debounces for `tRpValueChange` (§4.5.2.3).
  - If `SNK.Rp` is absent for `tTryCCDebounce` (and past any VBUS-wait bound), the port enters
    `TryWait.SRC` (`Rp/Rp`), ticking every `tTryCCDebounce` (accounting for TCPCI §4.4.6.1
    `CC_STATUS` settle time after `ROLE_CONTROL` updates) to attach as a Source after `170ms`
    (`with_try_wait_src_debounce`, extending R2.5 §4.5.2.2.13.2's `tTryCCDebounce` to match
    `tCCDebounce` so toggling DRP peers are rejected) at `vSafe0V`
    (skipping hardware discharge when partner VBUS is live while keeping its unarmed
    `DischargeTimeout` bound), or exit to `Unattached.SNK` after `tDRPTry` if `SRC.Rd` is absent
    (§4.5.2.2.13.2); past `tDRPTry`, `SRC.Rd/SRC.Rd` waits without a timer or wake lease for a CC
    change.

- **Sink disconnect:** `Attached.SNK` and `DebugAccessory.SNK` detach only on VBUS loss
  (`vSinkDisconnect`, R2.5 §4.5.2.2.5.2, §4.5.2.2.19.2). Without USB PD communication, CC reading
  `SNK.Open` while VBUS stays present (e.g. ground offset pulling Default `Rp` below `vRd-USB` under
  load) does not detach a Sink.
- **Sink `Rp` changes:** an `Rp` rise is reported only after every sample matches for
  `tRpValueChange` (15ms default within 10ms-20ms, R2.5 §4.5.2.3, Table 4-34), so one noisy
  `CC_STATUS` sample never raises the reported level. An attach-time drop commits the lower level
  immediately; if `SNK.Open` noise at expiry or two consecutive expiry read errors cancel a rise
  without a later `CC_STATUS` edge, the Sink keeps the lower committed level. An `Rp` fall cancels
  if CC returns `>=` the committed level (filtering short non-idle USB PD BMC dips, Table 4-34,
  §4.5.2.3.2.2, §4.5.2.3.3.2), while keeping its `tRpValueChange` window running across `SNK.Open`
  ground-offset chatter and lower-level steps so debouncing adds at most `tRpValueChange` (15ms),
  leaving margin within the 60ms `tSinkAdj` budget (Table 4-32) provided `Typec` callbacks complete
  promptly.
- **Disable:** `set_enabled(false)` keeps CC open for at least `tErrorRecovery` (100ms default,
  25ms minimum in R2.5 Table 4-34, raised to 240ms while the 240ms VCONN floor remains armed after
  sourcing or attempting to source VCONN until the next `Unattached` or `ErrorRecovery` settle,
  unless `error_recovery` is configured to 0) before a re-enable restores terminations. R2.5
  §4.5.2.2.1 requires this when leaving `Attached.SNK`, and the port applies it to every disable.
- **VCONN (`with_vconn_source`):** Disabled by default. When enabled, standard `Attached.SRC`
  with `SRC.Ra` on the inactive CC pin calls `PortController::write_vconn(Some(orientation))`
  before `write_vbus_source(true)` (R2.5 Table 4-32 Note 1 allows enabling VCONN before VBUS;
  TCPCI Rev 2.0 Ver 1.3 Figure 4-24; TCPCI drivers must set `TCPC_CONTROL.PlugOrientation` to
  `orientation` per §4.4.5.1 Table 4-15 before setting `POWER_CONTROL.EnableVconn = 1` per
  §4.4.5.4 Table 4-19) and before `on_partner_attached`. Boot and reset VCONN cuts
  (`write_vconn(None)`) are gated on `with_vconn_source(true)` so non-VCONN ports incur no extra
  bus I/O. `handle_vconn_fault` turns VCONN off without tearing down VBUS or the connection (or
  tears down and self-disables via `DisableReason::SourceStuck` if cutting fails); DRP ports
  discharge VCONN through `Unattached.SNK` (`Rd/Rd`).
- **Source `Rp`:** `PortType::Drp` seeds toggling with `RoleControl::DRP_RD` or `DRP_RP`, which
  advertise default USB current (`RpValue::Default`) when acting as a Source.
- **Attach lifecycle hooks (`configure_attached` / `clear_attached`):** TCPCI drivers using
  `POWER_CONTROL.AutoDischargeDisconnect` set `TCPC_CONTROL.PlugOrientation` and then
  `AutoDischargeDisconnect = 1` in `configure_attached` after `DRP = 0` (TCPCI Rev 2.0 Ver 1.3
  §4.4.5.4.1 p.56, Figure 4-24 p.94), and clear `AutoDischargeDisconnect` in `clear_attached`
  before `ROLE_CONTROL` writes or `Look4Connection` (Figure 4-25 p.95 and Figure 4-26 p.96). With
  `AutoDischargeDisconnect = 1`, TCPCI autonomously disables Source VBUS and starts discharge on
  `SRC.Open` after `tTCPCFilter` (before software runs `tSRCDisconnect`), so drivers must route
  hardware disconnect cutoffs through `handle_cc_status` rather than `handle_source_supply_lost`
  (reserved for supply loss while a Sink remains attached). Because `typec` manages Type-C attach
  state only, a USB PD layer must clear `AutoDischargeDisconnect` before `PR_Swap`, `FR_Swap`, or
  Hard Reset.
- **Not yet supported:** `Try.SRC`, Source-only `Unattached.SRC`, configurable Source `Rp`,
  `UnorientedDebugAccessory.SRC`, and post-attach `DebugAccessory.SNK` orientation updates (tracked
  in https://fxbug.dev/575661321). `SRC.Ra/SRC.Ra` enters `AttachWait.SRC` and never attaches, as
  in R2.5.

## Testing

```bash
fx test typec-tests
```
