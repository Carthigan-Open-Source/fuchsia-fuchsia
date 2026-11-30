// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rust fuzzer test fixtures exercising both manual (`&[u8]`) and `Arbitrary`
//! fuzz targets within the same source file (matching patterns like
//! `//src/devices/lib/bind/src/fuzzer/bytecode_section_fuzzer.rs`).

use arbitrary::Arbitrary;
use fuzz::fuzz;

#[derive(Arbitrary, Debug)]
pub struct StructuredInput {
    pub tag: u8,
    pub payload: Vec<u8>,
}

#[fuzz]
fn test_rust_fuzzer(bytes: &[u8]) {
    let sum = bytes.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
    std::hint::black_box(sum);
}

#[fuzz]
fn custom_arbitrary_target(input: StructuredInput) {
    std::hint::black_box((input.tag, input.payload.len()));
}
