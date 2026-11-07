// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use fuzz::fuzz;
use starnix_core::task::{SeccompFilter, SeccompFilterContainer};
use starnix_uapi::{BPF_A, BPF_K, BPF_RET, SECCOMP_RET_ALLOW, seccomp_data, sock_filter};
use std::sync::Arc;

#[cfg(target_arch = "x86_64")]
const NATIVE_AUDIT_ARCH: u32 = starnix_uapi::AUDIT_ARCH_X86_64;
#[cfg(target_arch = "aarch64")]
const NATIVE_AUDIT_ARCH: u32 = starnix_uapi::AUDIT_ARCH_AARCH64;
#[cfg(target_arch = "riscv64")]
const NATIVE_AUDIT_ARCH: u32 = starnix_uapi::AUDIT_ARCH_RISCV64;

#[derive(Arbitrary, Debug)]
struct FuzzSeccompInput {
    append_ret: bool,
    ret_use_acc: bool,
    ret_imm: u32,
    should_log: bool,
    raw_insns: Vec<(u16, u8, u8, u32)>,
    syscall_nr: i32,
    use_native_arch: bool,
    alt_arch: u32,
    instruction_pointer: u64,
    args: [u64; 6],
}

#[fuzz]
fn fuzz_seccomp(input: FuzzSeccompInput) {
    let mut code: Vec<sock_filter> = input
        .raw_insns
        .into_iter()
        .take(256)
        .map(|(op, jt, jf, k)| sock_filter { code: op, jt, jf, k })
        .collect();

    if input.append_ret {
        let op =
            if input.ret_use_acc { (BPF_RET | BPF_A) as u16 } else { (BPF_RET | BPF_K) as u16 };
        code.push(sock_filter { code: op, jt: 0, jf: 0, k: input.ret_imm });
    }

    if code.is_empty() {
        return;
    }

    let orig_len = code.len() as u16;
    let Ok(filter) = SeccompFilter::from_cbpf(&code, 1, input.should_log, None) else {
        return;
    };
    let filter = Arc::new(filter);

    let arch = if input.use_native_arch { NATIVE_AUDIT_ARCH } else { input.alt_arch };
    let data = seccomp_data {
        nr: input.syscall_nr,
        arch,
        instruction_pointer: input.instruction_pointer,
        args: input.args,
    };
    let verdict = filter.run(&data);

    let mut container = SeccompFilterContainer::default();
    if container.add_filter(filter.clone(), orig_len).is_ok() && input.use_native_arch {
        if let Ok(nr_usize) = usize::try_from(input.syscall_nr) {
            if nr_usize < 512 {
                let fast_allowed =
                    (container.always_allow[nr_usize / 64] & (1u64 << (nr_usize % 64))) != 0;
                if fast_allowed {
                    assert_eq!(
                        verdict, SECCOMP_RET_ALLOW,
                        "always_allow fast-path allowed syscall {nr_usize} when BPF returned {verdict:#x}"
                    );
                }
            }
        }
    }
}
