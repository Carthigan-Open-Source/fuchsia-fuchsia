// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuzz::fuzz;
use netlink_packet_core::NetlinkMessage;
use netlink_packet_generic::GenlMessage;
use netlink_packet_generic::ctrl::GenlCtrl;
use netlink_packet_generic::message::EmptyDeserializeOptions;

fn exercise_genl_parse(buf: &[u8]) {
    if let Ok(mut parsed) =
        NetlinkMessage::<GenlMessage<GenlCtrl>>::deserialize(buf, EmptyDeserializeOptions)
    {
        parsed.finalize();
        let len = parsed.buffer_len();
        if len <= 65536 {
            let mut out = vec![0u8; len];
            parsed.serialize(&mut out);
        }
    }
}

#[fuzz]
fn fuzz_genl_ctrl(buf: &[u8]) {
    if buf.len() > 8192 {
        return;
    }

    exercise_genl_parse(buf);

    if buf.len() >= 20 {
        let mut patched = buf.to_vec();
        let len_bytes = (patched.len() as u32).to_ne_bytes();
        patched[0..4].copy_from_slice(&len_bytes);
        exercise_genl_parse(&patched);
    }
}
