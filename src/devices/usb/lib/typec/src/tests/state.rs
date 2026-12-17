// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::cc::{Accessory, CcPinState, CcStatus, PowerRole, RoleControl, RpValue};
use crate::port::*;
use fidl_next_fuchsia_hardware_usb_connector::Orientation;

const NOW: zx::BootInstant = zx::BootInstant::from_nanos(100_000_000);
const DEADLINE: zx::BootInstant = zx::BootInstant::from_nanos(270_000_000);
const TRY_DEADLINE: zx::BootInstant =
    zx::BootInstant::from_nanos(NOW.into_nanos() + crate::port::DEFAULT_T_DRP_TRY.into_nanos());

/// Returns a [`Machine`] for a [`PortType::Drp`] port, which accepts Sink and Source partners.
fn drp_machine() -> Machine {
    let mut machine = Machine::new();
    machine.port_type = PortType::Drp(TryRole::None);
    machine
}

/// Verifies that `TypecState`, `DebounceDirection`, `DebounceTimer`, and `Phase::debounce_timer`
/// format labels and report state predicates.
#[fuchsia::test]
fn test_typec_state_predicates() {
    assert!(!TypecState::UnattachedSnk.is_attached());
    assert!(TypecState::UnattachedSnk.is_unattached());
    assert!(!TypecState::UnattachedSrc.is_attached());
    assert!(TypecState::UnattachedSrc.is_unattached());
    assert!(!TypecState::AttachWaitSnk.is_attached());
    assert!(TypecState::AttachedSnk.is_attached());
    assert!(TypecState::DebugAccessorySnk.is_attached());
    assert!(!TypecState::DebugAccessorySnk.is_unattached());
    assert!(!TypecState::AttachWaitSrc.is_attached());
    assert!(TypecState::AttachedSrc.is_attached());
    assert!(!TypecState::Disabled.is_attached());

    assert!(!TypecState::AttachedSnk.is_sourcing_vbus());
    assert!(!TypecState::DebugAccessorySnk.is_sourcing_vbus());
    assert!(TypecState::AttachedSrc.is_sourcing_vbus());
    assert!(!TypecState::ErrorRecovery.is_attached());
    assert!(!TypecState::ErrorRecovery.is_unattached());
    assert!(!TypecState::ErrorRecovery.is_sourcing_vbus());
    assert!(!TypecState::TrySnk.is_attached());
    assert!(!TypecState::TrySnk.is_unattached());
    assert!(!TypecState::TrySnk.is_sourcing_vbus());
    assert!(!TypecState::TryWaitSrc.is_attached());
    assert!(!TypecState::TryWaitSrc.is_unattached());
    assert!(!TypecState::TryWaitSrc.is_sourcing_vbus());

    assert_eq!(TypecState::AttachedSnk.power_role(), Some(PowerRole::Sink));
    assert_eq!(TypecState::DebugAccessorySnk.power_role(), Some(PowerRole::Sink));
    assert_eq!(TypecState::AttachedSrc.power_role(), Some(PowerRole::Source));
    assert_eq!(TypecState::AttachWaitSnk.power_role(), None);
    assert_eq!(TypecState::UnattachedSnk.power_role(), None);
    assert_eq!(TypecState::UnattachedSrc.power_role(), None);
    assert_eq!(TypecState::ErrorRecovery.power_role(), None);
    assert_eq!(TypecState::TrySnk.power_role(), None);
    assert_eq!(TypecState::TryWaitSrc.power_role(), None);

    assert_eq!(TypecState::TrySnk.as_str(), "Try.SNK");
    assert_eq!(TypecState::TryWaitSrc.as_str(), "TryWait.SRC");

    assert_eq!(DebounceDirection::Attach.as_str(), "attach");
    assert_eq!(DebounceDirection::Disconnect.as_str(), "disconnect");

    assert_eq!(DebounceTimer::CcAttach.as_str(), "cc_attach");
    assert_eq!(DebounceTimer::SnkExit.as_str(), "snk_exit");
    assert_eq!(DebounceTimer::SrcDisconnect.as_str(), "disconnect");
    assert_eq!(DebounceTimer::RpValueChange.as_str(), "rp_value_change");
    assert_eq!(DebounceTimer::DrpTry.as_str(), "drp_try");
    assert_eq!(DebounceTimer::TryCcDebounce { deadline: None }.as_str(), "try_cc_debounce");
    assert_eq!(DebounceTimer::TryWaitSrcDebounce.as_str(), "try_wait_src_debounce");

    const VBUS_WAIT_DEADLINE: zx::BootInstant = zx::BootInstant::from_nanos(100_000_000);
    let cc = CcStatus::default();
    assert_eq!(Phase::Unattached(PowerRole::Sink).debounce_timer(), None);
    assert_eq!(
        Phase::TrySnk {
            probed_pin: Orientation::Normal,
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingDrpTry,
        }
        .debounce_timer(),
        Some(DebounceTimer::DrpTry)
    );
    assert_eq!(
        Phase::TrySnk {
            probed_pin: Orientation::Normal,
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::Debouncing { rp: true },
        }
        .debounce_timer(),
        Some(DebounceTimer::TryCcDebounce { deadline: None })
    );
    assert_eq!(
        Phase::TrySnk {
            probed_pin: Orientation::Normal,
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::PollingVbusWait,
        }
        .debounce_timer(),
        Some(DebounceTimer::TryCcDebounce { deadline: Some(VBUS_WAIT_DEADLINE) })
    );
    assert_eq!(
        Phase::TrySnk {
            probed_pin: Orientation::Normal,
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
        }
        .debounce_timer(),
        None
    );
    assert_eq!(
        Phase::TryWaitSrc {
            stage: TryWaitSrcStage::Debouncing { rd_seen: false },
            deadline: DEADLINE,
        }
        .debounce_timer(),
        Some(DebounceTimer::TryCcDebounce { deadline: Some(DEADLINE) })
    );
    assert_eq!(
        Phase::TryWaitSrc {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            deadline: DEADLINE,
        }
        .debounce_timer(),
        Some(DebounceTimer::TryWaitSrcDebounce)
    );
    assert_eq!(
        Phase::TryWaitSrc { stage: TryWaitSrcStage::WaitingForVbus, deadline: DEADLINE }
            .debounce_timer(),
        None
    );
    assert_eq!(
        Phase::TryWaitSrc { stage: TryWaitSrcStage::Parked, deadline: DEADLINE }.debounce_timer(),
        None
    );
    assert_eq!(
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
            .debounce_timer(),
        Some(DebounceTimer::CcAttach)
    );
    assert_eq!(
        Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::Held(HoldReason::SupplyLost),
        }
        .debounce_timer(),
        Some(DebounceTimer::BulkDischarge)
    );
    assert_eq!(
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::WaitingForVbus }
            .debounce_timer(),
        None
    );
    assert_eq!(
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingSnkExit }
            .debounce_timer(),
        Some(DebounceTimer::SnkExit)
    );
    assert_eq!(
        Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
        }
        .debounce_timer(),
        None
    );
    assert_eq!(
        Phase::AttachedSrc { cc_status: cc, vconn: false, disconnecting: false }.debounce_timer(),
        None
    );
    assert_eq!(Phase::ErrorRecovery.debounce_timer(), None);
    assert_eq!(
        Phase::AttachedSrc { cc_status: cc, vconn: false, disconnecting: true }.debounce_timer(),
        Some(DebounceTimer::SrcDisconnect)
    );
    assert_eq!(
        Phase::AttachedSnk { cc_status: cc, rp: RpValue::Default, stage: SinkStage::Steady }
            .debounce_timer(),
        None
    );
    assert_eq!(
        Phase::AttachedSnk {
            cc_status: cc,
            rp: RpValue::Default,
            stage: SinkStage::DebouncingRpRise { candidate: cc },
        }
        .debounce_timer(),
        Some(DebounceTimer::RpValueChange)
    );
    assert_eq!(
        Phase::AttachedSnk {
            cc_status: cc,
            rp: RpValue::Rp3_0A,
            stage: SinkStage::DebouncingRpFall { floor: RpValue::Default },
        }
        .debounce_timer(),
        Some(DebounceTimer::RpValueChange)
    );

    for (state, label) in [
        (TypecState::UnattachedSnk, "Unattached.SNK"),
        (TypecState::UnattachedSrc, "Unattached.SRC"),
        (TypecState::AttachWaitSnk, "AttachWait.SNK"),
        (TypecState::AttachWaitSrc, "AttachWait.SRC"),
        (TypecState::AttachedSnk, "Attached.SNK"),
        (TypecState::AttachedSrc, "Attached.SRC"),
        (TypecState::DebugAccessorySnk, "DebugAccessory.SNK"),
        (TypecState::ErrorRecovery, "ErrorRecovery"),
        (TypecState::Disabled, "Disabled"),
    ] {
        assert_eq!(state.as_str(), label);
    }
}

/// Verifies that `Machine` projects `Phase` variants onto `TypecState`, `orientation`,
/// `accessory`, and `uncommitted_debounce_direction`, and settles uncommitted debounce states on
/// `cancel_debounce`, `set_disabled`, and `reset_to_disconnected`.
#[fuchsia::test]
fn test_machine_phase_projections_and_lifecycle_controls() {
    let mut machine = drp_machine();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);

    assert_eq!(machine.orientation(), None);
    assert_eq!(machine.accessory(), None);
    assert_eq!(machine.uncommitted_debounce_direction(), None);

    machine.cc_status = snk_dbg;
    machine.set_phase(Phase::AttachWait {
        role: PowerRole::Sink,
        stage: AttachWaitStage::DebouncingCc,
    });
    assert_eq!(machine.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(machine.orientation(), Some(Orientation::Normal));
    assert_eq!(machine.accessory(), None);
    assert_eq!(machine.uncommitted_debounce_direction(), Some(DebounceDirection::Attach));
    machine.sink_debug_accessory_mode = true;
    assert_eq!(machine.accessory(), Some(Accessory::DebugAccessorySnk));

    machine.set_phase(Phase::AttachWait {
        role: PowerRole::Sink,
        stage: AttachWaitStage::DebouncingSnkExit,
    });
    assert_eq!(machine.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(machine.orientation(), None);
    assert_eq!(machine.uncommitted_debounce_direction(), Some(DebounceDirection::Disconnect));

    machine.cc_status = src_cc2;
    machine.set_phase(Phase::AttachWait {
        role: PowerRole::Source,
        stage: AttachWaitStage::DebouncingCc,
    });
    assert_eq!(machine.typec_state(), TypecState::AttachWaitSrc);
    assert_eq!(machine.orientation(), Some(Orientation::Reverse));
    machine.cancel_debounce();
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(machine.uncommitted_debounce_direction(), None);
    assert_eq!(machine.telemetry.debounce_cancelled_count, 1);

    machine.cc_status = snk_cc1;
    machine.set_phase(Phase::AttachWait {
        role: PowerRole::Sink,
        stage: AttachWaitStage::DebouncingCc,
    });
    machine.reset_to_disconnected();
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.typec_state(), TypecState::UnattachedSnk);
    assert_eq!(machine.uncommitted_debounce_direction(), None);
    assert_eq!(machine.telemetry.debounce_cancelled_count, 2);

    machine.cc_status = CcStatus::default();
    machine.set_phase(Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true });
    assert_eq!(machine.typec_state(), TypecState::AttachedSrc);
    assert_eq!(machine.orientation(), Some(Orientation::Reverse));
    assert_eq!(machine.uncommitted_debounce_direction(), Some(DebounceDirection::Disconnect));
    machine.cancel_debounce();
    assert_eq!(
        machine.phase,
        Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false }
    );
    assert_eq!(machine.visible_cc_status(), src_cc2);
    assert_eq!(machine.uncommitted_debounce_direction(), None);
    assert_eq!(machine.telemetry.debounce_cancelled_count, 3);

    assert!(machine.set_disabled(true));
    assert_eq!(machine.typec_state(), TypecState::Disabled);
    assert!(!machine.typec_state().is_unattached());
    assert!(!machine.typec_state().is_attached());
    assert_eq!(machine.visible_cc_status(), CcStatus::default());
    assert_eq!(machine.orientation(), None);
    assert_eq!(machine.accessory(), None);
    assert!(!machine.set_disabled(true));

    assert!(machine.set_disabled(false));
    assert_eq!(machine.typec_state(), TypecState::AttachedSrc);
    assert!(machine.typec_state().is_attached());
    assert!(!machine.typec_state().is_unattached());
    assert!(!machine.set_disabled(false));

    machine.reset_to_disconnected();
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.typec_state(), TypecState::UnattachedSnk);
    assert!(machine.typec_state().is_unattached());
    assert!(!machine.typec_state().is_attached());
    assert_eq!(machine.telemetry.debounce_cancelled_count, 3);

    let lone_src_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::Open);
    machine.cc_status = lone_src_ra;
    assert_eq!(machine.visible_cc_status(), lone_src_ra);
    assert!(machine.set_disabled(true));
    assert!(machine.set_disabled(false));
    assert_eq!(machine.visible_cc_status(), CcStatus::default());

    machine.set_phase(Phase::AttachedSnk {
        cc_status: snk_dbg,
        rp: RpValue::Rp3_0A,
        stage: SinkStage::Steady,
    });
    assert_eq!(machine.uncommitted_debounce_direction(), None);
    assert_eq!(machine.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(machine.sink_rp_level(), Some(RpValue::Rp3_0A));
    assert!(machine.set_disabled(true));
    assert_eq!(machine.sink_rp_level(), None);
    assert!(machine.set_disabled(false));
    assert_eq!(machine.sink_rp_level(), Some(RpValue::Rp3_0A));
}

/// Verifies that `vbus_action` selects attach qualification or Sink disconnect monitoring only in
/// phases that transition on VBUS edges, and `NoTransition` otherwise (including while disabled).
#[fuchsia::test]
fn test_machine_vbus_action() {
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);

    let mut machine = Machine::new();
    machine.sink_debug_accessory_mode = true;
    assert_eq!(machine.vbus_action(), VbusAction::NoTransition);

    machine.phase =
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc };
    assert_eq!(machine.vbus_action(), VbusAction::NoTransition);

    machine.phase =
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::WaitingForVbus };
    assert_eq!(machine.vbus_action(), VbusAction::QualifyAttach(PowerRole::Sink));

    machine.phase =
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::WaitingForVbus };
    assert_eq!(machine.vbus_action(), VbusAction::QualifyAttach(PowerRole::Source));

    machine.phase =
        Phase::AttachedSnk { cc_status: snk_cc1, rp: RpValue::Default, stage: SinkStage::Steady };
    assert_eq!(machine.vbus_action(), VbusAction::CheckSinkDisconnect);

    machine.phase =
        Phase::AttachedSnk { cc_status: snk_dbg, rp: RpValue::Rp3_0A, stage: SinkStage::Steady };
    assert_eq!(machine.vbus_action(), VbusAction::CheckSinkDisconnect);
    assert!(machine.set_disabled(true));
    assert_eq!(machine.vbus_action(), VbusAction::NoTransition);
    assert!(machine.set_disabled(false));

    machine.phase = Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false };
    assert_eq!(machine.vbus_action(), VbusAction::NoTransition);
}

/// Verifies every `(Phase, Event)` arm of `Machine::transition` in isolation via a transition
/// table, asserting resulting `Phase`, `Step`, and telemetry counter deltas.
#[fuchsia::test]
fn test_transition_table_arms() {
    let open = CcStatus::default();
    let searching = CcStatus::LOOKING4CONNECTION;
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let ra_cc1 = CcStatus::new(CcPinState::SrcRa, CcPinState::Open);
    let ra_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRa);
    let ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
    let src_dbg = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let snk_dbg_1a5 = CcStatus::new(CcPinState::SnkPower1_5, CcPinState::SnkDefault);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Deltas {
        disconnect: u64,
        cancelled: u64,
    }

    impl Deltas {
        const NONE: Self = Self { disconnect: 0, cancelled: 0 };
    }

    struct Case {
        initial: Phase,
        sink_debug: bool,
        event: Event,
        next: Phase,
        step: Step,
        deltas: Deltas,
    }

    let cases = [
        // --- Phase::Unattached(PowerRole::Sink) ---
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(snk_cc1),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(ra_cc1),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(ra_ra),
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            step: Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: false,
            event: Event::CcChanged(src_dbg),
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            step: Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::Unattached(PowerRole::Sink),
            sink_debug: true,
            event: Event::CcChanged(snk_dbg),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink))),
            deltas: Deltas::NONE,
        },
        // --- Phase::AttachWait (DebouncingCc) ---
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1_3a0),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc2),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_dbg),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(ra_cc1),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: true },
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: false },
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: snk_cc2, vbus_ready: true },
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: searching, vbus_ready: true },
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: searching, vbus_ready: true },
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: src_cc1, vbus_ready: false },
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::WaitingForVbus,
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        // --- Phase::AttachWait (WaitingForVbus) ---
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1_3a0),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: src_cc1, vbus_ready: true },
            next: Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::CcChanged(src_cc1),
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            step: Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: snk_cc1, vbus_ready: false },
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: snk_cc1, vbus_ready: true },
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink))),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::WaitingForVbus,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: snk_cc2, vbus_ready: true },
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        // --- Phase::AttachWait (DebouncingSnkExit & Held) ---
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: open, vbus_ready: false },
            next: Phase::Unattached(PowerRole::Source),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: false,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: false },
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc2),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            sink_debug: true,
            event: Event::CcChanged(snk_dbg),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(snk_dbg_1a5),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1_3a0),
            next: Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingSnkExit,
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(src_dbg),
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(src_cc1),
            next: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc,
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
            },
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false,
            })),
            deltas: Deltas::NONE,
        },
        // --- Phase::AttachedSnk & Phase::AttachedSrc ---
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1_3a0),
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::DebouncingRpRise { candidate: snk_cc1_3a0 },
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1_3a0,
                rp: RpValue::Rp3_0A,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::CcChanged(snk_cc1),
            next: Phase::AttachedSnk {
                cc_status: snk_cc1_3a0,
                rp: RpValue::Rp3_0A,
                stage: SinkStage::DebouncingRpFall { floor: RpValue::Default },
            },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: open, vbus_ready: true },
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: snk_cc1, vbus_ready: false },
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: Some(PowerRole::Sink),
                resample_cc: true,
            })),
            deltas: Deltas { disconnect: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::VbusChanged { cc: open, vbus_ready: false },
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: Some(PowerRole::Sink),
                resample_cc: false,
            })),
            deltas: Deltas { disconnect: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSnk {
                cc_status: snk_dbg,
                rp: RpValue::Rp3_0A,
                stage: SinkStage::Steady,
            },
            sink_debug: true,
            event: Event::CcChanged(open),
            next: Phase::AttachedSnk {
                cc_status: snk_dbg,
                rp: RpValue::Rp3_0A,
                stage: SinkStage::Steady,
            },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(src_dbg),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(ra_cc2),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::ErrorRecovery,
            sink_debug: false,
            event: Event::CcChanged(src_cc1),
            next: Phase::ErrorRecovery,
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(ra_cc1),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(searching),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: true, disconnecting: false },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: true, disconnecting: true },
            step: Step::Advanced(None),
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: true, disconnecting: true },
            sink_debug: false,
            event: Event::CcChanged(src_cc2),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: true, disconnecting: false },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            sink_debug: false,
            event: Event::CcChanged(open),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            sink_debug: false,
            event: Event::CcChanged(src_cc2),
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            sink_debug: false,
            event: Event::DebounceExpired { cc: src_cc2, vbus_ready: false },
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            step: Step::Advanced(None),
            deltas: Deltas { cancelled: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            sink_debug: false,
            event: Event::DebounceExpired { cc: open, vbus_ready: false },
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: Some(PowerRole::Source),
                resample_cc: false,
            })),
            deltas: Deltas { disconnect: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: true },
            sink_debug: false,
            event: Event::DebounceExpired { cc: src_cc1, vbus_ready: false },
            next: Phase::Unattached(PowerRole::Sink),
            step: Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: Some(PowerRole::Source),
                resample_cc: true,
            })),
            deltas: Deltas { disconnect: 1, ..Deltas::NONE },
        },
        Case {
            initial: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            sink_debug: false,
            event: Event::VbusChanged { cc: open, vbus_ready: false },
            next: Phase::AttachedSrc { cc_status: src_cc2, vconn: false, disconnecting: false },
            step: Step::Absorbed,
            deltas: Deltas::NONE,
        },
    ];

    for (idx, case) in cases.iter().enumerate() {
        let mut machine = drp_machine();
        machine.vconn_source = matches!(case.initial, Phase::AttachedSrc { vconn: true, .. });
        machine.phase = case.initial;
        machine.cc_status = match case.initial {
            Phase::AttachWait {
                role: PowerRole::Sink,
                stage: AttachWaitStage::DebouncingCc | AttachWaitStage::WaitingForVbus,
            } => snk_cc1,
            Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::Held(..) } => {
                snk_dbg
            }
            Phase::AttachWait {
                role: PowerRole::Source,
                stage: AttachWaitStage::DebouncingCc | AttachWaitStage::WaitingForVbus,
            } => src_cc1,
            Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::Held(..) } => {
                ra_ra
            }
            _ => open,
        };
        machine.sink_debug_accessory_mode = case.sink_debug;
        let step = machine.transition(case.event, NOW);
        assert_eq!(step, case.step, "table case {idx} transition mismatch");
        assert_eq!(machine.phase, case.next, "table case {idx} phase mismatch");
        assert_eq!(machine.telemetry.attach_count, 0, "table case {idx} attach_count mismatch");
        assert_eq!(
            Deltas {
                disconnect: machine.telemetry.disconnect_count,
                cancelled: machine.telemetry.debounce_cancelled_count,
            },
            case.deltas,
            "table case {idx} telemetry delta mismatch"
        );
    }
}

/// Verifies that attaching commits the attach-time `Rp` level, `VbusChanged` detaches an
/// `Attached.SNK` partner into `Unattached`, a fresh `CcChanged` sample re-enters `AttachWait.SNK`,
/// and Source attach reaches `Attached.SRC`.
#[fuchsia::test]
fn test_vbus_loss_and_commit_lifecycle() {
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);

    let mut machine = Machine::new();
    assert!(machine.allows_vsafe0v_disarm());
    assert!(machine.allows_on_vsafe0v());
    assert_eq!(
        machine.transition(Event::CcChanged(snk_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert!(!machine.allows_vsafe0v_disarm());
    assert!(!machine.allows_on_vsafe0v());
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert!(!machine.allows_vsafe0v_disarm());
    assert_eq!(machine.sink_rp_level(), Some(RpValue::Default));

    assert_eq!(
        machine.transition(Event::VbusChanged { cc: snk_cc1_3a0, vbus_ready: false }, NOW),
        Step::Advanced(Some(Effect::EnterUnattached {
            detached_from: Some(PowerRole::Sink),
            resample_cc: true,
        }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.cc_status, CcStatus::default());
    assert_eq!(
        machine.transition(Event::CcChanged(snk_cc1_3a0), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
    );

    let mut machine = drp_machine();
    assert_eq!(
        machine.transition(Event::CcChanged(src_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert!(machine.allows_vsafe0v_disarm());
    assert!(!machine.allows_on_vsafe0v());
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
    );
    assert!(!machine.allows_vsafe0v_disarm());
    assert_eq!(machine.typec_state(), TypecState::AttachedSrc);
}

/// Verifies that `DebugAccessory.SNK` reports its state, stays attached across a CC change to
/// `Open`, and detaches only on `VbusChanged`.
#[fuchsia::test]
fn test_debug_accessory_snk_exits_only_on_vbus_loss() {
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let open = CcStatus::default();
    let attached =
        Phase::AttachedSnk { cc_status: snk_dbg, rp: RpValue::Rp3_0A, stage: SinkStage::Steady };

    let mut machine = Machine::new();
    machine.sink_debug_accessory_mode = true;
    assert_eq!(
        machine.transition(Event::CcChanged(snk_dbg), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_dbg, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(machine.typec_state(), TypecState::DebugAccessorySnk);
    assert_eq!(machine.accessory(), Some(Accessory::DebugAccessorySnk));

    assert_eq!(machine.transition(Event::CcChanged(open), NOW), Step::Absorbed);
    assert_eq!(machine.phase, attached);
    assert_eq!(machine.typec_state(), TypecState::DebugAccessorySnk);

    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: false }, NOW),
        Step::Advanced(Some(Effect::EnterUnattached {
            detached_from: Some(PowerRole::Sink),
            resample_cc: false,
        }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
}

/// Verifies that an event the current phase ignores leaves `phase`, `cc_status`, and telemetry
/// unchanged across disabled, `Unattached`, `DebouncingCc`, `WaitingForVbus`, `Held`, and
/// `Attached.{SNK,SRC}` states.
#[fuchsia::test]
fn test_ignored_event_keeps_cc_status() {
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let snk_dbg = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::SnkDefault);
    let searching = CcStatus::LOOKING4CONNECTION;
    let open = CcStatus::default();

    let mut disabled = Machine::new();
    assert!(disabled.set_disabled(true));
    assert_eq!(disabled.transition(Event::CcChanged(snk_cc1), NOW), Step::Absorbed);
    assert_eq!(
        disabled.transition(Event::DebounceExpired { cc: snk_cc1, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        disabled.transition(Event::VbusChanged { cc: snk_cc1, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(disabled.transition_initial(snk_cc1, true, true, NOW), Step::Absorbed);
    assert_eq!(disabled.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(disabled.cc_status, open);
    assert_eq!(disabled.telemetry.attach_count, 0);

    let mut machine = Machine::new();
    machine.cc_status = snk_cc1;
    assert_eq!(machine.transition(Event::CcChanged(searching), NOW), Step::Absorbed);
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(machine.cc_status, snk_cc1);

    let mut machine = Machine::new();
    assert_eq!(
        machine.transition(Event::CcChanged(snk_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(machine.cc_status, snk_cc1);
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc1, vbus_ready: false }, NOW),
        Step::Advanced(None)
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::WaitingForVbus }
    );
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: false }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: false }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::WaitingForVbus }
    );
    assert_eq!(machine.cc_status, snk_cc1);
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: snk_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(machine.transition(Event::CcChanged(searching), NOW), Step::Absorbed);
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(machine.cc_status, snk_cc1);

    // An `Rp/Rp` Debug Accessory with Sink Debug Accessory Mode off is held in `AttachWait.SNK`.
    let held = Phase::AttachWait {
        role: PowerRole::Sink,
        stage: AttachWaitStage::Held(HoldReason::UnsupportedAccessory),
    };
    let mut machine = Machine::new();
    assert_eq!(
        machine.transition(Event::CcChanged(snk_dbg), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(machine.phase, held);
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: true }, NOW),
        Step::Absorbed
    );
    assert_eq!(machine.cc_status, snk_dbg);
    assert_eq!(machine.transition(Event::CcChanged(snk_dbg), NOW), Step::Absorbed);
    assert_eq!(machine.phase, held);

    let mut machine = drp_machine();
    assert_eq!(
        machine.transition(Event::CcChanged(src_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
    );
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: open, vbus_ready: false }, NOW),
        Step::Absorbed
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: false }, NOW),
        Step::Absorbed
    );
    assert_eq!(machine.cc_status, src_cc1);
}

/// Verifies that `Machine::transition_initial` skips `tCCDebounce` for a Source partner only when
/// VBUS is already present (debouncing `tCCDebounce` otherwise), keeps `tCCDebounce` for a fresh
/// Sink partner, qualifies an existing `WaitingForVbus` stage, and upgrades `Looking4Connection` in
/// `Unattached` to `Step::Advanced(Some(Effect::EnterUnattached))`.
#[fuchsia::test]
fn test_transition_initial() {
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let searching = CcStatus::LOOKING4CONNECTION;

    // 1. Initial-sync Sink with VBUS ready commits `Attached.SNK` immediately, and an idempotent
    // repeat while already attached is absorbed.
    let mut machine = Machine::new();
    assert_eq!(machine.initial_vbus_role(snk_cc1), Some(PowerRole::Sink));
    assert_eq!(
        machine.transition_initial(snk_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachedSnk { cc_status: snk_cc1, rp: RpValue::Default, stage: SinkStage::Steady }
    );
    assert_eq!(machine.debounce_timer(), None);
    assert_eq!(machine.transition_initial(snk_cc1, true, true, NOW), Step::Absorbed);

    // 2. Initial-sync Sink without VBUS debounces `tCCDebounce` (`DebouncingCc`) per R2.5
    // §4.5.2.2.4.2; a follow-up `transition_initial` once VBUS is ready supersedes either
    // `DebouncingCc` or `WaitingForVbus` into `Attached.SNK`.
    let mut machine = Machine::new();
    assert_eq!(
        machine.transition_initial(snk_cc1, false, true, NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
    );
    assert_eq!(machine.debounce_timer(), Some(DebounceTimer::CcAttach));
    assert_eq!(
        machine.transition_initial(snk_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(machine.typec_state(), TypecState::AttachedSnk);

    let mut machine = Machine::new();
    assert_eq!(
        machine.transition_initial(snk_cc1, false, true, NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc1, vbus_ready: false }, NOW),
        Step::Advanced(None)
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::WaitingForVbus }
    );
    assert_eq!(machine.debounce_timer(), None);
    assert_eq!(
        machine.transition_initial(snk_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(machine.typec_state(), TypecState::AttachedSnk);

    // 3. Initial-sync Source partner still debounces `tCCDebounce` first, then qualifies `vSafe0V`
    // once in `WaitingForVbus`.
    let mut machine = drp_machine();
    assert_eq!(machine.initial_vbus_role(src_cc1), None);
    assert_eq!(
        machine.transition_initial(src_cc1, false, true, NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::DebouncingCc }
    );
    assert_eq!(machine.debounce_timer(), Some(DebounceTimer::CcAttach));
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: false }, NOW),
        Step::Advanced(None)
    );
    assert_eq!(machine.initial_vbus_role(src_cc1), Some(PowerRole::Source));
    assert_eq!(
        machine.transition_initial(src_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
    );
    assert_eq!(machine.typec_state(), TypecState::AttachedSrc);

    // 4. Initial-sync `Looking4Connection` in `Unattached` returns
    // `Step::Advanced(Some(Effect::EnterUnattached { .. }))` so `on_unattached` runs.
    let mut machine = Machine::new();
    assert_eq!(
        machine.transition_initial(searching, false, true, NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.cc_status, searching);

    // 5. Switching from `AttachWait.SRC` to a Source partner with VBUS present enters
    // `AttachWait.SNK` and debounces `tCCDebounce` rather than bypassing `enter_attach_wait`.
    let mut machine = drp_machine();
    assert_eq!(
        machine.transition(Event::CcChanged(src_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert_eq!(
        machine.transition_initial(snk_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
    );
    assert_eq!(machine.debounce_timer(), Some(DebounceTimer::CcAttach));

    // 6. Booting without `Rd` (`allow_immediate_sink_attach == false`) runs full `tCCDebounce`
    // even when VBUS is already present.
    let mut machine = Machine::new();
    assert_eq!(
        machine.transition_initial(snk_cc1, true, false, NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
    );
    assert_eq!(machine.debounce_timer(), Some(DebounceTimer::CcAttach));
}

/// Verifies that `hold_failed_attach` rolls back failed Sink and Source attaches into
/// `AttachWaitStage::Held` without ever incrementing `attach_count`, `record_attached` increments
/// `attach_count` on success, and `enter_unattached` reports `resample_cc` while clearing stale
/// partner terminations from `cc_status`.
#[fuchsia::test]
fn test_hold_failed_attach_and_unattached_resample() {
    let open = CcStatus::default();
    let ra_cc1 = CcStatus::new(CcPinState::SrcRa, CcPinState::Open);
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);
    let src_cc1_ra = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);

    let mut machine = Machine::new();
    assert_eq!(
        machine.transition_initial(snk_cc1, true, true, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(machine.telemetry.attach_count, 0);
    assert!(machine.hold_failed_attach(PowerRole::Sink));
    assert!(machine.is_partner_held());
    assert_eq!(machine.typec_state(), TypecState::AttachWaitSnk);
    assert_eq!(machine.telemetry.attach_count, 0);
    assert_eq!(machine.telemetry.sink_attach_failure_count, 1);
    assert_eq!(machine.transition(Event::CcChanged(snk_cc1_3a0), NOW), Step::Absorbed);
    assert!(machine.is_partner_held());
    assert_eq!(machine.transition(Event::CcChanged(snk_cc2), NOW), Step::Advanced(None));
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingCc }
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc2, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    machine.record_attached();
    assert_eq!(machine.telemetry.attach_count, 1);

    let mut machine = drp_machine();
    assert_eq!(
        machine.transition(Event::CcChanged(src_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
    );
    assert!(machine.hold_failed_attach(PowerRole::Source));
    assert!(machine.is_partner_held());
    assert_eq!(machine.telemetry.source_attach_failure_count, 1);
    assert_eq!(machine.transition(Event::CcChanged(src_cc1_ra), NOW), Step::Absorbed);
    assert!(machine.is_partner_held());
    assert_eq!(
        machine.transition(Event::CcChanged(open), NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));

    // Lone `SRC.Ra` enters `Unattached` with `resample_cc: false` and preserves `ra_cc1`.
    assert_eq!(
        machine.transition(Event::CcChanged(ra_cc1), NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.cc_status, ra_cc1);

    // Detaching when a partner termination (`src_cc2` on the opposite pin) is already present sets
    // `resample_cc: true` and clears `cc_status` to `Open` until the runner resamples `CC_STATUS`.
    assert_eq!(
        machine.transition(Event::CcChanged(src_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Source)))
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source)))
    );
    assert_eq!(machine.transition(Event::CcChanged(open), NOW), Step::Advanced(None));
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc2, vbus_ready: false }, NOW),
        Step::Advanced(Some(Effect::EnterUnattached {
            detached_from: Some(PowerRole::Source),
            resample_cc: true,
        }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.cc_status, open);
}

/// Verifies that settled non-partner CC samples (`Open` or single-pin `SRC.Ra`), initial sync
/// toggling, and `cancel_debounce` in `Unattached.SRC` keep `TypecState::UnattachedSrc` and its
/// `DRP_RP` toggle seed (R2.5 §4.5.2.2.7.2).
#[fuchsia::test]
fn test_unattached_src_preserves_role_across_settled_non_partner_cc() {
    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let ra_cc1 = CcStatus::new(CcPinState::SrcRa, CcPinState::Open);

    let mut machine = drp_machine();
    assert_eq!(
        machine.transition(Event::CcChanged(snk_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(machine.transition(Event::CcChanged(open), NOW), Step::Advanced(None));
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: open, vbus_ready: false }, NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(machine.unattached_role_control(), RoleControl::DRP_RP);

    for non_partner in [open, ra_cc1] {
        assert_eq!(
            machine.transition(Event::CcChanged(non_partner), NOW),
            Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false
            }))
        );
        assert_eq!(machine.typec_state(), TypecState::UnattachedSrc);
        assert_eq!(machine.unattached_role_control(), RoleControl::DRP_RP);
    }

    assert_eq!(
        machine.transition_initial(CcStatus::LOOKING4CONNECTION, false, true, NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Source));

    machine.cancel_debounce();
    assert_eq!(machine.typec_state(), TypecState::UnattachedSrc);
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Source));
}

/// Verifies that a default `PortType::Sink` machine ignores Source and Source-accessory
/// terminations (R2.5 §4.5.1.4) while still attaching Sink partners.
#[fuchsia::test]
fn test_sink_port_ignores_source_and_source_accessories() {
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
    let src_dbg = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);

    let mut machine = Machine::new();
    assert_eq!(machine.attachable_role(src_cc1), None);
    assert_eq!(machine.attachable_role(ra_ra), None);
    assert_eq!(machine.attachable_role(src_dbg), None);
    assert_eq!(machine.attachable_role(snk_cc1), Some(PowerRole::Sink));

    for cc in [src_cc1, ra_ra, src_dbg] {
        assert_eq!(
            machine.transition(Event::CcChanged(cc), NOW),
            Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false
            }))
        );
        assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
        assert_eq!(machine.typec_state(), TypecState::UnattachedSnk);

        assert_eq!(
            machine.transition_initial(cc, true, true, NOW),
            Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: false
            }))
        );
        assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
        assert_eq!(machine.typec_state(), TypecState::UnattachedSnk);
    }

    assert_eq!(
        machine.transition(Event::CcChanged(snk_cc1), NOW),
        Step::Advanced(Some(Effect::EnterAttachWait(PowerRole::Sink)))
    );
    assert_eq!(machine.transition(Event::CcChanged(src_cc1), NOW), Step::Advanced(None));
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Sink, stage: AttachWaitStage::DebouncingSnkExit }
    );
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: false }, NOW),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: false }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
}

/// Verifies that `hold_source_partner`, `retry_held_source_attach`, `rehold_waiting_source`,
/// `enter_error_recovery`, `exit_error_recovery`, and their Source/vSafe0V phase predicates track
/// hold reasons, debounce cancellation, and `ErrorRecovery` entry/exit.
#[fuchsia::test]
fn test_machine_source_failure_holds_and_error_recovery() {
    let open = CcStatus::default();
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src_dbg = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);

    // 1. Holding a disconnecting `AttachedSrc` partner for `VbusFault` cancels `tSRCDisconnect`,
    // restores the committed `cc_status`, and stays un-retryable.
    let mut machine = drp_machine();
    machine.phase = Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: true };
    machine.cc_status = open;
    assert!(machine.hold_source_partner(HoldReason::VbusFault));
    assert_eq!(machine.telemetry.debounce_cancelled_count, 1);
    assert_eq!(machine.cc_status, src_cc1);
    assert_eq!(machine.hold_reason(), Some(HoldReason::VbusFault));
    assert_eq!(machine.partner_held_reason(), "vbus_fault");
    assert!(!machine.has_faultable_source_session());
    assert!(!machine.needs_vsafe0v_bound());
    assert_eq!(machine.retry_held_source_attach(), None);

    // 2. Holding steady `AttachedSrc` for `SupplyLost` allows `retry_held_source_attach` ->
    // `WaitingForVbus`, `rehold_waiting_source` while still waiting, and rejects disabled or
    // unattachable states.
    let mut machine = drp_machine();
    machine.phase = Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false };
    machine.cc_status = src_cc1;
    assert!(!machine.hold_source_partner(HoldReason::SupplyLost));
    assert_eq!(machine.partner_held_reason(), "supply_lost");
    assert_ne!(machine.typec_state(), TypecState::AttachedSrc);
    assert!(machine.has_faultable_source_session());
    assert!(machine.allows_vsafe0v_disarm());
    assert!(!machine.allows_on_vsafe0v());

    assert_eq!(machine.retry_held_source_attach(), Some(HoldReason::SupplyLost));
    assert_eq!(
        machine.phase,
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::WaitingForVbus }
    );
    assert!(machine.needs_vsafe0v_bound());
    assert!(machine.rehold_waiting_source(HoldReason::SupplyLost));
    assert_eq!(machine.hold_reason(), Some(HoldReason::SupplyLost));
    assert!(!machine.rehold_waiting_source(HoldReason::SupplyLost));

    // Holding a detached Source after a failed `FORCE_OPEN` disable tags `DisableFailed`, which
    // rejects both `retry_held_source_attach` and `has_faultable_source_session`.
    let mut disable_held = drp_machine();
    disable_held.phase =
        Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false };
    disable_held.cc_status = src_cc1;
    disable_held.hold_detached_source();
    assert_eq!(disable_held.hold_reason(), Some(HoldReason::DisableFailed));
    assert_eq!(disable_held.partner_held_reason(), "disable_failed");
    assert!(!disable_held.has_faultable_source_session());
    assert_eq!(disable_held.retry_held_source_attach(), None);

    machine.enter_disabled(DisabledReasonLabel::Requested);
    assert_eq!(machine.retry_held_source_attach(), None);
    machine.exit_disabled();
    machine.cc_status = src_dbg;
    assert_eq!(machine.retry_held_source_attach(), None);

    // 3. `enter_error_recovery` cancels an in-flight debounce and clears `cc_status`;
    // `exit_error_recovery` refuses disabled ports and transitions enabled ports to
    // `Unattached.SNK`.
    let mut machine = drp_machine();
    machine.cc_status = src_cc1;
    machine.phase =
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::DebouncingCc };
    machine.enter_error_recovery();
    assert_eq!(machine.telemetry.debounce_cancelled_count, 1);
    assert_eq!(machine.cc_status, open);
    assert_eq!(machine.typec_state(), TypecState::ErrorRecovery);
    assert_eq!(machine.session_role(), None);
    assert!(machine.allows_vsafe0v_disarm());
    assert!(!machine.allows_on_vsafe0v());

    machine.enter_disabled(DisabledReasonLabel::Requested);
    assert!(!machine.exit_error_recovery());
    assert_eq!(machine.phase, Phase::ErrorRecovery);
    machine.exit_disabled();
    assert!(machine.exit_error_recovery());
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));

    // Holding a Sink partner after repeated discharge timeouts tags `DischargeTimeout`, which
    // rejects `retry_held_source_attach`, `has_faultable_source_session`, and active timers.
    let mut dt_held = drp_machine();
    dt_held.cc_status = src_cc1;
    dt_held.phase =
        Phase::AttachWait { role: PowerRole::Source, stage: AttachWaitStage::WaitingForVbus };
    assert!(!dt_held.hold_source_partner(HoldReason::DischargeTimeout));
    assert_eq!(dt_held.hold_reason(), Some(HoldReason::DischargeTimeout));
    assert_eq!(dt_held.partner_held_reason(), "discharge_timeout");
    assert!(!dt_held.has_faultable_source_session());
    assert_eq!(dt_held.retry_held_source_attach(), None);
    assert_eq!(dt_held.debounce_timer(), None);
    assert!(dt_held.has_attachable_source_cc());

    // 4. `Held(VbusFault)` transitions into `Held(UnsupportedAccessory)` on `SRC.Ra/SRC.Ra`
    // rather than absorbing `SRC.Ra/SRC.Ra` under `VbusFault`, and `Held(SupplyLost)` advertises
    // `DebounceTimer::BulkDischarge` with `uncommitted_debounce_direction() == None`.
    let src_ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
    let mut machine = drp_machine();
    machine.cc_status = src_cc1;
    machine.phase = Phase::AttachWait {
        role: PowerRole::Source,
        stage: AttachWaitStage::Held(HoldReason::VbusFault),
    };
    let step = machine.transition(Event::CcChanged(src_ra_ra), NOW);
    assert_eq!(step, Step::Advanced(None));
    assert_eq!(machine.cc_status, src_ra_ra);
    assert_eq!(machine.hold_reason(), Some(HoldReason::UnsupportedAccessory));

    let mut machine = drp_machine();
    machine.cc_status = src_cc1;
    machine.phase = Phase::AttachWait {
        role: PowerRole::Source,
        stage: AttachWaitStage::Held(HoldReason::SupplyLost),
    };
    assert_eq!(machine.debounce_timer(), Some(DebounceTimer::BulkDischarge));
    assert_eq!(machine.uncommitted_debounce_direction(), None);
}

/// Verifies that `Machine::transition` keeps `TryWait.SRC` ticking before `tDRPTry` and while
/// `SRC.Rd` is on one pin, parks it without a debounce on `SRC.Rd/SRC.Rd`, and leaves for
/// `Unattached.SNK` when neither pin has `SRC.Rd` (`Open` or `SRC.Ra/SRC.Ra`, R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_try_wait_src_timeout_checks_has_rd() {
    const EXPIRE_AT: zx::BootInstant = zx::BootInstant::from_nanos(100_000_000);
    const BEFORE_DEADLINE: zx::BootInstant = zx::BootInstant::from_nanos(99_999_999);
    const TICKING: Phase = Phase::TryWaitSrc {
        stage: TryWaitSrcStage::Debouncing { rd_seen: false },
        deadline: EXPIRE_AT,
    };
    const PARKED: Phase = Phase::TryWaitSrc { stage: TryWaitSrcStage::Parked, deadline: EXPIRE_AT };
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let rd_rd = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
    let ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);

    let mut machine = drp_machine();
    machine.cc_status = rd_rd;
    machine.set_phase(TICKING);
    assert_eq!(
        machine
            .transition(Event::DebounceExpired { cc: rd_rd, vbus_ready: false }, BEFORE_DEADLINE),
        Step::Advanced(None)
    );
    assert_eq!(machine.phase, TICKING);
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: src_cc1, vbus_ready: false }, EXPIRE_AT),
        Step::Advanced(None)
    );
    assert_eq!(
        machine.phase,
        Phase::TryWaitSrc {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            deadline: EXPIRE_AT
        }
    );
    assert!(machine.has_faultable_source_session());

    assert_eq!(machine.transition(Event::CcChanged(rd_rd), EXPIRE_AT), Step::Advanced(None));
    assert_eq!(machine.phase, PARKED);
    assert!(!machine.has_faultable_source_session());
    assert_eq!(machine.uncommitted_debounce_direction(), None);
    assert_eq!(machine.transition(Event::CcChanged(rd_rd), EXPIRE_AT), Step::Absorbed);

    machine.set_phase(TICKING);
    machine.cc_status = ra_ra;
    assert_eq!(
        machine.transition(Event::CcChanged(ra_ra), EXPIRE_AT),
        Step::Advanced(Some(Effect::EnterUnattached { detached_from: None, resample_cc: true }))
    );
    assert_eq!(machine.phase, Phase::Unattached(PowerRole::Sink));
    assert_eq!(machine.try_deadline(), None);
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: ra_ra, vbus_ready: false }, EXPIRE_AT),
        Step::Absorbed
    );
}

/// Verifies that a parked `TryWait.SRC` ignores timer and VBUS events and an unchanged
/// `SRC.Rd/SRC.Rd`, restarts `try_wait_src_debounce` once `SRC.Rd` is on one pin, and leaves for
/// `Unattached.SNK` once neither pin has `SRC.Rd` (R2.5 §4.5.2.2.13.2).
#[fuchsia::test]
fn test_parked_try_wait_src_exits_only_on_cc_change() {
    const EXPIRE_AT: zx::BootInstant = zx::BootInstant::from_nanos(100_000_000);
    const PARKED: Phase = Phase::TryWaitSrc { stage: TryWaitSrcStage::Parked, deadline: EXPIRE_AT };
    let open = CcStatus::default();
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let rd_rd = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRd);
    let ra_ra = CcStatus::new(CcPinState::SrcRa, CcPinState::SrcRa);
    let cases = [
        (Event::CcChanged(rd_rd), PARKED, Step::Absorbed, rd_rd),
        (Event::DebounceExpired { cc: src_cc1, vbus_ready: true }, PARKED, Step::Absorbed, rd_rd),
        (Event::VbusChanged { cc: src_cc1, vbus_ready: false }, PARKED, Step::Absorbed, rd_rd),
        (
            Event::CcChanged(src_cc1),
            Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: EXPIRE_AT,
            },
            Step::Advanced(None),
            src_cc1,
        ),
        (
            Event::CcChanged(ra_ra),
            Phase::Unattached(PowerRole::Sink),
            Step::Advanced(Some(Effect::EnterUnattached {
                detached_from: None,
                resample_cc: true,
            })),
            open,
        ),
    ];

    for (idx, (event, next, step, expected_cc)) in cases.into_iter().enumerate() {
        let mut machine = drp_machine();
        machine.cc_status = rd_rd;
        machine.set_phase(PARKED);
        assert_eq!(machine.transition(event, NOW), step, "parked case {idx} step mismatch");
        assert_eq!(machine.phase, next, "parked case {idx} phase mismatch");
        assert_eq!(machine.cc_status, expected_cc, "parked case {idx} cc_status mismatch");
    }
}

/// Verifies that `Try.SNK` transition table behavior (including `ignores_event` absorption of
/// non-applicable events keeping `prev_cc`, `SNK.Rp` pin/presence changes restarting
/// `tTryCCDebounce`, lowest-`Rp` base preservation across `Try.SNK` for `tRpValueChange`, and
/// preservation of `vbus_wait_deadline` across flaps) matches USB Type-C
/// R2.5 §4.5.2.2.12.2.
#[fuchsia::test]
fn test_try_snk_transition_table_arms() {
    const VBUS_WAIT_DEADLINE: zx::BootInstant = TRY_DEADLINE;
    let rd_cc1 = RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(Orientation::Normal));
    let rd_cc2 = RoleControl::STATIC_RD.resolved(PowerRole::Sink, Some(Orientation::Reverse));
    let open = CcStatus::default();
    let snk_cc1 = CcStatus::new(CcPinState::SnkDefault, CcPinState::Open);
    let snk_cc1_3a0 = CcStatus::new(CcPinState::SnkPower3_0, CcPinState::Open);
    let snk_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SnkDefault);

    struct Case {
        vbus_wait_deadline: Option<zx::BootInstant>,
        stage: TrySnkStage,
        prev_cc: CcStatus,
        event: Event,
        now: zx::BootInstant,
        next: Phase,
        step: Step,
        expected_cc: CcStatus,
    }

    let try_snk = |vbus_wait_deadline, stage| Phase::TrySnk {
        probed_pin: Orientation::Normal,
        vbus_wait_deadline,
        stage,
    };

    let cases = [
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingDrpTry,
            prev_cc: open,
            event: Event::CcChanged(snk_cc1),
            now: NOW,
            next: try_snk(None, TrySnkStage::WaitingDrpTry),
            step: Step::Absorbed,
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingDrpTry,
            prev_cc: open,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: true },
            now: NOW,
            next: try_snk(None, TrySnkStage::Debouncing { rp: true }),
            step: Step::Advanced(None),
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: true },
            prev_cc: snk_cc1,
            event: Event::CcChanged(snk_cc1_3a0),
            now: NOW,
            next: try_snk(None, TrySnkStage::Debouncing { rp: true }),
            step: Step::Absorbed,
            expected_cc: snk_cc1_3a0,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: true },
            prev_cc: snk_cc1,
            event: Event::VbusChanged { cc: open, vbus_ready: false },
            now: NOW,
            next: try_snk(None, TrySnkStage::Debouncing { rp: true }),
            step: Step::Absorbed,
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: true },
            prev_cc: snk_cc1,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: true },
            now: NOW,
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink))),
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: true },
            prev_cc: snk_cc1,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: false },
            now: NOW,
            next: try_snk(None, TrySnkStage::WaitingForVbus),
            step: Step::Advanced(None),
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: false },
            prev_cc: open,
            event: Event::DebounceExpired { cc: open, vbus_ready: false },
            now: NOW,
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(Some(Effect::EnterTryWaitSrc)),
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: false },
            prev_cc: open,
            event: Event::DebounceExpired { cc: open, vbus_ready: true },
            now: NOW,
            next: try_snk(Some(VBUS_WAIT_DEADLINE), TrySnkStage::PollingVbusWait),
            step: Step::Advanced(Some(Effect::ProbeTrySnkSinglePinRd(rd_cc1))),
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::PollingVbusWait,
            prev_cc: open,
            event: Event::DebounceExpired { cc: open, vbus_ready: true },
            now: NOW,
            next: try_snk(Some(VBUS_WAIT_DEADLINE), TrySnkStage::PollingVbusWait),
            step: Step::Advanced(None),
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::PollingVbusWait,
            prev_cc: open,
            event: Event::DebounceExpired { cc: open, vbus_ready: true },
            now: VBUS_WAIT_DEADLINE,
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline: VBUS_WAIT_DEADLINE + DEFAULT_T_DRP_TRY,
            },
            step: Step::Advanced(Some(Effect::EnterTryWaitSrc)),
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::PollingVbusWait,
            prev_cc: open,
            event: Event::DebounceExpired { cc: snk_cc1, vbus_ready: true },
            now: NOW,
            next: try_snk(Some(VBUS_WAIT_DEADLINE), TrySnkStage::Debouncing { rp: true }),
            step: Step::Advanced(None),
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::Debouncing { rp: true },
            prev_cc: snk_cc1,
            event: Event::CcChanged(snk_cc2),
            now: NOW,
            next: try_snk(Some(VBUS_WAIT_DEADLINE), TrySnkStage::Debouncing { rp: true }),
            step: Step::Advanced(None),
            expected_cc: snk_cc2,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::CcChanged(snk_cc1_3a0),
            now: NOW,
            next: try_snk(None, TrySnkStage::WaitingForVbus),
            step: Step::Absorbed,
            expected_cc: snk_cc1_3a0,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::DebounceExpired { cc: open, vbus_ready: false },
            now: NOW,
            next: try_snk(None, TrySnkStage::WaitingForVbus),
            step: Step::Absorbed,
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::VbusChanged { cc: snk_cc1, vbus_ready: true },
            now: NOW,
            next: Phase::AttachedSnk {
                cc_status: snk_cc1,
                rp: RpValue::Default,
                stage: SinkStage::Steady,
            },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink))),
            expected_cc: snk_cc1,
        },
        Case {
            vbus_wait_deadline: Some(VBUS_WAIT_DEADLINE),
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::VbusChanged { cc: open, vbus_ready: true },
            now: NOW,
            next: try_snk(Some(VBUS_WAIT_DEADLINE), TrySnkStage::Debouncing { rp: false }),
            step: Step::Advanced(None),
            expected_cc: open,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::VbusChanged { cc: snk_cc2, vbus_ready: true },
            now: NOW,
            next: try_snk(None, TrySnkStage::Debouncing { rp: true }),
            step: Step::Advanced(None),
            expected_cc: snk_cc2,
        },
        Case {
            vbus_wait_deadline: None,
            stage: TrySnkStage::WaitingForVbus,
            prev_cc: snk_cc1,
            event: Event::CcChanged(open),
            now: NOW,
            next: try_snk(None, TrySnkStage::Debouncing { rp: false }),
            step: Step::Advanced(None),
            expected_cc: open,
        },
    ];

    for (idx, case) in cases.iter().enumerate() {
        let mut machine = drp_machine();
        machine.cc_status = case.prev_cc;
        machine.set_phase(try_snk(case.vbus_wait_deadline, case.stage));
        let step = machine.transition(case.event, case.now);
        assert_eq!(step, case.step, "Try.SNK case {idx} step mismatch");
        assert_eq!(machine.phase, case.next, "Try.SNK case {idx} phase mismatch");
        assert_eq!(machine.cc_status, case.expected_cc, "Try.SNK case {idx} cc_status mismatch");
    }

    // Verify single-pin `Rd` probe role selection emits once per live-VBUS wait in `Try.SNK` for
    // both orientations and stops at `vbus_wait_deadline`.
    for (pin, expected_rc) in [(Orientation::Normal, rd_cc1), (Orientation::Reverse, rd_cc2)] {
        let mut machine = drp_machine();
        machine.cc_status = open;
        machine.set_phase(Phase::TrySnk {
            probed_pin: pin,
            vbus_wait_deadline: None,
            stage: TrySnkStage::Debouncing { rp: false },
        });
        assert_eq!(machine.try_snk_single_pin_role(), Some(expected_rc));
        assert!(machine.can_extend_try_snk_vbus_wait(open, NOW));
        assert_eq!(
            machine.transition(Event::DebounceExpired { cc: open, vbus_ready: true }, NOW),
            Step::Advanced(Some(Effect::ProbeTrySnkSinglePinRd(expected_rc)))
        );
        assert_eq!(
            machine.transition(
                Event::DebounceExpired { cc: open, vbus_ready: true },
                NOW + zx::BootDuration::from_millis(15),
            ),
            Step::Advanced(None)
        );
        assert!(!machine.can_extend_try_snk_vbus_wait(open, TRY_DEADLINE));
        assert_eq!(
            machine
                .transition(Event::DebounceExpired { cc: open, vbus_ready: false }, TRY_DEADLINE,),
            Step::Advanced(Some(Effect::EnterTryWaitSrc))
        );
    }

    // Verify lowest-Rp tracking across WaitingDrpTry -> Debouncing -> WaitingForVbus -> AttachedSnk.
    let mut machine = drp_machine();
    machine.cc_status = open;
    machine.set_phase(try_snk(None, TrySnkStage::WaitingDrpTry));
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc1, vbus_ready: false }, NOW),
        Step::Advanced(None)
    );
    assert_eq!(machine.transition(Event::CcChanged(snk_cc1_3a0), NOW), Step::Absorbed);
    assert_eq!(
        machine.transition(Event::DebounceExpired { cc: snk_cc1_3a0, vbus_ready: false }, NOW),
        Step::Advanced(None)
    );
    assert_eq!(
        machine.transition(Event::VbusChanged { cc: snk_cc1_3a0, vbus_ready: true }, NOW),
        Step::Advanced(Some(Effect::EnterAttached(PowerRole::Sink)))
    );
    assert_eq!(
        machine.phase,
        Phase::AttachedSnk {
            cc_status: snk_cc1,
            rp: RpValue::Default,
            stage: SinkStage::DebouncingRpRise { candidate: snk_cc1_3a0 },
        }
    );
}

/// Verifies that `TryWait.SRC` transition table behavior in `Debouncing` and `WaitingForVbus`
/// (including unchanged `SRC.Rd` alerts, `VbusChanged` qualification from `WaitingForVbus`,
/// `DebounceExpired` qualification, and `ignores_event` absorption of non-applicable events)
/// matches USB Type-C R2.5 §4.5.2.2.13.2.
#[fuchsia::test]
fn test_try_wait_src_transition_table_arms() {
    let open = CcStatus::default();
    let src_cc1 = CcStatus::new(CcPinState::SrcRd, CcPinState::Open);
    let src_cc1_ra = CcStatus::new(CcPinState::SrcRd, CcPinState::SrcRa);
    let src_cc2 = CcStatus::new(CcPinState::Open, CcPinState::SrcRd);

    struct Case {
        stage: TryWaitSrcStage,
        prev_cc: CcStatus,
        event: Event,
        next: Phase,
        step: Step,
        expected_cc: CcStatus,
    }

    let cases = [
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::CcChanged(src_cc1_ra),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Absorbed,
            expected_cc: src_cc1_ra,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: false },
            prev_cc: open,
            event: Event::CcChanged(src_cc1),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::CcChanged(src_cc2),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: src_cc2,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::CcChanged(open),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: open,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: false },
            prev_cc: open,
            event: Event::DebounceExpired { cc: src_cc1, vbus_ready: true },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::DebounceExpired { cc: src_cc1, vbus_ready: false },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::WaitingForVbus,
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::DebounceExpired { cc: src_cc1, vbus_ready: true },
            next: Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source))),
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::Debouncing { rd_seen: true },
            prev_cc: src_cc1,
            event: Event::VbusChanged { cc: open, vbus_ready: false },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Absorbed,
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::CcChanged(src_cc1_ra),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::WaitingForVbus,
                deadline: TRY_DEADLINE,
            },
            step: Step::Absorbed,
            expected_cc: src_cc1_ra,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::DebounceExpired { cc: open, vbus_ready: false },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::WaitingForVbus,
                deadline: TRY_DEADLINE,
            },
            step: Step::Absorbed,
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::VbusChanged { cc: src_cc1, vbus_ready: true },
            next: Phase::AttachedSrc { cc_status: src_cc1, vconn: false, disconnecting: false },
            step: Step::Advanced(Some(Effect::EnterAttached(PowerRole::Source))),
            expected_cc: src_cc1,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::VbusChanged { cc: open, vbus_ready: true },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: open,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::VbusChanged { cc: src_cc2, vbus_ready: true },
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: true },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: src_cc2,
        },
        Case {
            stage: TryWaitSrcStage::WaitingForVbus,
            prev_cc: src_cc1,
            event: Event::CcChanged(open),
            next: Phase::TryWaitSrc {
                stage: TryWaitSrcStage::Debouncing { rd_seen: false },
                deadline: TRY_DEADLINE,
            },
            step: Step::Advanced(None),
            expected_cc: open,
        },
    ];

    for (idx, case) in cases.iter().enumerate() {
        let mut machine = drp_machine();
        machine.cc_status = case.prev_cc;
        machine.set_phase(Phase::TryWaitSrc { stage: case.stage, deadline: TRY_DEADLINE });
        let step = machine.transition(case.event, NOW);
        assert_eq!(step, case.step, "TryWait.SRC case {idx} step mismatch");
        assert_eq!(machine.phase, case.next, "TryWait.SRC case {idx} phase mismatch");
        assert_eq!(
            machine.cc_status, case.expected_cc,
            "TryWait.SRC case {idx} cc_status mismatch"
        );
    }
}

/// Verifies that every `HoldReason` maps to its Inspect label string and `"none"` when unheld.
#[fuchsia::test]
fn test_hold_reason_inspect_labels() {
    let mut machine = drp_machine();
    assert_eq!(machine.hold_reason(), None);
    assert_eq!(machine.partner_held_reason(), "none");

    for (reason, label) in [
        (HoldReason::UnsupportedAccessory, "unsupported_accessory"),
        (HoldReason::AttachFailed, "attach_failed"),
        (HoldReason::DisableFailed, "disable_failed"),
        (HoldReason::VbusFault, "vbus_fault"),
        (HoldReason::SupplyLost, "supply_lost"),
        (HoldReason::DischargeTimeout, "discharge_timeout"),
    ] {
        machine.set_phase(Phase::AttachWait {
            role: PowerRole::Source,
            stage: AttachWaitStage::Held(reason),
        });
        assert_eq!(machine.hold_reason(), Some(reason));
        assert_eq!(machine.partner_held_reason(), label);
    }
}
