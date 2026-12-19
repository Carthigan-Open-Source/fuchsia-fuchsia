// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use ffx_uart_host_driver::run;

#[fuchsia_async::run_singlethreaded]
async fn main() {
    fho::verify_subcommand_metadata!(ffx_uart_host_driver::UartDriverCommand);
    run().await;
}
