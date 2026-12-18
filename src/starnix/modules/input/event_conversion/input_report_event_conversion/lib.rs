// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod consumer_control;
pub mod keyboard;
pub mod mouse;
pub mod touch;

pub use consumer_control::*;
pub use keyboard::*;
pub use mouse::*;
pub use touch::*;

use fidl_fuchsia_input_report as fir;
use starnix_uapi::uapi;

#[inline]
pub(crate) fn clamp_i64_to_i32(val: i64) -> i32 {
    i32::try_from(val).unwrap_or_else(|_| val.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

pub(crate) fn emit_key_transitions(
    previous: &mut sorted_vec_map::SortedVecSet<u16>,
    current: sorted_vec_map::SortedVecSet<u16>,
    time: uapi::timeval,
    events: &mut Vec<uapi::input_event>,
) {
    for &key in previous.iter() {
        if !current.contains(&key) {
            events.push(uapi::input_event {
                time,
                type_: uapi::EV_KEY as u16,
                code: key,
                value: 0,
            });
        }
    }
    for &key in current.iter() {
        if !previous.contains(&key) {
            events.push(uapi::input_event {
                time,
                type_: uapi::EV_KEY as u16,
                code: key,
                value: 1,
            });
        }
    }
    *previous = current;
}

/// Primary device function selected when correlating a device with `InputEventsRelay`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorrelatedDeviceFunction {
    Touch,
    Keyboard,
    Mouse,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ConversionMode {
    #[default]
    Uncorrelated,
    Correlated(Option<CorrelatedDeviceFunction>),
}

/// Unified converter translating any `fuchsia.input.report.InputReport` into Linux `uapi::input_event`s.
#[derive(Debug, Default, PartialEq)]
pub struct InputReportConverter {
    pub touch: TouchReportConverter,
    pub mouse: MouseReportConverter,
    pub keyboard: KeyboardReportConverter,
    pub consumer_control: ConsumerControlReportConverter,
    pub paused: bool,
    mode: ConversionMode,
}

impl InputReportConverter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_device_descriptor(descriptor: &fir::DeviceDescriptor) -> Self {
        let touch = descriptor
            .touch
            .as_ref()
            .map(TouchReportConverter::from_touch_descriptor)
            .unwrap_or_default();
        Self { touch, ..Default::default() }
    }

    /// Creates a converter matching the single primary function and advertised capabilities of the
    /// correlated `InputEventsRelay` `/dev/input/eventX` node.
    ///
    /// - `display_size`: pixel `(width, height)` of the target display used to scale touch axes;
    ///   pass `None` (or non-positive dimensions) to disable scaling.
    /// - Selects at most one primary function matching `InputEventsRelay::register_and_add_device()`
    ///   (`Touch` > `Keyboard`/`ConsumerControl` > `Mouse`, or `None` if empty) and suppresses
    ///   secondary functions, optional touch axes (`ABS_MT_PRESSURE`, `ABS_MT_TOUCH_MAJOR`,
    ///   `ABS_MT_TOUCH_MINOR`), touch slots beyond `RELAY_MAX_TOUCH_SLOTS`, and unadvertised keys
    ///   or mouse buttons.
    pub fn from_correlated_device_descriptor(
        descriptor: &fir::DeviceDescriptor,
        display_size: Option<(i32, i32)>,
    ) -> Self {
        // Match `InputEventsRelay::register_and_add_device()` priority:
        // touch > keyboard/consumer_control > mouse.
        let correlated_function = if descriptor.touch.is_some() {
            Some(CorrelatedDeviceFunction::Touch)
        } else if descriptor.keyboard.is_some() || descriptor.consumer_control.is_some() {
            Some(CorrelatedDeviceFunction::Keyboard)
        } else if descriptor.mouse.is_some() {
            Some(CorrelatedDeviceFunction::Mouse)
        } else {
            None
        };
        let touch = descriptor
            .touch
            .as_ref()
            .map(|touch| TouchReportConverter::for_correlated_relay(touch, display_size))
            .unwrap_or_default();
        Self {
            touch,
            mouse: MouseReportConverter::for_correlated_relay(),
            keyboard: KeyboardReportConverter::for_correlated_relay(),
            consumer_control: ConsumerControlReportConverter::for_correlated_relay(),
            paused: false,
            mode: ConversionMode::Correlated(correlated_function),
        }
    }

    /// Updates the target pixel display dimensions `(width, height)` used to scale touch axes.
    pub fn set_display_size(&mut self, display_size: Option<(i32, i32)>) {
        self.touch.set_display_size(display_size);
    }

    pub fn handle_report(&mut self, report: &fir::InputReport) -> Vec<uapi::input_event> {
        let event_time = report
            .event_time
            .filter(|&t| t > 0)
            .map(zx::MonotonicInstant::from_nanos)
            .unwrap_or_else(zx::MonotonicInstant::get);

        match self.mode {
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Touch)) => {
                return report
                    .touch
                    .as_ref()
                    .map(|touch| self.touch.handle(touch, event_time))
                    .unwrap_or_default();
            }
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Keyboard)) => {
                let mut events = Vec::new();
                if let Some(ref keyboard) = report.keyboard {
                    events.extend(self.keyboard.handle(keyboard, event_time));
                }
                if let Some(ref consumer_control) = report.consumer_control {
                    if self.paused {
                        events.extend(
                            self.consumer_control.handle_keys_only(consumer_control, event_time),
                        );
                    } else {
                        events.extend(self.consumer_control.handle(consumer_control, event_time));
                    }
                }
                return events;
            }
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Mouse)) => {
                return report
                    .mouse
                    .as_ref()
                    .map(|mouse| self.mouse.handle(mouse, event_time))
                    .unwrap_or_default();
            }
            ConversionMode::Correlated(None) => return Vec::new(),
            ConversionMode::Uncorrelated => {}
        }

        let mut events = Vec::new();

        if let Some(ref touch) = report.touch {
            events.extend(self.touch.handle(touch, event_time));
        }

        if let Some(ref mouse) = report.mouse {
            events.extend(self.mouse.handle(mouse, event_time));
        }

        if let Some(ref keyboard) = report.keyboard {
            events.extend(self.keyboard.handle(keyboard, event_time));
        }

        if let Some(ref consumer_control) = report.consumer_control {
            if self.paused {
                // While paused, only release held buttons: switches (e.g. the lid) keep their
                // state, which is resynchronized from the driver's initial report on resume.
                events.extend(self.consumer_control.handle_keys_only(consumer_control, event_time));
            } else {
                events.extend(self.consumer_control.handle(consumer_control, event_time));
            }
        }

        events
    }

    /// Converts only the switch state (e.g. the lid) carried by `report`, ignoring all other
    /// input, regardless of `paused`.
    ///
    /// Switches describe the state of the device rather than user input, so they are reported
    /// even while direct input is paused and other input is delivered elsewhere.
    pub fn handle_switches_only(&mut self, report: &fir::InputReport) -> Vec<uapi::input_event> {
        let Some(ref consumer_control) = report.consumer_control else {
            return Vec::new();
        };
        let event_time = report
            .event_time
            .filter(|&t| t > 0)
            .map(zx::MonotonicInstant::from_nanos)
            .unwrap_or_else(zx::MonotonicInstant::get);
        self.consumer_control.handle_switches_only(consumer_control, event_time)
    }
}

/// Returns whether a device described by `descriptor` reports any switch (e.g. the lid).
pub fn descriptor_has_switches(descriptor: &fir::DeviceDescriptor) -> bool {
    descriptor
        .consumer_control
        .as_ref()
        .and_then(|cc| cc.input.as_ref())
        .and_then(|input| input.buttons.as_ref())
        .is_some_and(|buttons| {
            buttons.iter().any(|&button| consumer_control_button_to_linux_switch(button).is_some())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl_fuchsia_input::Key;

    #[::fuchsia::test]
    fn test_unified_input_report_converter() {
        let mut converter = InputReportConverter::new();
        let time_nanos = 700_000_000;

        let report = fir::InputReport {
            event_time: Some(time_nanos),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::Escape]),
                ..Default::default()
            }),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(10),
                movement_y: Some(-5),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_report(&report);
        assert!(events.iter().any(|e| e.code == uapi::KEY_ESC as u16 && e.value == 1));
        assert!(events.iter().any(|e| e.code == uapi::REL_X as u16 && e.value == 10));
        assert!(events.iter().any(|e| e.code == uapi::REL_Y as u16 && e.value == -5));
        assert_eq!(events[0].time.tv_sec, 0);
        assert_eq!(events[0].time.tv_usec, (time_nanos / 1_000) as i64);
    }

    #[::fuchsia::test]
    fn test_empty_reports_return_empty_events() {
        assert!(InputReportConverter::new().handle_report(&fir::InputReport::default()).is_empty());
    }

    #[::fuchsia::test]
    fn test_event_time_filtering() {
        // Report with event_time = 0
        let mut converter_zero = InputReportConverter::new();
        let report_zero = fir::InputReport {
            event_time: Some(0),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::Escape]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let events_zero = converter_zero.handle_report(&report_zero);
        assert!(!events_zero.is_empty());
        assert!(events_zero[0].time.tv_sec > 0 || events_zero[0].time.tv_usec > 0);

        // Report with event_time = -100
        let mut converter_neg = InputReportConverter::new();
        let report_neg = fir::InputReport {
            event_time: Some(-100),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::Escape]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let events_neg = converter_neg.handle_report(&report_neg);
        assert!(!events_neg.is_empty());
        assert!(events_neg[0].time.tv_sec > 0 || events_neg[0].time.tv_usec > 0);
        assert!(events_neg[0].time.tv_usec >= 0);
    }

    #[::fuchsia::test]
    fn test_clamp_i64_to_i32() {
        assert_eq!(clamp_i64_to_i32(0), 0);
        assert_eq!(clamp_i64_to_i32(42), 42);
        assert_eq!(clamp_i64_to_i32(-42), -42);
        assert_eq!(clamp_i64_to_i32(i32::MAX as i64), i32::MAX);
        assert_eq!(clamp_i64_to_i32(i32::MIN as i64), i32::MIN);
        assert_eq!(clamp_i64_to_i32(i32::MAX as i64 + 100), i32::MAX);
        assert_eq!(clamp_i64_to_i32(i32::MIN as i64 - 100), i32::MIN);
        assert_eq!(clamp_i64_to_i32(i64::MAX), i32::MAX);
        assert_eq!(clamp_i64_to_i32(i64::MIN), i32::MIN);
    }

    #[::fuchsia::test]
    fn test_input_report_converter_from_device_descriptor() {
        let desc = fir::DeviceDescriptor {
            touch: Some(fir::TouchDescriptor {
                input: Some(fir::TouchInputDescriptor {
                    max_contacts: Some(7),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        let converter = InputReportConverter::from_device_descriptor(&desc);
        assert_eq!(converter.touch.max_slots(), 7);

        let desc_empty = fir::DeviceDescriptor::default();
        let converter_empty = InputReportConverter::from_device_descriptor(&desc_empty);
        assert_eq!(converter_empty.touch.max_slots(), 10);
    }

    #[::fuchsia::test]
    fn test_correlated_composite_touch_mouse_keyboard_suppresses_secondary_and_optional_axes() {
        let desc = fir::DeviceDescriptor {
            touch: Some(fir::TouchDescriptor {
                input: Some(fir::TouchInputDescriptor {
                    max_contacts: Some(20),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            mouse: Some(fir::MouseDescriptor::default()),
            keyboard: Some(fir::KeyboardDescriptor::default()),
            consumer_control: Some(fir::ConsumerControlDescriptor::default()),
            ..Default::default()
        };
        let mut converter = InputReportConverter::from_correlated_device_descriptor(&desc, None);
        assert_eq!(
            converter.mode,
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Touch))
        );
        assert_eq!(converter.touch.max_slots(), RELAY_MAX_TOUCH_SLOTS);

        let report = fir::InputReport {
            event_time: Some(700_000_000),
            touch: Some(fir::TouchInputReport {
                contacts: Some(vec![fir::ContactInputReport {
                    contact_id: Some(1),
                    position_x: Some(100),
                    position_y: Some(200),
                    pressure: Some(50),
                    contact_width: Some(20),
                    contact_height: Some(30),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(10),
                pressed_buttons: Some(vec![1]),
                ..Default::default()
            }),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::A]),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(vec![fir::ConsumerControlButton::VolumeUp]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_report(&report);
        assert!(events.iter().any(|e| {
            e.type_ == uapi::EV_ABS as u16
                && e.code == uapi::ABS_MT_POSITION_X as u16
                && e.value == 100
        }));
        assert!(events.iter().any(|e| {
            e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_TOUCH as u16 && e.value == 1
        }));
        assert!(!events.iter().any(|e| {
            e.type_ == uapi::EV_ABS as u16
                && matches!(
                    e.code as u32,
                    uapi::ABS_MT_PRESSURE | uapi::ABS_MT_TOUCH_MAJOR | uapi::ABS_MT_TOUCH_MINOR
                )
        }));
        assert!(!events.iter().any(|e| e.type_ == uapi::EV_REL as u16));
        assert!(!events.iter().any(|e| {
            e.type_ == uapi::EV_KEY as u16
                && matches!(e.code as u32, uapi::KEY_A | uapi::KEY_VOLUMEUP | uapi::BTN_LEFT)
        }));
    }

    #[::fuchsia::test]
    fn test_correlated_composite_keyboard_mouse_suppresses_mouse_and_unsupported_keys() {
        let desc = fir::DeviceDescriptor {
            keyboard: Some(fir::KeyboardDescriptor::default()),
            consumer_control: Some(fir::ConsumerControlDescriptor::default()),
            mouse: Some(fir::MouseDescriptor::default()),
            ..Default::default()
        };
        let mut converter = InputReportConverter::from_correlated_device_descriptor(&desc, None);
        assert_eq!(
            converter.mode,
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Keyboard))
        );

        let report = fir::InputReport {
            event_time: Some(700_000_000),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::A, Key::Unknown0120]),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(vec![
                    fir::ConsumerControlButton::VolumeUp,
                    fir::ConsumerControlButton::MicMute,
                ]),
                ..Default::default()
            }),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(15),
                pressed_buttons: Some(vec![1]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_report(&report);
        assert!(events.iter().any(|e| e.code == uapi::KEY_A as u16 && e.value == 1));
        assert!(events.iter().any(|e| e.code == uapi::KEY_VOLUMEUP as u16 && e.value == 1));
        assert!(!events.iter().any(|e| e.code == 0x0120));
        assert!(!events.iter().any(|e| e.code == uapi::KEY_MICMUTE as u16));
        assert!(!events.iter().any(|e| e.type_ == uapi::EV_REL as u16));
        assert!(!events.iter().any(|e| e.code == uapi::BTN_LEFT as u16));
    }

    #[::fuchsia::test]
    fn test_correlated_mouse_suppresses_extended_buttons() {
        let desc = fir::DeviceDescriptor {
            mouse: Some(fir::MouseDescriptor::default()),
            ..Default::default()
        };
        let mut converter = InputReportConverter::from_correlated_device_descriptor(&desc, None);
        assert_eq!(
            converter.mode,
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Mouse))
        );

        let report = fir::InputReport {
            event_time: Some(700_000_000),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(5),
                pressed_buttons: Some(vec![1, 6, 7, 8]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_report(&report);
        assert!(
            events.iter().any(|e| e.type_ == uapi::EV_REL as u16 && e.code == uapi::REL_X as u16)
        );
        assert!(
            events
                .iter()
                .any(|e| e.type_ == uapi::EV_KEY as u16 && e.code == uapi::BTN_LEFT as u16)
        );
        assert!(!events.iter().any(|e| {
            e.type_ == uapi::EV_KEY as u16
                && matches!(e.code as u32, uapi::BTN_FORWARD | uapi::BTN_BACK | uapi::BTN_TASK)
        }));
    }

    #[::fuchsia::test]
    fn test_correlated_consumer_control_without_keyboard_suppresses_mouse_and_extended_buttons() {
        let desc = fir::DeviceDescriptor {
            keyboard: None,
            consumer_control: Some(fir::ConsumerControlDescriptor::default()),
            mouse: Some(fir::MouseDescriptor::default()),
            ..Default::default()
        };
        let mut converter = InputReportConverter::from_correlated_device_descriptor(&desc, None);
        assert_eq!(
            converter.mode,
            ConversionMode::Correlated(Some(CorrelatedDeviceFunction::Keyboard))
        );

        let report = fir::InputReport {
            event_time: Some(700_000_000),
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(vec![
                    fir::ConsumerControlButton::VolumeUp,
                    fir::ConsumerControlButton::Power,
                    fir::ConsumerControlButton::MicMute,
                ]),
                ..Default::default()
            }),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(15),
                pressed_buttons: Some(vec![1]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_report(&report);
        assert!(events.iter().any(|e| e.code == uapi::KEY_VOLUMEUP as u16 && e.value == 1));
        assert!(events.iter().any(|e| e.code == uapi::KEY_POWER as u16 && e.value == 1));
        assert!(!events.iter().any(|e| e.code == uapi::KEY_MICMUTE as u16));
        assert!(!events.iter().any(|e| e.type_ == uapi::EV_REL as u16));
        assert!(!events.iter().any(|e| e.code == uapi::BTN_LEFT as u16));
    }

    #[::fuchsia::test]
    fn test_correlated_empty_descriptor_suppresses_all_reports() {
        let mut converter = InputReportConverter::from_correlated_device_descriptor(
            &fir::DeviceDescriptor::default(),
            None,
        );
        assert_eq!(converter.mode, ConversionMode::Correlated(None));

        let non_empty_report = fir::InputReport {
            event_time: Some(700_000_000),
            touch: Some(fir::TouchInputReport {
                contacts: Some(vec![fir::ContactInputReport {
                    contact_id: Some(1),
                    position_x: Some(100),
                    position_y: Some(200),
                    ..Default::default()
                }]),
                ..Default::default()
            }),
            mouse: Some(fir::MouseInputReport {
                movement_x: Some(10),
                pressed_buttons: Some(vec![1]),
                ..Default::default()
            }),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::A]),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(vec![fir::ConsumerControlButton::VolumeUp]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(converter.handle_report(&non_empty_report).is_empty());
    }

    fn consumer_control_descriptor(
        buttons: Vec<fir::ConsumerControlButton>,
    ) -> fir::DeviceDescriptor {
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

    #[::fuchsia::test]
    fn test_descriptor_has_switches() {
        assert!(descriptor_has_switches(&consumer_control_descriptor(vec![
            fir::ConsumerControlButton::Power,
            fir::ConsumerControlButton::Lid,
        ])));
        assert!(!descriptor_has_switches(&consumer_control_descriptor(vec![
            fir::ConsumerControlButton::Power,
        ])));
        assert!(!descriptor_has_switches(&fir::DeviceDescriptor::default()));
    }

    #[::fuchsia::test]
    fn test_handle_switches_only_ignores_paused_and_other_input() {
        let mut converter = InputReportConverter::new();
        converter.paused = true;

        let report = fir::InputReport {
            event_time: Some(700_000_000),
            keyboard: Some(fir::KeyboardInputReport {
                pressed_keys3: Some(vec![Key::Escape]),
                ..Default::default()
            }),
            consumer_control: Some(fir::ConsumerControlInputReport {
                pressed_buttons: Some(vec![
                    fir::ConsumerControlButton::Lid,
                    fir::ConsumerControlButton::Power,
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };

        let events = converter.handle_switches_only(&report);
        let summary: Vec<_> = events.iter().map(|e| (e.type_, e.code, e.value)).collect();
        assert_eq!(
            summary,
            vec![
                (uapi::EV_SW as u16, uapi::SW_LID as u16, 1),
                (uapi::EV_SYN as u16, uapi::SYN_REPORT as u16, 0),
            ]
        );
        assert!(converter.handle_switches_only(&fir::InputReport::default()).is_empty());
    }
}
