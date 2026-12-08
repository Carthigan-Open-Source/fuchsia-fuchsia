// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[fuchsia_async::run_singlethreaded]
async fn main() {
    ffx_scrutiny_suite::fho::execute_tool!(ffx_scrutiny_suite::SuiteAdapter).await
}
