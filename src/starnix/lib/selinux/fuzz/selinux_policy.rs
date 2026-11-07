// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use fuzz::fuzz;
use selinux::{
    InitialSid, NullessByteStr, PerThreadCache, ProcessPermission, SecurityId, SecurityServer,
};

const SEED_MICRO_POLICY: &[u8] =
    include_bytes!("../testdata/micro_policies/security_server_tests_policy");
const SEED_BOUNDED_POLICY: &[u8] =
    include_bytes!("../testdata/composite_policies/compiled/bounded_transition_policy");

#[derive(Arbitrary, Debug)]
enum PolicyFuzzMode {
    Raw(Vec<u8>),
    MutateMicro { word_edits: Vec<(u16, u32)>, byte_edits: Vec<(u16, u8)>, truncate: Option<u16> },
    MutateBounded { word_edits: Vec<(u16, u32)>, byte_edits: Vec<(u16, u8)>, truncate: Option<u16> },
}

#[derive(Arbitrary, Debug)]
struct FuzzSelinuxPolicyInput {
    allow_unimplemented: bool,
    mode: PolicyFuzzMode,
    context_a: Vec<u8>,
    context_b: Vec<u8>,
}

fn mutate_seed(
    seed: &[u8],
    word_edits: &[(u16, u32)],
    byte_edits: &[(u16, u8)],
    truncate: Option<u16>,
) -> Vec<u8> {
    let mut out = seed.to_vec();
    if out.len() >= 4 {
        let max_word_idx = out.len() / 4;
        for &(idx, val) in word_edits.iter().take(64) {
            let off = (usize::from(idx) % max_word_idx) * 4;
            out[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
    }
    if !out.is_empty() {
        let len = out.len();
        for &(idx, val) in byte_edits.iter().take(64) {
            out[usize::from(idx) % len] = val;
        }
    }
    if let Some(trunc) = truncate {
        let new_len = usize::from(trunc) % (out.len() + 1);
        out.truncate(new_len);
    }
    out
}

#[fuzz]
fn fuzz_selinux_policy(input: FuzzSelinuxPolicyInput) {
    let policy_bytes = match &input.mode {
        PolicyFuzzMode::Raw(raw) => {
            if raw.len() > 65536 {
                return;
            }
            raw.clone()
        }
        PolicyFuzzMode::MutateMicro { word_edits, byte_edits, truncate } => {
            mutate_seed(SEED_MICRO_POLICY, word_edits, byte_edits, *truncate)
        }
        PolicyFuzzMode::MutateBounded { word_edits, byte_edits, truncate } => {
            mutate_seed(SEED_BOUNDED_POLICY, word_edits, byte_edits, *truncate)
        }
    };

    let options =
        if input.allow_unimplemented { "allow_unimplemented".to_string() } else { String::new() };
    let server = SecurityServer::new(options, Vec::new());
    if server.load_policy(policy_bytes).is_err() {
        return;
    }

    let _ = server.get_binary_policy();
    let _ = server.conditional_booleans();

    let kernel_sid = SecurityId::from(InitialSid::Kernel);
    let file_sid = SecurityId::from(InitialSid::File);
    let _ = server.sid_to_security_context(kernel_sid);
    let _ = server.is_bounded_by(kernel_sid, file_sid);

    let sid_a = server
        .security_context_to_sid(NullessByteStr::from(input.context_a.as_slice()))
        .unwrap_or(kernel_sid);
    let sid_b = server
        .security_context_to_sid(NullessByteStr::from(input.context_b.as_slice()))
        .unwrap_or(file_sid);

    let _ = server.is_bounded_by(sid_a, sid_b);
    let _ = server.is_bounded_by(sid_b, sid_a);

    let cache = PerThreadCache::default();
    let perm_check = server.as_permission_check(&cache);
    let _ = perm_check.has_permission(sid_a, sid_b, ProcessPermission::Fork);
    let _ = perm_check.has_permission(sid_a, sid_b, ProcessPermission::Transition);
    drop(server);
    while fuchsia_rcu::rcu_run_callbacks() {}
}
