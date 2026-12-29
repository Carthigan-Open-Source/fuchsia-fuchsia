// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use ffx_usb_host_driver::run;

fn main() {
    fho::verify_subcommand_metadata!(ffx_usb_host_driver::UsbDriverCommand);
    // SAFETY: Called at process startup before any background threads or async
    // executors are started, so it is safe to fork the process.
    unsafe { run() };
}
