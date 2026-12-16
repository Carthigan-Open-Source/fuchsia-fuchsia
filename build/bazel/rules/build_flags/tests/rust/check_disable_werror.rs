// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub fn trigger_warning() -> i32 {
    let unused_for_werror_check = 42;
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trigger_warning() {
        let unused_in_test_for_werror_check = 1;
        assert_eq!(trigger_warning(), 0);
    }
}
