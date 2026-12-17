// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Configurable lid-switch-based touch input gating.
//!
//! Devices with a lid switch (`ConsumerControlButton::Lid`) may have one
//! or more touchscreens whose input should be ignored while the lid is closed or while the lid is
//! open. Even when userspace disables an inactive display, a touchscreen's input configuration may
//! continue forwarding events to it. [`LidTouchGate`] drops touch input from configured devices
//! according to the current lid state reported by consumer-control button devices:
//! * Devices in `disable_when_closed`: touches are dropped while [`LidState::Closed`].
//! * Devices in `disable_when_open`: touches are dropped while [`LidState::Open`].
//!
//! Touchscreens are matched by the `product_name` reported in their input descriptor. Unmatched
//! devices, and all devices while the lid state is [`LidState::Unknown`], pass through unchanged.
//! Dropped direct-input reports are replaced by empty contact reports so active contacts are
//! cleanly lifted rather than left stuck.
//!
//! Touches are delivered either by direct input (when Starnix owns input) or by the input relay
//! (through the UI pipeline). Both paths share a single [`SharedLidState`] owned by
//! `DirectInputManager`, whose readers continue observing switch devices while direct input is
//! paused.

use fidl_fuchsia_input_report as fir;
use starnix_logging::log_info;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

/// Module argument listing comma-separated touchscreen product names to disable while the lid is
/// closed.
const ARG_DISABLE_WHEN_CLOSED: &str = "touch_disable_lid_closed";

/// Module argument listing comma-separated touchscreen product names to disable while the lid is
/// open.
const ARG_DISABLE_WHEN_OPEN: &str = "touch_disable_lid_open";

/// Error returned when parsing lid touch gate module arguments fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LidTouchGateArgError(String);

impl std::fmt::Display for LidTouchGateArgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LidTouchGateArgError {}

/// Configuration describing which touchscreens are gated in each lid state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LidTouchGateConfig {
    /// Product names of touchscreens whose touches are dropped while the lid is closed.
    pub disable_when_closed: Vec<String>,
    /// Product names of touchscreens whose touches are dropped while the lid is open.
    pub disable_when_open: Vec<String>,
}

impl LidTouchGateConfig {
    /// Returns `true` if no touchscreens are configured for lid-based gating.
    pub fn is_empty(&self) -> bool {
        self.disable_when_closed.is_empty() && self.disable_when_open.is_empty()
    }

    fn policy_for(&self, product_name: Option<&str>) -> LidGatePolicy {
        let Some(name) = product_name else {
            return LidGatePolicy::None;
        };
        if self.disable_when_closed.iter().any(|entry| entry == name) {
            LidGatePolicy::DisableWhenClosed
        } else if self.disable_when_open.iter().any(|entry| entry == name) {
            LidGatePolicy::DisableWhenOpen
        } else {
            LidGatePolicy::None
        }
    }
}

fn parse_device_name_list(
    arg_name: &str,
    value: &str,
) -> Result<Vec<String>, LidTouchGateArgError> {
    if value.is_empty() {
        return Err(LidTouchGateArgError(format!("empty device list for {arg_name:?}: {value:?}")));
    }
    let names: Vec<String> = value.split(',').map(str::to_owned).collect();
    if let Some(name) =
        names.iter().find(|name| name.is_empty() || name.contains(|c: char| c.is_whitespace()))
    {
        return Err(LidTouchGateArgError(format!(
            "invalid device name {name:?} in {arg_name}={value}"
        )));
    }
    Ok(names)
}

/// Extracts lid touch gate arguments (`touch_disable_lid_closed=...` and
/// `touch_disable_lid_open=...`) from `args`, returning the parsed [`LidTouchGateConfig`] along
/// with all remaining arguments in their original order.
pub fn parse_lid_touch_gate_args<'a>(
    args: &[&'a str],
) -> Result<(LidTouchGateConfig, Vec<&'a str>), LidTouchGateArgError> {
    let mut disable_when_closed: Option<Vec<String>> = None;
    let mut disable_when_open: Option<Vec<String>> = None;
    let mut remaining = Vec::with_capacity(args.len());

    for &arg in args {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg, None),
        };
        match (name, value) {
            (ARG_DISABLE_WHEN_CLOSED, Some(value)) => {
                if disable_when_closed.is_some() {
                    return Err(LidTouchGateArgError(format!(
                        "duplicate argument {ARG_DISABLE_WHEN_CLOSED:?}"
                    )));
                }
                disable_when_closed = Some(parse_device_name_list(ARG_DISABLE_WHEN_CLOSED, value)?);
            }
            (ARG_DISABLE_WHEN_OPEN, Some(value)) => {
                if disable_when_open.is_some() {
                    return Err(LidTouchGateArgError(format!(
                        "duplicate argument {ARG_DISABLE_WHEN_OPEN:?}"
                    )));
                }
                disable_when_open = Some(parse_device_name_list(ARG_DISABLE_WHEN_OPEN, value)?);
            }
            (ARG_DISABLE_WHEN_CLOSED | ARG_DISABLE_WHEN_OPEN, None) => {
                return Err(LidTouchGateArgError(format!("missing value for argument {name:?}")));
            }
            _ => remaining.push(arg),
        }
    }

    let config = LidTouchGateConfig {
        disable_when_closed: disable_when_closed.unwrap_or_default(),
        disable_when_open: disable_when_open.unwrap_or_default(),
    };
    if let Some(conflict) = config
        .disable_when_closed
        .iter()
        .find(|name| config.disable_when_open.iter().any(|other| other == *name))
    {
        return Err(LidTouchGateArgError(format!(
            "device {conflict:?} cannot be in both {ARG_DISABLE_WHEN_CLOSED} and {ARG_DISABLE_WHEN_OPEN}"
        )));
    }
    Ok((config, remaining))
}

/// The lid state, shared by all devices managed by a `DirectInputManager`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum LidState {
    /// No device has reported the lid switch state yet.
    Unknown = 0,
    /// The lid is open.
    Open = 1,
    /// The lid is closed.
    Closed = 2,
}

impl LidState {
    fn from_u8(value: u8) -> Self {
        match value {
            1 => LidState::Open,
            2 => LidState::Closed,
            _ => LidState::Unknown,
        }
    }
}

/// The lid state shared by devices of a `DirectInputManager`, initially [`LidState::Unknown`].
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedLidState(Arc<AtomicU8>);

impl SharedLidState {
    pub(crate) fn get(&self) -> LidState {
        LidState::from_u8(self.0.load(Ordering::SeqCst))
    }

    /// Sets the state, returning the previous value.
    fn set(&self, state: LidState) -> LidState {
        LidState::from_u8(self.0.swap(state as u8, Ordering::SeqCst))
    }
}

/// When a touchscreen's input should be dropped based on lid state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LidGatePolicy {
    /// Never gated.
    None,
    /// Touches are dropped while the lid is closed.
    DisableWhenClosed,
    /// Touches are dropped while the lid is open.
    DisableWhenOpen,
}

/// Lid-based touch gating for a single input device.
#[derive(Clone, Debug)]
pub(crate) struct LidTouchGate {
    policy: LidGatePolicy,
    /// Whether the device reports the lid switch.
    reports_lid: bool,
    lid: SharedLidState,
}

impl LidTouchGate {
    /// Creates a gate for a direct-input device described by `descriptor`, sharing `lid` with
    /// sibling devices and applying `config`.
    pub(crate) fn new(
        descriptor: &fir::DeviceDescriptor,
        lid: SharedLidState,
        config: &LidTouchGateConfig,
    ) -> Self {
        let policy = if descriptor.touch.is_none() {
            LidGatePolicy::None
        } else {
            config.policy_for(
                descriptor.device_information.as_ref().and_then(|i| i.product_name.as_deref()),
            )
        };
        let reports_lid = descriptor
            .consumer_control
            .as_ref()
            .and_then(|cc| cc.input.as_ref())
            .and_then(|input| input.buttons.as_ref())
            .is_some_and(|buttons| buttons.contains(&fir::ConsumerControlButton::Lid));
        if policy != LidGatePolicy::None {
            log_info!("Lid touch gate: {:?} touchscreen", policy);
        }
        Self { policy, reports_lid, lid }
    }

    /// Creates a gate for a touchscreen on the input relay (UI pipeline) path, identified by
    /// `product_name`. The relay does not observe switches directly; `lid` is updated by
    /// direct-input devices that report the lid switch.
    pub(crate) fn for_relay_touchscreen(
        product_name: Option<&str>,
        lid: SharedLidState,
        config: &LidTouchGateConfig,
    ) -> Self {
        let policy = config.policy_for(product_name);
        if policy != LidGatePolicy::None {
            log_info!("Lid touch gate: {:?} relay touchscreen", policy);
        }
        Self { policy, reports_lid: false, lid }
    }

    /// Returns whether this gate applies a lid policy to the touchscreen.
    pub(crate) fn is_gated_touchscreen(&self) -> bool {
        self.policy != LidGatePolicy::None
    }

    /// Updates the shared lid state from `report` if this device reports the lid switch.
    pub(crate) fn observe(&self, report: &fir::InputReport) {
        if !self.reports_lid {
            return;
        }
        let Some(pressed_buttons) =
            report.consumer_control.as_ref().and_then(|cc| cc.pressed_buttons.as_ref())
        else {
            return;
        };
        // The lid switch button is pressed while the lid is closed.
        let state = if pressed_buttons.contains(&fir::ConsumerControlButton::Lid) {
            LidState::Closed
        } else {
            LidState::Open
        };
        let previous = self.lid.set(state);
        if previous != state {
            log_info!("Lid touch gate: lid state {:?} (was {:?})", state, previous);
        }
    }

    /// Returns whether this device's touches should be dropped in the current lid state.
    pub(crate) fn drops_touches(&self) -> bool {
        match (self.policy, self.lid.get()) {
            (LidGatePolicy::DisableWhenClosed, LidState::Closed) => true,
            (LidGatePolicy::DisableWhenOpen, LidState::Open) => true,
            _ => false,
        }
    }

    /// Returns a replacement report with empty contacts and touch buttons if `report`'s touches
    /// should be dropped, lifting any active contacts. Returns `None` if `report` should be
    /// delivered unmodified.
    pub(crate) fn gate(&self, report: &fir::InputReport) -> Option<fir::InputReport> {
        if report.touch.is_none() || !self.drops_touches() {
            return None;
        }
        Some(fir::InputReport {
            touch: Some(fir::TouchInputReport {
                contacts: Some(vec![]),
                pressed_buttons: Some(vec![]),
                ..Default::default()
            }),
            event_time: report.event_time,
            trace_id: report.trace_id,
            report_id: report.report_id,
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY_PRODUCT_NAME: &str = "PrimaryTouch";
    const SECONDARY_PRODUCT_NAME: &str = "SecondaryTouch";

    fn test_config() -> LidTouchGateConfig {
        LidTouchGateConfig {
            disable_when_closed: vec![PRIMARY_PRODUCT_NAME.to_string()],
            disable_when_open: vec![SECONDARY_PRODUCT_NAME.to_string()],
        }
    }

    fn touch_descriptor(product_name: &str) -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            device_information: Some(fir::DeviceInformation {
                product_name: Some(product_name.to_string()),
                ..Default::default()
            }),
            touch: Some(fir::TouchDescriptor::default()),
            ..Default::default()
        }
    }

    fn buttons_descriptor(buttons: Vec<fir::ConsumerControlButton>) -> fir::DeviceDescriptor {
        fir::DeviceDescriptor {
            consumer_control: Some(fir::ConsumerControlDescriptor {
                input: Some(fir::ConsumerControlInputDescriptor {
                    buttons: Some(buttons),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn buttons_report(pressed: Vec<fir::ConsumerControlButton>) -> fir::InputReport {
        fir::InputReport {
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(pressed),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn touch_report() -> fir::InputReport {
        fir::InputReport {
            event_time: Some(1000),
            touch: Some(fir::TouchInputReport {
                contacts: Some(vec![fir::ContactInputReport {
                    contact_id: Some(1),
                    position_x: Some(500),
                    position_y: Some(1000),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[::fuchsia::test]
    fn test_parse_lid_touch_gate_args() {
        let (config, remaining) = parse_lid_touch_gate_args(&[]).unwrap();
        assert!(config.is_empty());
        assert!(remaining.is_empty());

        let (config, remaining) = parse_lid_touch_gate_args(&[
            "aspect_ratio=9:16",
            "touch_disable_lid_closed=PrimaryTouch,AuxTouch",
            "touch_disable_lid_open=SecondaryTouch",
            "panels=panel-a,panel-b",
        ])
        .unwrap();
        assert_eq!(
            config,
            LidTouchGateConfig {
                disable_when_closed: vec!["PrimaryTouch".to_string(), "AuxTouch".to_string()],
                disable_when_open: vec!["SecondaryTouch".to_string()],
            }
        );
        assert_eq!(remaining, vec!["aspect_ratio=9:16", "panels=panel-a,panel-b"]);

        for invalid in [
            vec!["touch_disable_lid_closed"],
            vec!["touch_disable_lid_open"],
            vec!["touch_disable_lid_closed="],
            vec!["touch_disable_lid_open="],
            vec!["touch_disable_lid_closed=PrimaryTouch,"],
            vec!["touch_disable_lid_closed=PrimaryTouch,,AuxTouch"],
            vec!["touch_disable_lid_open=Bad Name"],
            vec!["touch_disable_lid_closed=A", "touch_disable_lid_closed=B"],
            vec!["touch_disable_lid_open=A", "touch_disable_lid_open=B"],
            vec!["touch_disable_lid_closed=Shared", "touch_disable_lid_open=Shared"],
        ] {
            assert!(parse_lid_touch_gate_args(&invalid).is_err(), "{invalid:?} should be rejected");
        }
    }

    #[::fuchsia::test]
    fn test_unknown_lid_passes_everything() {
        let lid = SharedLidState::default();
        let config = test_config();
        let primary =
            LidTouchGate::new(&touch_descriptor(PRIMARY_PRODUCT_NAME), lid.clone(), &config);
        let secondary =
            LidTouchGate::new(&touch_descriptor(SECONDARY_PRODUCT_NAME), lid.clone(), &config);
        assert_eq!(lid.get(), LidState::Unknown);
        assert_eq!(primary.gate(&touch_report()), None);
        assert_eq!(secondary.gate(&touch_report()), None);
    }

    #[::fuchsia::test]
    fn test_lid_open_drops_disable_when_open_touches() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![
                fir::ConsumerControlButton::Power,
                fir::ConsumerControlButton::Lid,
            ]),
            lid.clone(),
            &config,
        );
        let primary =
            LidTouchGate::new(&touch_descriptor(PRIMARY_PRODUCT_NAME), lid.clone(), &config);
        let secondary =
            LidTouchGate::new(&touch_descriptor(SECONDARY_PRODUCT_NAME), lid.clone(), &config);

        buttons.observe(&buttons_report(vec![fir::ConsumerControlButton::Power]));
        assert_eq!(lid.get(), LidState::Open);
        assert_eq!(primary.gate(&touch_report()), None);
        let gated = secondary.gate(&touch_report()).expect("secondary touches dropped");
        assert_eq!(gated.event_time, Some(1000));
        let touch = gated.touch.expect("touch report");
        assert_eq!(touch.contacts, Some(vec![]));
        assert_eq!(touch.pressed_buttons, Some(vec![]));
    }

    #[::fuchsia::test]
    fn test_lid_closed_drops_disable_when_closed_touches() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        let primary =
            LidTouchGate::new(&touch_descriptor(PRIMARY_PRODUCT_NAME), lid.clone(), &config);
        let secondary =
            LidTouchGate::new(&touch_descriptor(SECONDARY_PRODUCT_NAME), lid.clone(), &config);

        buttons.observe(&buttons_report(vec![fir::ConsumerControlButton::Lid]));
        assert_eq!(lid.get(), LidState::Closed);
        assert!(primary.gate(&touch_report()).is_some());
        assert_eq!(secondary.gate(&touch_report()), None);

        // Opening the lid switches which touchscreen is gated.
        buttons.observe(&buttons_report(vec![]));
        assert_eq!(lid.get(), LidState::Open);
        assert_eq!(primary.gate(&touch_report()), None);
        assert!(secondary.gate(&touch_report()).is_some());
    }

    #[::fuchsia::test]
    fn test_only_lid_devices_update_the_lid() {
        let lid = SharedLidState::default();
        let config = test_config();
        let volume = LidTouchGate::new(
            &buttons_descriptor(vec![
                fir::ConsumerControlButton::VolumeUp,
                fir::ConsumerControlButton::VolumeDown,
            ]),
            lid.clone(),
            &config,
        );
        volume.observe(&buttons_report(vec![fir::ConsumerControlButton::VolumeUp]));
        assert_eq!(lid.get(), LidState::Unknown);

        // A report without pressed buttons carries no lid state.
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        buttons.observe(&fir::InputReport::default());
        assert_eq!(lid.get(), LidState::Unknown);
    }

    #[::fuchsia::test]
    fn test_unconfigured_touchscreens_are_never_gated() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        let other = LidTouchGate::new(&touch_descriptor("OtherTouch"), lid.clone(), &config);
        buttons.observe(&buttons_report(vec![]));
        assert_eq!(other.gate(&touch_report()), None);
        buttons.observe(&buttons_report(vec![fir::ConsumerControlButton::Lid]));
        assert_eq!(other.gate(&touch_report()), None);

        // Empty config gates nothing.
        let empty = LidTouchGateConfig::default();
        let primary_ungated =
            LidTouchGate::new(&touch_descriptor(PRIMARY_PRODUCT_NAME), lid.clone(), &empty);
        assert_eq!(primary_ungated.gate(&touch_report()), None);
    }

    #[::fuchsia::test]
    fn test_reports_without_touch_are_not_gated() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        let secondary =
            LidTouchGate::new(&touch_descriptor(SECONDARY_PRODUCT_NAME), lid.clone(), &config);
        buttons.observe(&buttons_report(vec![]));
        assert_eq!(secondary.gate(&fir::InputReport::default()), None);
    }

    #[::fuchsia::test]
    fn test_active_touchscreen_reports_are_never_modified() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        let primary =
            LidTouchGate::new(&touch_descriptor(PRIMARY_PRODUCT_NAME), lid.clone(), &config);
        let secondary =
            LidTouchGate::new(&touch_descriptor(SECONDARY_PRODUCT_NAME), lid.clone(), &config);
        buttons.observe(&buttons_report(vec![]));
        assert_eq!(primary.gate(&touch_report()), None);
        buttons.observe(&buttons_report(vec![fir::ConsumerControlButton::Lid]));
        assert_eq!(secondary.gate(&touch_report()), None);
    }

    #[::fuchsia::test]
    fn test_relay_touchscreens_follow_the_shared_lid() {
        let lid = SharedLidState::default();
        let config = test_config();
        let buttons = LidTouchGate::new(
            &buttons_descriptor(vec![fir::ConsumerControlButton::Lid]),
            lid.clone(),
            &config,
        );
        let primary =
            LidTouchGate::for_relay_touchscreen(Some(PRIMARY_PRODUCT_NAME), lid.clone(), &config);
        let secondary =
            LidTouchGate::for_relay_touchscreen(Some(SECONDARY_PRODUCT_NAME), lid.clone(), &config);
        let other =
            LidTouchGate::for_relay_touchscreen(Some("starnix_touch"), lid.clone(), &config);
        let unnamed = LidTouchGate::for_relay_touchscreen(None, lid.clone(), &config);
        assert!(primary.is_gated_touchscreen());
        assert!(secondary.is_gated_touchscreen());
        assert!(!other.is_gated_touchscreen());
        assert!(!unnamed.is_gated_touchscreen());

        // Nothing is dropped until the lid state is known.
        assert!(!primary.drops_touches());
        assert!(!secondary.drops_touches());

        buttons.observe(&buttons_report(vec![]));
        assert!(!primary.drops_touches());
        assert!(secondary.drops_touches());
        assert!(!other.drops_touches());

        buttons.observe(&buttons_report(vec![fir::ConsumerControlButton::Lid]));
        assert!(primary.drops_touches());
        assert!(!secondary.drops_touches());
        assert!(!other.drops_touches());

        // Relay touchscreens never update the lid state.
        primary.observe(&buttons_report(vec![]));
        assert_eq!(lid.get(), LidState::Closed);
    }
}
