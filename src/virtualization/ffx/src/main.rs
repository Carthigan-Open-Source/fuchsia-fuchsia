// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[fuchsia::main]
async fn main() {
    ffx_guest_suite::fho::execute_tool!(ffx_guest_suite::SuiteAdapter).await
}
