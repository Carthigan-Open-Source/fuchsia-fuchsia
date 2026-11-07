// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use devicetree::parser::parse_devicetree;
use fuzz::fuzz;

const FDT_MAGIC: u32 = 0xd00d_feed;

#[fuzz]
fn fuzz_parse_devicetree(buf: &[u8]) {
    if buf.len() > 65536 {
        return;
    }

    // Exercise raw bytes (including arbitrary header magic and version).
    let _ = parse_devicetree(buf);

    // Also exercise with valid FDT magic, totalsize, and version >= 17 so libFuzzer directly
    // explores memory-reservation, structure-block, and string-table parsing.
    if buf.len() >= 40 {
        let mut patched = buf.to_vec();
        patched[0..4].copy_from_slice(&FDT_MAGIC.to_be_bytes());
        patched[4..8].copy_from_slice(&(buf.len() as u32).to_be_bytes());
        let version = u32::from_be_bytes([patched[20], patched[21], patched[22], patched[23]]);
        if version < 17 {
            patched[20..24].copy_from_slice(&17u32.to_be_bytes());
        }
        let _ = parse_devicetree(&patched);
    }
}
