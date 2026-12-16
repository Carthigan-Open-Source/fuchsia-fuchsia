// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(all(not(test), not(two_token_cfg_a)))]
compile_error!("expected crate build_flags two_token_cfg_a to be enabled");

pub fn crate_helper() -> bool {
    cfg!(two_token_cfg_a)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_disabled_crate_build_flag() {
        assert!(!cfg!(two_token_cfg_a));
    }
}
