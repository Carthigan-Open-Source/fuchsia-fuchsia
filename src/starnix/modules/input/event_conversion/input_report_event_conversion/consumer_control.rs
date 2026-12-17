// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_input_report as fir;
use sorted_vec_map::SortedVecSet;
use starnix_types::time::timeval_from_time;
use starnix_uapi::uapi;

/// Maps a Fuchsia `ConsumerControlButton` to a Linux keycode.
pub fn consumer_control_button_to_linux_key(button: fir::ConsumerControlButton) -> Option<u32> {
    match button {
        fir::ConsumerControlButton::VolumeUp => Some(uapi::KEY_VOLUMEUP),
        fir::ConsumerControlButton::VolumeDown => Some(uapi::KEY_VOLUMEDOWN),
        fir::ConsumerControlButton::Power => Some(uapi::KEY_POWER),
        fir::ConsumerControlButton::Pause => Some(uapi::KEY_PAUSE),
        fir::ConsumerControlButton::MicMute => Some(uapi::KEY_MICMUTE),
        fir::ConsumerControlButton::Reboot => Some(uapi::KEY_RESTART),
        fir::ConsumerControlButton::CameraDisable => Some(uapi::KEY_CAMERA),
        fir::ConsumerControlButton::Function => Some(uapi::KEY_VOLUMEDOWN),
        _ => None,
    }
}

/// Maps a Fuchsia `ConsumerControlButton` to a Linux switch code (`EV_SW`).
///
/// Switches report a state rather than a press, e.g. `SW_LID` is 1 while the lid is closed.
pub fn consumer_control_button_to_linux_switch(button: fir::ConsumerControlButton) -> Option<u32> {
    match button {
        fir::ConsumerControlButton::Lid => Some(uapi::SW_LID),
        _ => None,
    }
}

/// Consumer control keycodes advertised by `InputFile::new_keyboard()`.
pub const RELAY_CONSUMER_CONTROL_KEYS: [u32; 4] =
    [uapi::KEY_VOLUMEUP, uapi::KEY_VOLUMEDOWN, uapi::KEY_POWER, uapi::KEY_PAUSE];

/// Returns `true` if `lkey` is advertised on the correlated `InputEventsRelay` keyboard node.
pub fn is_relay_supported_consumer_control_key(lkey: u32) -> bool {
    RELAY_CONSUMER_CONTROL_KEYS.contains(&lkey)
}

/// Converts `ConsumerControlInputReport` events into Linux button `uapi::input_event`s.
#[derive(Debug, PartialEq)]
pub struct ConsumerControlReportConverter {
    pressed_buttons: SortedVecSet<u16>,
    active_switches: SortedVecSet<u16>,
    allow_extended_buttons: bool,
}

impl Default for ConsumerControlReportConverter {
    fn default() -> Self {
        Self {
            pressed_buttons: SortedVecSet::new(),
            active_switches: SortedVecSet::new(),
            allow_extended_buttons: true,
        }
    }
}

impl ConsumerControlReportConverter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a converter matching `InputFile::new_keyboard()` capabilities for correlated relay mode.
    pub(crate) fn for_correlated_relay() -> Self {
        Self { allow_extended_buttons: false, ..Self::default() }
    }

    /// Converts `report` into key events for buttons and switch events for switches.
    pub fn handle(
        &mut self,
        report: &fir::ConsumerControlInputReport,
        event_time: zx::MonotonicInstant,
    ) -> Vec<uapi::input_event> {
        self.handle_internal(report, event_time, true, true)
    }

    /// Like [`Self::handle`], but leaves the state of switches untouched.
    ///
    /// Used to release held buttons without reporting a spurious switch change, e.g. reporting a
    /// closed lid as opened when direct input is paused.
    pub fn handle_keys_only(
        &mut self,
        report: &fir::ConsumerControlInputReport,
        event_time: zx::MonotonicInstant,
    ) -> Vec<uapi::input_event> {
        self.handle_internal(report, event_time, true, false)
    }

    /// Like [`Self::handle`], but leaves the state of buttons untouched.
    ///
    /// Used to keep reporting switches (e.g. the lid), which describe the state of the device
    /// rather than user input, while direct input is paused and buttons are delivered elsewhere.
    pub fn handle_switches_only(
        &mut self,
        report: &fir::ConsumerControlInputReport,
        event_time: zx::MonotonicInstant,
    ) -> Vec<uapi::input_event> {
        self.handle_internal(report, event_time, false, true)
    }

    fn handle_internal(
        &mut self,
        report: &fir::ConsumerControlInputReport,
        event_time: zx::MonotonicInstant,
        update_keys: bool,
        update_switches: bool,
    ) -> Vec<uapi::input_event> {
        let mut events = Vec::new();
        let time = timeval_from_time(event_time);

        let pressed_buttons = report.pressed_buttons.as_deref().unwrap_or(&[]);
        let mut current_buttons = SortedVecSet::new();
        let mut current_switches = SortedVecSet::new();
        for &btn in pressed_buttons.iter() {
            if let Some(lkey) = consumer_control_button_to_linux_key(btn) {
                if self.allow_extended_buttons || is_relay_supported_consumer_control_key(lkey) {
                    current_buttons.insert(lkey as u16);
                }
            }
            if self.allow_extended_buttons {
                if let Some(lswitch) = consumer_control_button_to_linux_switch(btn) {
                    current_switches.insert(lswitch as u16);
                }
            }
        }

        if update_keys {
            crate::emit_key_transitions(
                &mut self.pressed_buttons,
                current_buttons,
                time,
                &mut events,
            );
        }

        // A report without `pressed_buttons` carries no switch state, so switches keep their
        // previous state. Correlated relay nodes (`!allow_extended_buttons`) do not advertise
        // EV_SW capabilities and suppress switch events.
        if update_switches && self.allow_extended_buttons && report.pressed_buttons.is_some() {
            for &switch in self.active_switches.iter() {
                if !current_switches.contains(&switch) {
                    events.push(uapi::input_event {
                        time,
                        type_: uapi::EV_SW as u16,
                        code: switch,
                        value: 0,
                    });
                }
            }
            for &switch in current_switches.iter() {
                if !self.active_switches.contains(&switch) {
                    events.push(uapi::input_event {
                        time,
                        type_: uapi::EV_SW as u16,
                        code: switch,
                        value: 1,
                    });
                }
            }
            self.active_switches = current_switches;
        }

        if !events.is_empty() {
            events.push(uapi::input_event {
                time,
                type_: uapi::EV_SYN as u16,
                code: uapi::SYN_REPORT as u16,
                value: 0,
            });
        }

        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[::fuchsia::test]
    fn test_consumer_control_report_buttons() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(600_000_000);

        // Press VolumeUp + Power
        let report1 = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![
                fir::ConsumerControlButton::VolumeUp,
                fir::ConsumerControlButton::Power,
            ]),
            ..Default::default()
        };
        let events1 = converter.handle(&report1, time);
        assert!(events1.iter().any(|e| e.code == uapi::KEY_VOLUMEUP as u16 && e.value == 1));
        assert!(events1.iter().any(|e| e.code == uapi::KEY_POWER as u16 && e.value == 1));
        assert!(events1.iter().any(|e| e.code == uapi::SYN_REPORT as u16));

        // Release VolumeUp, press VolumeDown
        let report2 = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![
                fir::ConsumerControlButton::Power,
                fir::ConsumerControlButton::VolumeDown,
            ]),
            ..Default::default()
        };
        let events2 = converter.handle(&report2, time);
        assert!(events2.iter().any(|e| e.code == uapi::KEY_VOLUMEUP as u16 && e.value == 0));
        assert!(events2.iter().any(|e| e.code == uapi::KEY_VOLUMEDOWN as u16 && e.value == 1));
        // Power is still pressed, so no Power event
        assert!(!events2.iter().any(|e| e.code == uapi::KEY_POWER as u16));

        // Release all
        let report3 =
            fir::ConsumerControlInputReport { pressed_buttons: Some(vec![]), ..Default::default() };
        let events3 = converter.handle(&report3, time);
        assert!(events3.iter().any(|e| e.code == uapi::KEY_POWER as u16 && e.value == 0));
        assert!(events3.iter().any(|e| e.code == uapi::KEY_VOLUMEDOWN as u16 && e.value == 0));
    }

    #[::fuchsia::test]
    fn test_empty_consumer_control_reports_return_empty_events() {
        let time = zx::MonotonicInstant::from_nanos(400_000_000);
        assert!(
            ConsumerControlReportConverter::new()
                .handle(&fir::ConsumerControlInputReport::default(), time)
                .is_empty()
        );
    }

    #[::fuchsia::test]
    fn test_consumer_control_function_button_maps_to_volumedown() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(500_000_000);

        let report = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![fir::ConsumerControlButton::Function]),
            ..Default::default()
        };
        let events = converter.handle(&report, time);
        assert!(events.iter().any(|e| e.code == uapi::KEY_VOLUMEDOWN as u16 && e.value == 1));
        assert!(events.iter().any(|e| e.code == uapi::SYN_REPORT as u16));
    }

    #[::fuchsia::test]
    fn test_consumer_control_report_none_pressed_buttons_releases_held_buttons() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(300_000_000);

        // Press VolumeUp
        let report1 = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![fir::ConsumerControlButton::VolumeUp]),
            ..Default::default()
        };
        let events1 = converter.handle(&report1, time);
        assert_eq!(
            events1.iter().map(|e| (e.type_, e.code, e.value)).collect::<Vec<_>>(),
            vec![
                (uapi::EV_KEY as u16, uapi::KEY_VOLUMEUP as u16, 1),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // Subsequent report with pressed_buttons: None releases VolumeUp
        let report2 =
            fir::ConsumerControlInputReport { pressed_buttons: None, ..Default::default() };
        let events2 = converter.handle(&report2, time);
        assert_eq!(
            events2.iter().map(|e| (e.type_, e.code, e.value)).collect::<Vec<_>>(),
            vec![
                (uapi::EV_KEY as u16, uapi::KEY_VOLUMEUP as u16, 0),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // Subsequent report with pressed_buttons: None when no buttons held emits nothing
        let report3 =
            fir::ConsumerControlInputReport { pressed_buttons: None, ..Default::default() };
        let events3 = converter.handle(&report3, time);
        assert!(events3.is_empty());
    }

    #[::fuchsia::test]
    fn test_consumer_control_report_for_correlated_relay_suppresses_extended_buttons() {
        let time = zx::MonotonicInstant::from_nanos(300_000_000);
        let report = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![
                fir::ConsumerControlButton::VolumeUp,
                fir::ConsumerControlButton::VolumeDown,
                fir::ConsumerControlButton::Power,
                fir::ConsumerControlButton::Pause,
                fir::ConsumerControlButton::MicMute,
                fir::ConsumerControlButton::Reboot,
                fir::ConsumerControlButton::CameraDisable,
            ]),
            ..Default::default()
        };

        let standalone_events = ConsumerControlReportConverter::new().handle(&report, time);
        assert!(standalone_events.iter().any(|e| e.code == uapi::KEY_MICMUTE as u16));
        assert!(standalone_events.iter().any(|e| e.code == uapi::KEY_RESTART as u16));
        assert!(standalone_events.iter().any(|e| e.code == uapi::KEY_CAMERA as u16));

        let mut correlated = ConsumerControlReportConverter::for_correlated_relay();
        let correlated_events = correlated.handle(&report, time);
        assert!(correlated_events.iter().any(|e| e.code == uapi::KEY_VOLUMEUP as u16));
        assert!(correlated_events.iter().any(|e| e.code == uapi::KEY_VOLUMEDOWN as u16));
        assert!(correlated_events.iter().any(|e| e.code == uapi::KEY_POWER as u16));
        assert!(correlated_events.iter().any(|e| e.code == uapi::KEY_PAUSE as u16));
        assert!(!correlated_events.iter().any(|e| e.code == uapi::KEY_MICMUTE as u16));
        assert!(!correlated_events.iter().any(|e| e.code == uapi::KEY_RESTART as u16));
        assert!(!correlated_events.iter().any(|e| e.code == uapi::KEY_CAMERA as u16));

        // Unsupported-only report on a fresh correlated converter emits no events (no lone SYN).
        let unsupported_only = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![
                fir::ConsumerControlButton::MicMute,
                fir::ConsumerControlButton::Reboot,
                fir::ConsumerControlButton::CameraDisable,
            ]),
            ..Default::default()
        };
        assert!(
            ConsumerControlReportConverter::for_correlated_relay()
                .handle(&unsupported_only, time)
                .is_empty()
        );

        // Unsupported button added while a supported button remains held emits no events.
        let mut held_converter = ConsumerControlReportConverter::for_correlated_relay();
        let volume_up_only = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![fir::ConsumerControlButton::VolumeUp]),
            ..Default::default()
        };
        assert_eq!(
            held_converter.handle(&volume_up_only, time).len(),
            2,
            "initial supported press must emit EV_KEY + SYN_REPORT"
        );
        let held_plus_unsupported = fir::ConsumerControlInputReport {
            pressed_buttons: Some(vec![
                fir::ConsumerControlButton::VolumeUp,
                fir::ConsumerControlButton::MicMute,
            ]),
            ..Default::default()
        };
        assert!(held_converter.handle(&held_plus_unsupported, time).is_empty());
    }

    fn summarize(events: &[uapi::input_event]) -> Vec<(u16, u16, i32)> {
        events.iter().map(|e| (e.type_, e.code, e.value)).collect()
    }

    fn report(buttons: Vec<fir::ConsumerControlButton>) -> fir::ConsumerControlInputReport {
        fir::ConsumerControlInputReport { pressed_buttons: Some(buttons), ..Default::default() }
    }

    #[::fuchsia::test]
    fn test_consumer_control_lid_maps_to_sw_lid() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(800_000_000);

        // Closing the lid sets SW_LID.
        let events = converter.handle(&report(vec![fir::ConsumerControlButton::Lid]), time);
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_SW as u16, uapi::SW_LID as u16, 1),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // Pressing power while the lid is closed only reports the key.
        let events = converter.handle(
            &report(vec![fir::ConsumerControlButton::Lid, fir::ConsumerControlButton::Power]),
            time,
        );
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_KEY as u16, uapi::KEY_POWER as u16, 1),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // Opening the lid and releasing power clears both.
        let events = converter.handle(&report(vec![]), time);
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_KEY as u16, uapi::KEY_POWER as u16, 0),
                (uapi::EV_SW as u16, uapi::SW_LID as u16, 0),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );
    }

    #[::fuchsia::test]
    fn test_consumer_control_keys_only_preserves_switches() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(900_000_000);

        converter.handle(
            &report(vec![fir::ConsumerControlButton::Lid, fir::ConsumerControlButton::Power]),
            time,
        );

        // Releasing keys only must not report the lid as opened.
        let events = converter.handle_keys_only(&report(vec![]), time);
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_KEY as u16, uapi::KEY_POWER as u16, 0),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // The lid is still known to be closed, so reporting it again emits nothing.
        assert!(converter.handle(&report(vec![fir::ConsumerControlButton::Lid]), time).is_empty());
    }

    #[::fuchsia::test]
    fn test_consumer_control_switches_only_preserves_keys() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(950_000_000);

        // Closing the lid while pressing power only reports the lid.
        let events = converter.handle_switches_only(
            &report(vec![fir::ConsumerControlButton::Lid, fir::ConsumerControlButton::Power]),
            time,
        );
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_SW as u16, uapi::SW_LID as u16, 1),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // Opening the lid reports the lid, and no power release for a press never reported.
        let events = converter.handle_switches_only(&report(vec![]), time);
        assert_eq!(
            summarize(&events),
            vec![
                (uapi::EV_SW as u16, uapi::SW_LID as u16, 0),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );

        // A button-only change emits nothing.
        assert!(
            converter
                .handle_switches_only(&report(vec![fir::ConsumerControlButton::Power]), time)
                .is_empty()
        );
    }

    #[::fuchsia::test]
    fn test_consumer_control_none_pressed_buttons_preserves_switches() {
        let mut converter = ConsumerControlReportConverter::new();
        let time = zx::MonotonicInstant::from_nanos(1_000_000_000);

        converter.handle(&report(vec![fir::ConsumerControlButton::Lid]), time);
        let events = converter.handle(
            &fir::ConsumerControlInputReport { pressed_buttons: None, ..Default::default() },
            time,
        );
        assert!(events.is_empty());
    }
}
