// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuzz::fuzz;
use selinux::{NullessByteStr, SecurityServer};
use std::sync::{Arc, LazyLock};

const SEED_POLICY: &[u8] =
    include_bytes!("../testdata/micro_policies/security_context_tests_policy");

static SERVER: LazyLock<Arc<SecurityServer>> = LazyLock::new(|| {
    let server = SecurityServer::new_default();
    server.load_policy(SEED_POLICY.to_vec()).expect("seed policy must load");
    server
});

#[fuzz]
fn fuzz_selinux_security_context(data: &[u8]) {
    if data.len() > 4096 {
        return;
    }

    if let Ok(sid) = SERVER.security_context_to_sid(NullessByteStr::from(data)) {
        let serialized = SERVER
            .sid_to_security_context(sid)
            .expect("valid SID must serialize to security context");
        let roundtrip_sid = SERVER
            .security_context_to_sid(NullessByteStr::from(serialized.as_slice()))
            .expect("serialized security context must re-parse");
        assert_eq!(sid, roundtrip_sid);
    }
}
