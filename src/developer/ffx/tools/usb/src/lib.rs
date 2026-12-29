// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fho::{Subtool, SubtoolSuite};

mod args;
mod diagnostics;

pub use args::{DiagnosticsCommand, UsbCommand, UsbSubCommand};
pub use diagnostics::DiagnosticsTool;
pub use usb_diagnostics::device_state_to_str;

impl SubtoolSuite for UsbCommand {
    fn into_subtool(self) -> Subtool {
        match self.subcommand {
            UsbSubCommand::Diagnostics(cmd) => Subtool::new::<diagnostics::DiagnosticsTool>(cmd),
        }
    }
}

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
