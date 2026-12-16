// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg(test)]
mod tests {
    #[test]
    fn generated_bindings_apply_replacements_and_raw_lines() {
        let value: i32 = test_bindgen_defs::TEST_BINDGEN_VALUE;
        assert_eq!(value, 42);
        assert_eq!(test_bindgen_defs::RAW_LINE_CONST, 7);
        let s = test_bindgen_defs::test_bindgen_struct_t { value: 1 };
        assert_eq!(s.value, 1);
    }
}
