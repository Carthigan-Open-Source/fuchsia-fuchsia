// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Verifier tests for the program types and helpers defined in this crate.
//!
//! Each test is a `.data` file in `tests/`, in the format parsed by `ebpf_asm`. The program in
//! the `-- asm` section is verified against each `ProgramType` listed in its `#[test_case]`
//! (either `CgroupSkb`/`SchedCls`/`SchedAct`, or `SchedCls`/`SchedAct` for tests that access
//! `skb->tstamp_type`), with a `BPF_MAP_TYPE_SK_STORAGE` map as `map[0]`:
//!
//! - A file with an `-- error` section must be rejected, with exactly the verifier error message
//!   given in that section.
//! - A file without one must be accepted.
//!
//! Programs are not executed, so `-- result` and `-- mem` sections are not supported.

use crate::{AttachType, ProgramType};
use ebpf::{MapFlags, MapSchema, NullVerifierLogger, verify_program};
use ebpf_asm::{Expected, TestCase};
use linux_uapi::{
    __sk_buff, bpf_func_id_BPF_FUNC_sk_fullsock, bpf_func_id_BPF_FUNC_sk_lookup_tcp,
    bpf_func_id_BPF_FUNC_sk_release, bpf_func_id_BPF_FUNC_sk_storage_get,
    bpf_map_type_BPF_MAP_TYPE_SK_STORAGE, bpf_sock, bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1,
};
use std::mem::{offset_of, size_of};
use test_case::test_case;

// The assembler has no symbols, so the test programs refer to helpers and to fields of UAPI
// structs by number. Check the numbers that they use.
const _: () = {
    assert!(bpf_func_id_BPF_FUNC_sk_lookup_tcp == 84);
    assert!(bpf_func_id_BPF_FUNC_sk_release == 86);
    assert!(bpf_func_id_BPF_FUNC_sk_fullsock == 95);
    assert!(bpf_func_id_BPF_FUNC_sk_storage_get == 107);
    assert!(offset_of!(__sk_buff, tstamp) == 152);
    assert!(offset_of!(__sk_buff, __bindgen_anon_2.sk) == 168);
    assert!(offset_of!(__sk_buff, gso_size) == 176);
    assert!(offset_of!(__sk_buff, tstamp_type) == 180);
    assert!(offset_of!(bpf_sock, family) == 4);
    assert!(size_of::<bpf_sock_tuple__bindgen_ty_1__bindgen_ty_1>() == 12);
};

const CGROUP_AND_SCHED_PROG_TYPES: &[ProgramType] =
    &[ProgramType::CgroupSkb, ProgramType::SchedCls, ProgramType::SchedAct];
const SCHED_PROG_TYPES: &[ProgramType] = &[ProgramType::SchedCls, ProgramType::SchedAct];

macro_rules! local_test_data {
    ($file_name:tt) => {
        include_str!(concat!("tests/", $file_name))
    };
}

#[test_case(
    local_test_data!("err_sk_fullsock_alias_use_after_release.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_sk_fullsock_double_release.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_sk_fullsock_leak_on_null.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_sk_fullsock_skb_sk_release.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_sk_fullsock_use_after_release.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_skb_sk_unchecked_load.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_skb_sk_unchecked_storage_get.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("err_skb_tstamp_type_padding_load.data"),
    SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("sk_fullsock_release_alias.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("sk_fullsock_release_original.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(
    local_test_data!("sk_fullsock_skb_sk.data"),
    CGROUP_AND_SCHED_PROG_TYPES
)]
#[test_case(local_test_data!("skb_sk_storage_get.data"), SCHED_PROG_TYPES)]
fn test_ebpf_api_conformance(content: &str, prog_types: &[ProgramType]) {
    let test_case = TestCase::parse(content);
    assert!(
        test_case.memory.is_none(),
        "`-- mem` is not supported: programs are verified but not executed"
    );
    let expected_error = match test_case.expected {
        None => None,
        Some(Expected::Error(message)) => Some(message),
        Some(Expected::Result(_)) => {
            panic!("`-- result` is not supported: programs are verified but not executed")
        }
    };

    let sk_storage_map = MapSchema {
        map_type: bpf_map_type_BPF_MAP_TYPE_SK_STORAGE,
        key_size: size_of::<i32>() as u32,
        value_size: size_of::<u64>() as u32,
        max_entries: 0,
        flags: MapFlags::NoPrealloc,
    };

    for &prog_type in prog_types {
        let calling_context = prog_type
            .create_calling_context(AttachType::Unspecified, vec![sk_storage_map])
            .expect("create calling context");
        let error =
            verify_program(test_case.code.clone(), calling_context, &mut NullVerifierLogger)
                .err()
                .map(|e| e.to_string());
        assert_eq!(error, expected_error, "{prog_type:?}");
    }
}
