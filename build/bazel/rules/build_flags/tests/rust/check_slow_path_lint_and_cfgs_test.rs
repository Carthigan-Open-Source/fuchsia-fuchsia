// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(test)]

#[test]
fn test_slow_path_lint_and_cfgs() {
    assert_eq!(check_slow_path_lint_and_cfgs_lib::marker(), "hello_world");
}
