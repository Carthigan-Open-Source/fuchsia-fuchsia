// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Black-box FIDL V2 integration test suite for `sysmem` (`sysmem-test-v2`).

mod basic_and_constraints;
mod formats_and_padding;
mod groups_and_weak;
mod helpers;
mod secure_and_attach_token;

#[cfg(not(test))]
fn main() {
    sysmem_test_common::run_bootfs_test_suite(
        "sysmem-v2",
        &[
            basic_and_constraints::BOOTFS_TESTS,
            formats_and_padding::BOOTFS_TESTS,
            groups_and_weak::BOOTFS_TESTS,
            secure_and_attach_token::BOOTFS_TESTS,
        ],
    );
}
