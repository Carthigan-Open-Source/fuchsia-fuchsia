The Battery Manager component surfaces battery info to other components.

It obtains lower-level information from `fuchsia.hardware.powersource.Service`
(legacy), `fuchsia.hardware.power.battery.Service` (Fuel Gauge data plane), and
`fuchsia.hardware.power.charger.Service` (Charger status, operating mode, and
power source). It derives combined power metrics (charge source, charge status,
charging currents) and exposes `fuchsia.power.battery.BatteryManager`.

For devices that don't have a real battery, Battery Manager can _simulate
battery data_, by exposing fuchsia.power.battery.test.BatterySimulator.

On Sorrel devices, the battery driver does not provide battery info through
fuchsia.hardware.powersource.Service, and instead directly exposes
fuchsia.power.battery.BatteryInfoProvider to the primary consumer.
Hence, on Sorrel, Battery Manager is bypassed and unused.

## Battery Info Requests

`BatteryManager.GetBatteryInfo` reads the battery driver for the telemetry it
returns (voltage, current, temperature, and remaining and full charge capacity),
so a request returns present measurements rather than those of the last driver
update. The read is not cached and notifies no watcher. The level, the statuses,
the health, the average current and the time remaining are the cached ones that
watchers were last sent. If no battery driver is connected or the read fails,
the request returns the cached telemetry.

## Charge Limit Arbitration and Governors

Battery Manager runs child charge governors (listed in `governor_urls` in
`/config/config.json`) inside a `#governors` collection. Battery Manager is the
sole client of the battery and charger drivers; governors do not connect to the
drivers directly.

### Voting
Each governor is given its own `fuchsia.hardware.power.charger.Controller`
connector, so its votes are attributed to its child name (e.g., `msc`). Closing
the connection clears that governor's votes.

`ChargeLimitArbiter` combines active votes across governors and sends the
effective settings to the charger driver. The vote that charges least wins:
- **Lower charges less**: lowest active vote (`input_current_limit_ua`,
  `charge_current_limit_ua`, `float_voltage_uv`, `top_off_duration`).
- **Higher charges less**: highest active vote (`input_voltage_limit_uv`,
  `charge_term_current_ua`).
- **Operating mode**: highest-precedence vote
  (`Discharging > Passthrough > Charging`). `Otg` is rejected.

### Supervision and Reconnection
- **Governors**: If a governor exits or fails to start, Battery Manager restarts
  it with exponential backoff (2s to 60s, resetting after 60s of running).
- **Drivers**: If a battery or charger `Watch` ends, Battery Manager reconnects
  with exponential backoff (1s to 60s). Charger votes stay applied as long as
  the driver's `Controller` channel remains open.

### Debugging
`fuchsia.power.battery.test.GovernorDebug` (in the toolbox; see `battery_cli`) debugs each scope
like a charger: its composed `charger.Debug` sets sticky overrides that win over the votes they
apply to.

| Scope | Protocol | `SetControl` / `ClearControl` override | `GetState` reports | Other |
| :---- | :------- | :------------------------------------- | :----------------- | :---- |
| All governors | `GovernorDebug` | every governor's votes | every governor, `overrides`, and the `effective` values sent to the charger driver | `OpenGovernor` |
| One governor | `Governor`, from `OpenGovernor` | that governor's votes, which still compete with the others | its lifecycle, `votes`, and `overrides` | `Pause` (returns once its votes are withdrawn), `Resume` |

When `thermal_charge_limits` is configured, Battery Manager also runs an in-process
`thermal_limiter` voter outside the `#governors` collection. Its votes participate in
`ChargeControlState.effective` (and are overridden by `GovernorDebug`), while its state and
per-field votes are surfaced via Inspect rather than `ChargeControlState.governors`.

### Inspect
- `charge_limit_arbiter/elections/<field>`: `result`, `overridden`, and
  per-voter `votes` (debug overrides vote as `debug_override`, thermal charge
  limits vote as `thermal_limiter`).
- `power_observability_state_recorders/arbiter_effective_<field>` and
  `power_observability_state_recorders/arbiter_vote_<voter>_<field>`: lazy
  in-memory ring-buffer histories for effective arbitrated limits and per-voter
  contributions, created on each field's first active vote and recording
  `Unconstrained` (enum) or `-1` (numeric) when withdrawn.
- `governors/<child_name>`: `url`, `state` (`stopped`, `running`, or `paused`),
  and `restarts`.
- `governor_telemetry`: per-governor `battery_sample_interval` and
  `charger_sample_interval` votes, `wakeup`, `sample_count`, and
  `sample_lease_errors` (requests to SAG for a sample's wake lease that failed;
  the sample is then taken without one, and SAG is not asked again once it has
  closed the channel).
- `thermal_limiter`: `client_type`, `status`, `thermal_state`, and `restarts`
  (present when `thermal_charge_limits` is configured).
- `diagnostics/state`: latest `charge_source`, `charge_status`, and monotonic
  `charge_source_connected_count` / `charge_source_disconnected_count` external
  power transition counters (initial boot baseline and `Unknown` transitions
  are excluded; distinct from `diagnostics/disconnects/{battery,charger}_disconnect_count`,
  which track FIDL driver channel drops).

## Battery and Charger Status Cache

Each governor also receives its own `fuchsia.hardware.power.battery.Battery` and
`fuchsia.hardware.power.charger.Charger` connectors. Battery Manager serves them
from the driver status it caches, so governors add no bus reads or driver
clients. See `src/cache.rs` for the semantics.

Governors can also request periodic samples with `ConfigureWatch.max_interval`.
A sample notifies `BatteryInfo` watchers only if it changes a field they act on.
Products with suspend enabled must serve `fuchsia.time.alarms.WakeAlarms` from
Timekeeper (`timekeeper.serve_fuchsia_time_alarms`) so that samples can wake the
system.
