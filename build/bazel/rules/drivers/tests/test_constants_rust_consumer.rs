// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Compile-time verification for `dml_constants_library()` Rust crates.

const _: &str = dml_test_constants_lib::test::SERVICE;
const _: &str = dml_test_constants_lib::test::TRANSPORT;
const _: &str = custom_test_constants::test::SERVICE;
const _: u32 = custom_test_constants::child::VALUE;
const _: [(); 0x2a] = [(); custom_test_constants::child::VALUE as usize];
const _: u32 = custom_test_constants::child::U32_MAX;
const _: () = assert!(custom_test_constants::child::U32_MAX == u32::MAX);
const _: u64 = custom_test_constants::child::U64_WIDE;
const _: () = assert!(custom_test_constants::child::U64_WIDE == i64::MAX as u64);
const _: i32 = custom_test_constants::child::I32_MIN;
const _: () = assert!(custom_test_constants::child::I32_MIN == i32::MIN);
const _: i64 = custom_test_constants::child::I64_MIN;
const _: () = assert!(custom_test_constants::child::I64_MIN == i64::MIN);
const _: () = assert!(custom_test_constants::child::FLAG_TRUE);
const _: () = assert!(!custom_test_constants::child::FLAG_FALSE);
const _: () = assert!(custom_test_constants::child::ESCAPED_NUL.len() == 5);
const _: () = assert!(custom_test_constants::child::ESCAPED_NUL.as_bytes()[2] == 0);
const _: () = assert!(custom_test_constants::child::TRIGRAPH.len() == 3);
const _: () = assert!(custom_test_constants::child::TRIPLE_TRIGRAPH.len() == 4);
const _: () = assert!(custom_test_constants::UPPER_NS::ITEM == 7);
const _: &str = custom_test_constants::std::PLAIN;
const _: u32 = dml_test_constants_transitive_lib::grandchild::LEVEL;
const _: () = assert!(dml_test_constants_transitive_lib::grandchild::LEVEL == 3);
const _: &str = dml_test_constants_transitive_lib::test::SERVICE;
const _: &str = dml_test_constants_no_ns::test::SERVICE;
