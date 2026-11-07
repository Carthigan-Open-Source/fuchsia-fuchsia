// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuzz::fuzz;
use netlink_packet_core::NetlinkMessage;
use netlink_packet_route::{RouteNetlinkMessage, RouteNetlinkMessageParseMode};

fn exercise_route_parse(buf: &[u8]) {
    for mode in [RouteNetlinkMessageParseMode::Strict, RouteNetlinkMessageParseMode::Relaxed] {
        if let Ok(mut parsed) = NetlinkMessage::<RouteNetlinkMessage>::deserialize(buf, mode) {
            parsed.finalize();
            let len = parsed.buffer_len();
            if len <= 65536 {
                let mut out = vec![0u8; len];
                parsed.serialize(&mut out);
            }
        }
    }
}

#[fuzz]
fn fuzz_route_message(buf: &[u8]) {
    if buf.len() > 8192 {
        return;
    }

    // Exercise raw input (including mismatched header lengths).
    exercise_route_parse(buf);

    // Also exercise with a valid outer NetlinkHeader length so libFuzzer reaches all inner
    // RTNetlink message and NLA parsers directly.
    if buf.len() >= 16 {
        let mut patched = buf.to_vec();
        let len_bytes = (patched.len() as u32).to_ne_bytes();
        patched[0..4].copy_from_slice(&len_bytes);
        exercise_route_parse(&patched);
    }
}
