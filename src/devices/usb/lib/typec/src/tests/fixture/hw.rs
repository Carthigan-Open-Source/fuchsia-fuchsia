// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Simulated TCPC register state, fault injection schedule, write log, and synchronous hooks.

use super::harness::Gate;
use super::vbus::{FakeVbus, PowerRailMode, VbusLevel, has_partner_rp};
use crate::tests::*;

/// Single hardware write recorded by [`super::FakeTcpc`] in execution order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum HwWrite {
    Role(RoleControl),
    Sink(bool),
    Discharge(bool),
    Source(bool),
    Vconn(Option<fconnector::Orientation>),
    ConfigureAttached(PowerRole, fconnector::Orientation),
    ClearAttached,
}

/// Fault injection schedule for a [`super::FakeTcpc`] operation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tests) enum Fault {
    /// Operation succeeds normally.
    #[default]
    Ok,
    /// Fails the next check and automatically resets to [`Self::Ok`].
    Once,
    /// Fails every check until overwritten, cleared by `reset_to_disconnected`, or cleared by the
    /// matching register setter (`set_cc`, `set_vsafe0v`, `set_vbus_present`, `set_vbus_level` for
    /// `cc_read`, `vsafe0v`, and `vbus_present`).
    Always,
    /// Fails every check until cleared by `on_port_reset` or `reset_to_disconnected`.
    UntilReset,
}

impl Fault {
    pub(in crate::tests) const fn always_if(fail: bool) -> Self {
        if fail { Self::Always } else { Self::Ok }
    }

    pub(super) fn clear_always(&mut self) {
        if matches!(self, Self::Always) {
            *self = Self::Ok;
        }
    }

    pub(super) fn clear_on_reset(&mut self) {
        if matches!(self, Self::UntilReset) {
            *self = Self::Ok;
        }
    }

    pub(super) fn check(&mut self, msg: &'static str) -> Result<()> {
        match *self {
            Self::Ok => Ok(()),
            Self::Once => {
                *self = Self::Ok;
                Err(anyhow::anyhow!("{msg}"))
            }
            Self::Always | Self::UntilReset => Err(anyhow::anyhow!("{msg}")),
        }
    }
}

/// Per-operation fault injection state for [`super::FakeTcpc`].
#[derive(Default)]
pub(in crate::tests) struct Faults {
    pub(in crate::tests) cc_read: Fault,
    pub(in crate::tests) vsafe0v: Fault,
    pub(in crate::tests) vbus_present: Fault,
    pub(in crate::tests) role_read: Fault,
    pub(in crate::tests) role_write: Fault,
    pub(in crate::tests) look_for_connection: Fault,
    pub(in crate::tests) discharge: Fault,
    pub(in crate::tests) sink: Fault,
    pub(in crate::tests) source_enable: Fault,
    pub(in crate::tests) source_disable: Fault,
    pub(in crate::tests) vconn_enable: Fault,
    pub(in crate::tests) vconn_disable: Fault,
    pub(in crate::tests) configure_attached: Fault,
    pub(in crate::tests) clear_attached: Fault,
    pub(in crate::tests) attach: Fault,
}

impl Faults {
    pub(super) fn clear_until_reset(&mut self) {
        let Self {
            cc_read,
            vsafe0v,
            vbus_present,
            role_read,
            role_write,
            look_for_connection,
            discharge,
            sink,
            source_enable,
            source_disable,
            vconn_enable,
            vconn_disable,
            configure_attached,
            clear_attached,
            attach,
        } = self;
        for fault in [
            cc_read,
            vsafe0v,
            vbus_present,
            role_read,
            role_write,
            look_for_connection,
            discharge,
            sink,
            source_enable,
            source_disable,
            vconn_enable,
            vconn_disable,
            configure_attached,
            clear_attached,
            attach,
        ] {
            fault.clear_on_reset();
        }
    }
}

/// [`HwWrite`] log with independent per-kind clear cursors so clearing `hw_writes` does not
/// erase typed `*_writes` projections (and vice versa).
#[derive(Default)]
pub(super) struct WriteLog {
    entries: Vec<HwWrite>,
    all_since: usize,
    role_since: usize,
    sink_since: usize,
    discharge_since: usize,
    source_since: usize,
    vconn_since: usize,
}

impl WriteLog {
    pub(super) fn push(&mut self, write: HwWrite) {
        self.entries.push(write);
    }

    pub(super) fn hw_writes(&self) -> &[HwWrite] {
        &self.entries[self.all_since..]
    }

    pub(super) fn clear_hw_writes(&mut self) {
        self.all_since = self.entries.len();
    }

    fn collect_writes<T>(&self, since: usize, map: impl Fn(&HwWrite) -> Option<T>) -> Vec<T> {
        self.entries[since..].iter().filter_map(map).collect()
    }

    pub(super) fn role_writes(&self) -> Vec<RoleControl> {
        self.collect_writes(self.role_since, |w| match w {
            HwWrite::Role(role) => Some(*role),
            _ => None,
        })
    }

    pub(super) fn clear_role_writes(&mut self) {
        self.role_since = self.entries.len();
    }

    pub(super) fn sink_writes(&self) -> Vec<bool> {
        self.collect_writes(self.sink_since, |w| match w {
            HwWrite::Sink(enable) => Some(*enable),
            _ => None,
        })
    }

    pub(super) fn clear_sink_writes(&mut self) {
        self.sink_since = self.entries.len();
    }

    pub(super) fn discharge_writes(&self) -> Vec<bool> {
        self.collect_writes(self.discharge_since, |w| match w {
            HwWrite::Discharge(armed) => Some(*armed),
            _ => None,
        })
    }

    pub(super) fn clear_discharge_writes(&mut self) {
        self.discharge_since = self.entries.len();
    }

    pub(super) fn source_writes(&self) -> Vec<bool> {
        self.collect_writes(self.source_since, |w| match w {
            HwWrite::Source(enable) => Some(*enable),
            _ => None,
        })
    }

    pub(super) fn clear_source_writes(&mut self) {
        self.source_since = self.entries.len();
    }

    pub(super) fn vconn_writes(&self) -> Vec<Option<fconnector::Orientation>> {
        self.collect_writes(self.vconn_since, |w| match w {
            HwWrite::Vconn(orientation) => Some(*orientation),
            _ => None,
        })
    }

    pub(super) fn clear_vconn_writes(&mut self) {
        self.vconn_since = self.entries.len();
    }

    pub(super) fn clear_all(&mut self) {
        let Self {
            entries,
            all_since,
            role_since,
            sink_since,
            discharge_since,
            source_since,
            vconn_since,
        } = self;
        entries.clear();
        *all_since = 0;
        *role_since = 0;
        *sink_since = 0;
        *discharge_since = 0;
        *source_since = 0;
        *vconn_since = 0;
    }
}

/// Optional synchronous overrides for uncommon hardware quirks in tests.
///
/// Lock order: acquire `hooks` before `state`, and drop both before any `.await`.
///
/// Hooks execute while both `hooks` and `state` locks are held and must not call back into
/// `FakeTcpc` methods that lock `hooks` or `state`.
#[derive(Default)]
pub(super) struct HwHooks {
    pub(super) read_cc_status:
        Option<Box<dyn FnMut(&mut HwState) -> Option<Result<CcStatus>> + Send>>,
    pub(super) write_role_control:
        Option<Box<dyn FnMut(RoleControl, &mut HwState) -> Option<Result<()>> + Send>>,
    pub(super) write_vbus_source:
        Option<Box<dyn FnMut(bool, &mut HwState) -> Option<Result<()>> + Send>>,
    pub(super) write_vconn: Option<
        Box<dyn FnMut(Option<fconnector::Orientation>, &mut HwState) -> Option<Result<()>> + Send>,
    >,
}

impl HwHooks {
    pub(super) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Callback invocation recorded by [`super::FakeTcpc`] in execution order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum CallbackEvent {
    Attached {
        role: PowerRole,
        lease: bool,
    },
    Detached {
        lease: bool,
    },
    SinkRp {
        rp: RpValue,
        lease: bool,
    },
    Vsafe0v {
        lease: bool,
    },
    PortDisabled {
        reason: DisableReason,
        /// Last `ROLE_CONTROL` value written before this callback ran.
        role: Option<RoleControl>,
        lease: bool,
    },
    PortEnabling {
        lease: bool,
    },
    PortReset {
        /// Whether VBUS sourcing was enabled when this callback ran.
        source: bool,
        /// `ROLE_CONTROL` write count recorded since the last `clear_role_writes()`.
        role_writes: usize,
        lease: bool,
    },
}

/// Mutable hardware registers, fault schedule, callback events, and telemetry recorded by
/// [`super::FakeTcpc`].
pub(in crate::tests) struct HwState {
    pub(in crate::tests) raw_cc: CcStatus,
    pub(in crate::tests) reset_role: RoleControl,
    pub(in crate::tests) presented_role: RoleControl,
    pub(in crate::tests) toggling: bool,
    pub(in crate::tests) vbus: FakeVbus,
    pub(in crate::tests) faults: Faults,
    pub(in crate::tests) discharge_mode: PowerRailMode,
    pub(in crate::tests) sink_mode: PowerRailMode,
    pub(in crate::tests) hw_role: Option<RoleControl>,
    pub(in crate::tests) hw_sink: Option<bool>,
    pub(in crate::tests) hw_discharge: Option<bool>,
    pub(in crate::tests) hw_vconn: Option<bool>,
    pub(in crate::tests) hw_discharge_bleeding: bool,
    pub(in crate::tests) hw_attached_configured: bool,
    pub(in crate::tests) vbus_cut_failed: bool,
    pub(in crate::tests) vconn_cut_failed: bool,
    pub(super) writes: WriteLog,
    pub(super) events: Vec<CallbackEvent>,
    pub(in crate::tests) cc_read_count: usize,
    pub(in crate::tests) vbus_present_read_count: usize,
    pub(in crate::tests) unattached_count: usize,
    pub(in crate::tests) toggle_count: usize,
    pub(in crate::tests) discharge_write_attempts: usize,
    pub(in crate::tests) configure_attached_attempts: usize,
    pub(in crate::tests) clear_attached_attempts: usize,
    pub(in crate::tests) source_enabled_at_attach: Option<bool>,
    pub(in crate::tests) source_enabled_at_detach: Option<bool>,
    pub(in crate::tests) last_attach_info: Option<crate::AttachInfo>,
    pub(in crate::tests) last_reset_disabled: Option<bool>,
    pub(in crate::tests) yield_in_callbacks: bool,
}

impl HwState {
    pub(super) fn new(initial_cc: CcStatus, reset_role: RoleControl) -> Self {
        Self {
            raw_cc: initial_cc,
            reset_role,
            presented_role: reset_role,
            toggling: reset_role.drp,
            vbus: FakeVbus::new(),
            faults: Faults::default(),
            discharge_mode: PowerRailMode::Normal,
            sink_mode: PowerRailMode::Normal,
            hw_role: None,
            hw_sink: None,
            hw_discharge: None,
            hw_vconn: None,
            hw_discharge_bleeding: false,
            hw_attached_configured: false,
            vbus_cut_failed: false,
            vconn_cut_failed: false,
            writes: WriteLog::default(),
            events: Vec::new(),
            cc_read_count: 0,
            vbus_present_read_count: 0,
            unattached_count: 0,
            toggle_count: 0,
            discharge_write_attempts: 0,
            configure_attached_attempts: 0,
            clear_attached_attempts: 0,
            source_enabled_at_attach: None,
            source_enabled_at_detach: None,
            last_attach_info: None,
            last_reset_disabled: None,
            yield_in_callbacks: false,
        }
    }

    pub(super) fn current_vbus_level(&self) -> VbusLevel {
        let partner_rp = has_partner_rp(self.raw_cc);
        self.vbus.level(partner_rp)
    }

    pub(super) fn reset_hw(&mut self, role: RoleControl) {
        self.reset_role = role;
        self.presented_role = role;
        self.toggling = role.drp;
        self.vbus.local_sourced = false;
        self.vbus.lingering_local_vbus = false;
        self.vbus.override_level = None;
        self.discharge_mode = PowerRailMode::Normal;
        self.sink_mode = PowerRailMode::Normal;
        self.faults = Faults::default();
        self.hw_discharge = None;
        self.hw_vconn = None;
        self.hw_discharge_bleeding = false;
        self.hw_attached_configured = false;
        self.vbus_cut_failed = false;
        self.vconn_cut_failed = false;
        self.hw_sink = None;
        self.hw_role = None;
        self.writes.clear_all();
        self.events.clear();
        self.discharge_write_attempts = 0;
        self.configure_attached_attempts = 0;
        self.clear_attached_attempts = 0;
        self.last_attach_info = None;
        self.last_reset_disabled = None;
    }
}

/// Shared hardware state and blocking gates for [`super::FakeTcpc`].
pub(in crate::tests) struct FakeTcpcHw {
    pub(super) state: Mutex<HwState>,
    pub(super) hooks: Mutex<HwHooks>,
    pub(in crate::tests) cc_read: Gate,
    pub(in crate::tests) attach: Gate,
    pub(in crate::tests) detach: Gate,
    pub(in crate::tests) vsafe0v_read: Gate,
}

impl FakeTcpcHw {
    pub(in crate::tests) fn new(config: &TypecConfig, initial_cc: CcStatus) -> Arc<Self> {
        let reset_role = config.port_type.role_control();
        Arc::new(Self {
            state: Mutex::new(HwState::new(initial_cc, reset_role)),
            hooks: Mutex::new(HwHooks::default()),
            cc_read: Gate::new(),
            attach: Gate::new(),
            detach: Gate::new(),
            vsafe0v_read: Gate::new(),
        })
    }

    pub(in crate::tests) fn hw(&self) -> fuchsia_sync::MutexGuard<'_, HwState> {
        self.state.try_lock().expect("HwState already locked")
    }

    pub(super) fn hooks(&self) -> fuchsia_sync::MutexGuard<'_, HwHooks> {
        self.hooks.try_lock().expect("HwHooks already locked")
    }

    pub(in crate::tests) fn hw_writes(&self) -> Vec<HwWrite> {
        self.hw().writes.hw_writes().to_vec()
    }

    pub(in crate::tests) fn clear_hw_writes(&self) {
        self.hw().writes.clear_hw_writes();
    }

    pub(in crate::tests) fn events(&self) -> Vec<CallbackEvent> {
        self.hw().events.clone()
    }

    pub(in crate::tests) fn reset_hw(&self, role: RoleControl) {
        self.hooks().clear();
        self.hw().reset_hw(role);
    }
}

/// Verifies that clearing one `WriteLog` projection does not erase other projections and that
/// `clear_all` empties stored entries and resets all cursors.
#[fuchsia::test]
fn test_write_log_per_kind_cursors_and_clear_all() {
    let mut log = WriteLog::default();
    log.push(HwWrite::Role(RoleControl::STATIC_RD));
    log.push(HwWrite::Sink(true));
    log.push(HwWrite::Discharge(false));
    log.push(HwWrite::Source(true));

    log.clear_role_writes();
    assert!(log.role_writes().is_empty());
    assert_eq!(log.sink_writes(), vec![true]);
    assert_eq!(log.discharge_writes(), vec![false]);
    assert_eq!(log.source_writes(), vec![true]);
    assert_eq!(log.hw_writes().len(), 4);

    log.clear_hw_writes();
    assert!(log.hw_writes().is_empty());
    assert_eq!(log.sink_writes(), vec![true]);

    log.clear_all();
    assert!(log.entries.is_empty());
    assert!(log.hw_writes().is_empty());
    assert!(log.role_writes().is_empty());
    assert!(log.sink_writes().is_empty());
    assert!(log.discharge_writes().is_empty());
    assert!(log.source_writes().is_empty());
}
