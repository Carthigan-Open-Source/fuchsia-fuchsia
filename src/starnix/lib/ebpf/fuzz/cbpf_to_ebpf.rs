// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use ebpf::{
    BPF_A, BPF_K, BPF_RET, BpfProgramContext, CbpfConfig, CbpfLenInstruction, FieldDescriptor,
    FieldType, MemoryId, NoMap, PointerOrigin, ProgramArgument, StructDescriptor, Type,
    convert_and_link_cbpf, convert_and_verify_cbpf, empty_static_helper_set,
};
use fuzz::fuzz;
use linux_uapi::sock_filter;
use std::mem::{offset_of, size_of};
use std::sync::{Arc, LazyLock};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const CANARY: u64 = 0xdead_beef_cafe_f00d;

#[repr(C)]
#[derive(Copy, Clone, Debug, FromBytes, IntoBytes, KnownLayout, Immutable)]
struct FuzzPacket {
    len: u32,
    mark: u32,
    payload: [u8; 56],
}

#[repr(C)]
struct GuardedPacket<T> {
    pre_canary: u64,
    packet: T,
    post_canary: u64,
}

static SECCOMP_PACKET_TYPE: LazyLock<Type> = LazyLock::new(|| Type::PtrToMemory {
    id: MemoryId::new(),
    offset: 0.into(),
    buffer_size: size_of::<FuzzPacket>() as u64,
    origin: PointerOrigin::KernelReadOnly,
});

static SKB_STRUCT_PACKET_TYPE: LazyLock<Type> = LazyLock::new(|| {
    let descriptor = Arc::new(StructDescriptor {
        fields: vec![
            FieldDescriptor {
                offset: offset_of!(FuzzPacket, len),
                field_type: FieldType::Scalar { size: 4 },
            },
            FieldDescriptor {
                offset: offset_of!(FuzzPacket, mark),
                field_type: FieldType::Scalar { size: 4 },
            },
        ],
    });
    Type::PtrToStruct { id: MemoryId::new(), offset: 0.into(), descriptor }
});

struct StaticLenCbpfContext;

const STATIC_CBPF_CONFIG: CbpfConfig = CbpfConfig {
    len: CbpfLenInstruction::Static { len: size_of::<FuzzPacket>() as i32 },
    allow_msh: false,
};

impl BpfProgramContext for StaticLenCbpfContext {
    type RunContext<'a> = ();
    type Packet<'a> = &'a FuzzPacket;
    type Map = NoMap;
    const CBPF_CONFIG: &'static CbpfConfig = &STATIC_CBPF_CONFIG;
}

empty_static_helper_set!(StaticLenCbpfContext);

impl ProgramArgument for &'_ FuzzPacket {
    fn get_type() -> &'static Type {
        &SECCOMP_PACKET_TYPE
    }
}

#[repr(transparent)]
#[derive(Copy, Clone, Debug, IntoBytes, Immutable)]
struct SkbPacket(FuzzPacket);

struct ContextFieldLenCbpfContext;

const CONTEXT_FIELD_CBPF_CONFIG: CbpfConfig = CbpfConfig {
    len: CbpfLenInstruction::ContextField { offset: offset_of!(FuzzPacket, len) as i16 },
    allow_msh: true,
};

impl BpfProgramContext for ContextFieldLenCbpfContext {
    type RunContext<'a> = ();
    type Packet<'a> = &'a SkbPacket;
    type Map = NoMap;
    const CBPF_CONFIG: &'static CbpfConfig = &CONTEXT_FIELD_CBPF_CONFIG;
}

empty_static_helper_set!(ContextFieldLenCbpfContext);

impl ProgramArgument for &'_ SkbPacket {
    fn get_type() -> &'static Type {
        &SKB_STRUCT_PACKET_TYPE
    }
}

#[derive(Arbitrary, Debug)]
struct FuzzCbpfInput {
    use_context_field_len: bool,
    append_valid_ret: bool,
    ret_use_acc: bool,
    ret_imm: u32,
    raw_insns: Vec<(u16, u8, u8, u32)>,
    packet_len: u32,
    packet_mark: u32,
    packet_payload: [u8; 56],
}

#[fuzz]
fn fuzz_cbpf_to_ebpf(input: FuzzCbpfInput) {
    let mut filters: Vec<sock_filter> = input
        .raw_insns
        .into_iter()
        .take(512)
        .map(|(code, jt, jf, k)| sock_filter { code, jt, jf, k })
        .collect();

    if input.append_valid_ret {
        let code =
            if input.ret_use_acc { (BPF_RET | BPF_A) as u16 } else { (BPF_RET | BPF_K) as u16 };
        filters.push(sock_filter { code, jt: 0, jf: 0, k: input.ret_imm });
    }

    let packet = FuzzPacket {
        len: input.packet_len,
        mark: input.packet_mark,
        payload: input.packet_payload,
    };

    if input.use_context_field_len {
        let _ = convert_and_verify_cbpf(
            &filters,
            SKB_STRUCT_PACKET_TYPE.clone(),
            &CONTEXT_FIELD_CBPF_CONFIG,
        );
        if let Ok(program) = convert_and_link_cbpf::<ContextFieldLenCbpfContext>(&filters) {
            let guarded = GuardedPacket {
                pre_canary: CANARY,
                packet: SkbPacket(packet),
                post_canary: CANARY,
            };
            let _ = program.run(&mut (), &guarded.packet);
            assert_eq!(guarded.pre_canary, CANARY);
            assert_eq!(guarded.post_canary, CANARY);
        }
    } else {
        let _ = convert_and_verify_cbpf(&filters, SECCOMP_PACKET_TYPE.clone(), &STATIC_CBPF_CONFIG);
        if let Ok(program) = convert_and_link_cbpf::<StaticLenCbpfContext>(&filters) {
            let guarded = GuardedPacket { pre_canary: CANARY, packet, post_canary: CANARY };
            let _ = program.run(&mut (), &guarded.packet);
            assert_eq!(guarded.pre_canary, CANARY);
            assert_eq!(guarded.post_canary, CANARY);
        }
    }
}
