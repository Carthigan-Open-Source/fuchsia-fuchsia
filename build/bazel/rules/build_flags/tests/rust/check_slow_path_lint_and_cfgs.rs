// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(not(all(rustflags_work, two_token_cfg_a, two_token_cfg_b)))]
compile_error!("two-token --cfg or rustflags_work build_flags were not preserved!");

// Requires lint_config's -Adead_code to take precedence after -Dwarnings on the slow path.
fn intentionally_dead_code() {}

pub fn marker() -> &'static str {
    env!("RUSTENV_TEST_VAR")
}
