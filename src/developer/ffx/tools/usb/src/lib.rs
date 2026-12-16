// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fho::subtool_suite::{FfxSubtoolSuite, Subtool, SubtoolBox, SubtoolSuite};

mod args;
mod diagnostics;

pub use args::{DiagnosticsCommand, UsbCommand, UsbSubCommand};
pub use diagnostics::DiagnosticsTool;
pub use usb_diagnostics::device_state_to_str;

pub struct UsbSuite;

impl SubtoolSuite for UsbSuite {
    type Command = UsbCommand;

    fn new_subtool(cmd: UsbCommand) -> Box<dyn SubtoolBox> {
        match cmd.subcommand {
            UsbSubCommand::Diagnostics(cmd) => Subtool::<diagnostics::DiagnosticsTool>::new(cmd),
        }
    }
}

pub type UsbSuiteTool = FfxSubtoolSuite<UsbSuite>;

#[cfg(test)]
mod tests {
    use super::*;
    use fdomain_fuchsia_hardware_usb_policy as fpolicy;

    #[fuchsia::test]
    fn test_device_state_to_str() {
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::NotAttached)), "Not Attached");
        assert_eq!(device_state_to_str(Some(fpolicy::DeviceState::Configured)), "Configured");
        assert_eq!(device_state_to_str(None), "Unknown");
    }
}
