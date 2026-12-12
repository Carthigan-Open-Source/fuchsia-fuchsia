// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fake VBUS voltage model and CC termination masking for [`super::FakeTcpc`].

use crate::tests::*;

/// Physical VBUS voltage band modeled by [`super::FakeTcpc`].
///
/// TCPCI Rev 2.0 Ver 1.3 Table 4-25 defines `vSafe0V` below `0.8 V` and Table 4-23 defines
/// `VbusPresent` above `4.0 V` on rise (clearing below `3.5 V` on fall), so `is_vbus_safe0v`
/// and `is_vbus_present` are mutually exclusive and both read `false` across the `0.8 V..3.5 V`
/// transition band (`Gap`, and up to `4.0 V` while rising).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tests) enum VbusLevel {
    Safe0V,
    Gap,
    Present,
}

pub(in crate::tests) struct FakeVbus {
    pub(in crate::tests) residual_gap: bool,
    pub(in crate::tests) partner_drives_vbus: bool,
    pub(in crate::tests) local_sourced: bool,
    pub(in crate::tests) lingering_local_vbus: bool,
    pub(in crate::tests) override_level: Option<VbusLevel>,
}

impl FakeVbus {
    pub(super) const fn new() -> Self {
        Self {
            residual_gap: false,
            partner_drives_vbus: true,
            local_sourced: false,
            lingering_local_vbus: false,
            override_level: None,
        }
    }

    pub(super) fn level(&self, partner_has_rp: bool) -> VbusLevel {
        if let Some(level) = self.override_level {
            return level;
        }
        if self.local_sourced
            || self.lingering_local_vbus
            || (partner_has_rp && self.partner_drives_vbus)
        {
            VbusLevel::Present
        } else if self.residual_gap {
            VbusLevel::Gap
        } else {
            VbusLevel::Safe0V
        }
    }
}

/// Hardware behavior mode for controllable VBUS power-path blocks (`discharge` and `sink`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tests) enum PowerRailMode {
    #[default]
    Normal,
    Unsupported,
    StuckEnabled,
}

pub(super) const fn has_partner_rp(cc: CcStatus) -> bool {
    cc.cc1.is_sink_rp() || cc.cc2.is_sink_rp()
}

/// Masks raw partner terminations by the port's presented `ROLE_CONTROL` (TCPCI Rev 2.0 Ver 1.3
/// §4.4.6.1 Table 4-22).
const fn mask_pin(term: CcTermination, pin: CcPinState) -> CcPinState {
    match (term, pin) {
        (
            CcTermination::Rd,
            CcPinState::SnkDefault | CcPinState::SnkPower1_5 | CcPinState::SnkPower3_0,
        ) => pin,
        (CcTermination::Rp, CcPinState::SrcRd | CcPinState::SrcRa) => pin,
        _ => CcPinState::Open,
    }
}

/// Masks raw `cc` against the port's presented `ROLE_CONTROL`, passing raw samples unmasked while
/// autonomous DRP toggling or `Looking4Connection` is active.
pub(super) const fn mask_cc_by_role(cc: CcStatus, role: RoleControl, toggling: bool) -> CcStatus {
    if cc.looking4connection || (role.drp && toggling) {
        cc
    } else {
        CcStatus::new(mask_pin(role.cc1, cc.cc1), mask_pin(role.cc2, cc.cc2))
    }
}
