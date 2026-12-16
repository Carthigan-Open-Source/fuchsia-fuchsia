// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

/// The value of `EXIT_FAILURE` from `<stdlib.h>`, which trace returns when a command fails.
const EXIT_FAILURE: i64 = 1;

/// This test component intentionally does not use fuchsia.tracing.controller.Provisioner, so the
/// trace program's GetKnownCategories() call fails. trace should report the failure and exit with
/// EXIT_FAILURE instead of crashing by dereferencing the failed result.
#[fuchsia::test]
fn exits_with_failure_when_provisioner_unavailable() {
    let trace = c"/pkg/bin/trace";
    let process = fdio::spawn(
        &fuchsia_runtime::job_default(),
        fdio::SpawnOptions::CLONE_ALL,
        trace,
        &[trace, c"list-categories"],
    )
    .expect("failed to spawn trace");
    process
        .wait_one(zx::Signals::PROCESS_TERMINATED, zx::MonotonicInstant::INFINITE)
        .expect("failed to wait for trace to exit");
    let info = process.info().expect("failed to get trace's process info");
    assert_eq!(info.return_code, EXIT_FAILURE);
}
