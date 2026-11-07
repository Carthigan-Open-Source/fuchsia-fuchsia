// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use ebpf::{
    BPF_EXIT, BPF_JMP, BpfValue, CallingContext, DataWidth, EbpfHelperImpl, EbpfInstruction,
    EbpfProgramContext, EbpfPtr, FieldDescriptor, FieldType, FromBpfValue,
    FunctionSignatureBuilder, HelperDefinition, HelperSet, MapFlags, MapReference, MapSchema,
    MapTypeFilter, MemoryId, MemoryParameterSize, NullVerifierLogger, Packet, ProgramArgument,
    StructDescriptor, Type, link_program, static_helper_set, verify_program,
};
use fuzz::fuzz;
use linux_uapi::bpf_map_type_BPF_MAP_TYPE_ARRAY;
use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, LazyLock};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const CANARY: u64 = 0x55aa_55aa_dead_c0de;
const MAP_VALUE_SIZE: usize = 32;
const MAP_MAX_ENTRIES: u32 = 4;
const READ_ONLY_INIT: u32 = 0x1357_2468;

#[repr(C)]
#[derive(Copy, Clone, Debug, FromBytes, IntoBytes, KnownLayout, Immutable)]
struct FuzzContextArg {
    read_only_field: u32,
    _pad0: u32,
    data: u64,
    data_end: u64,
    mutable_field: u32,
    _pad1: u32,
}

struct FuzzPacketPtr(*const FuzzContextArg);

impl FromBpfValue<()> for FuzzPacketPtr {
    unsafe fn from_bpf_value(_context: &mut (), v: BpfValue) -> Self {
        Self(v.as_ptr::<FuzzContextArg>())
    }
}

impl Packet for FuzzPacketPtr {
    fn load(&self, offset: i32, width: DataWidth) -> Option<BpfValue> {
        if offset < 0 {
            return None;
        }
        // SAFETY: `self.0` points to a valid `FuzzContextArg` live for the duration of `run()`.
        let arg = unsafe { &*self.0 };
        let len = arg.data_end.checked_sub(arg.data)? as usize;
        if len == 0 {
            return None;
        }
        // SAFETY: `data..data_end` points into our heap-allocated `packet_buf` slice.
        let slice = unsafe { std::slice::from_raw_parts(arg.data as *const u8, len) };
        let off = offset as usize;
        let sub = slice.get(off..)?;
        match width {
            DataWidth::U8 => u8::read_from_prefix(sub).ok().map(|(v, _)| v.into()),
            DataWidth::U16 => u16::read_from_prefix(sub).ok().map(|(v, _)| v.into()),
            DataWidth::U32 => u32::read_from_prefix(sub).ok().map(|(v, _)| v.into()),
            DataWidth::U64 => u64::read_from_prefix(sub).ok().map(|(v, _)| v.into()),
        }
    }
}

static FUZZ_ARG_TYPE: LazyLock<Type> = LazyLock::new(|| {
    let packet_mem_id = MemoryId::new();
    let descriptor = Arc::new(StructDescriptor {
        fields: vec![
            FieldDescriptor {
                offset: offset_of!(FuzzContextArg, read_only_field),
                field_type: FieldType::Scalar { size: 4 },
            },
            FieldDescriptor {
                offset: offset_of!(FuzzContextArg, data),
                field_type: FieldType::PtrToArray { is_32_bit: false, id: packet_mem_id.clone() },
            },
            FieldDescriptor {
                offset: offset_of!(FuzzContextArg, data_end),
                field_type: FieldType::PtrToEndArray { is_32_bit: false, id: packet_mem_id },
            },
            FieldDescriptor {
                offset: offset_of!(FuzzContextArg, mutable_field),
                field_type: FieldType::MutableScalar { size: 4 },
            },
        ],
    });
    Type::PtrToStruct { id: MemoryId::new(), offset: 0.into(), descriptor }
});

impl ProgramArgument for &'_ mut FuzzContextArg {
    fn get_type() -> &'static Type {
        &FUZZ_ARG_TYPE
    }
}

struct FuzzArrayMap {
    schema: MapSchema,
    pre_canary: u64,
    storage: Box<[[u8; MAP_VALUE_SIZE]; MAP_MAX_ENTRIES as usize]>,
    post_canary: u64,
}

impl FuzzArrayMap {
    fn new(init_byte: u8) -> Self {
        Self {
            schema: MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_ARRAY,
                key_size: 4,
                value_size: MAP_VALUE_SIZE as u32,
                max_entries: MAP_MAX_ENTRIES,
                flags: MapFlags::empty(),
            },
            pre_canary: CANARY,
            storage: Box::new([[init_byte; MAP_VALUE_SIZE]; MAP_MAX_ENTRIES as usize]),
            post_canary: CANARY,
        }
    }

    fn verify_canaries(&self) {
        assert_eq!(self.pre_canary, CANARY);
        assert_eq!(self.post_canary, CANARY);
    }
}

impl Drop for FuzzArrayMap {
    fn drop(&mut self) {
        self.verify_canaries();
    }
}

impl MapReference for FuzzArrayMap {
    fn schema(&self) -> &MapSchema {
        &self.schema
    }

    fn as_bpf_value(&self) -> BpfValue {
        BpfValue::from(self as *const Self)
    }

    fn get_data_ptr(&self) -> Option<BpfValue> {
        Some(BpfValue::from(self.storage.as_ptr() as *const u8))
    }
}

extern "C" fn helper_map_lookup(
    _ctx: &mut (),
    map: BpfValue,
    key: BpfValue,
    _a3: BpfValue,
    _a4: BpfValue,
    _a5: BpfValue,
) -> BpfValue {
    // SAFETY: Verifier guarantees `map` is a `ConstPtrToMap` (`*const FuzzArrayMap`) and `key`
    // points to at least 4 initialized readable bytes (`map.schema.key_size`).
    let (map_ref, index) = unsafe {
        let map_ref = &*map.as_ptr::<FuzzArrayMap>();
        let key_bytes = std::slice::from_raw_parts(key.as_ptr::<u8>(), 4);
        let idx = u32::from_ne_bytes([key_bytes[0], key_bytes[1], key_bytes[2], key_bytes[3]]);
        (map_ref, idx as usize)
    };
    if let Some(slot) = map_ref.storage.get(index) {
        BpfValue::from(slot.as_ptr())
    } else {
        BpfValue::from(0u64)
    }
}

extern "C" fn helper_read_mem(
    _ctx: &mut (),
    ptr: BpfValue,
    size: BpfValue,
    _a3: BpfValue,
    _a4: BpfValue,
    _a5: BpfValue,
) -> BpfValue {
    let len = size.as_usize();
    if len == 0 {
        return BpfValue::from(0u64);
    }
    // SAFETY: Verifier guarantees `ptr` points to at least `len` initialized readable bytes.
    let slice = unsafe { std::slice::from_raw_parts(ptr.as_ptr::<u8>(), len) };
    let mut acc = 0u64;
    for &b in slice {
        acc = acc.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    BpfValue::from(acc)
}

static HELPER_DEFS: LazyLock<HashMap<u32, &'static HelperDefinition>> = LazyLock::new(|| {
    let lookup_def = Box::leak(Box::new(HelperDefinition {
        index: 1,
        name: "map_lookup_elem",
        signature: FunctionSignatureBuilder {
            args: vec![
                Type::ConstPtrToMapParameter {
                    filter: MapTypeFilter::AllowList(&[bpf_map_type_BPF_MAP_TYPE_ARRAY]),
                    must_be_writable: false,
                },
                Type::MapKeyParameter { map_ptr_index: 0 },
            ],
            return_value: Type::NullOrParameter(Box::new(Type::MapValueParameter {
                map_ptr_index: 0,
            })),
            invalidate_array_bounds: false,
        }
        .build(),
    }));
    let read_def = Box::leak(Box::new(HelperDefinition {
        index: 2,
        name: "read_mem",
        signature: FunctionSignatureBuilder {
            args: vec![
                Type::MemoryParameter {
                    size: MemoryParameterSize::Reference { index: 1 },
                    input: true,
                    output: false,
                },
                Type::ScalarValueParameter,
            ],
            return_value: Type::UNKNOWN_SCALAR,
            invalidate_array_bounds: false,
        }
        .build(),
    }));
    let mut m = HashMap::new();
    m.insert(1, &*lookup_def);
    m.insert(2, &*read_def);
    m
});

struct FuzzEbpfContext;

impl EbpfProgramContext for FuzzEbpfContext {
    type RunContext<'a> = ();
    type Packet<'a> = FuzzPacketPtr;
    type Arg1<'a> = EbpfPtr<'a, FuzzContextArg>;
    type Arg2<'a> = ();
    type Arg3<'a> = ();
    type Arg4<'a> = ();
    type Arg5<'a> = ();
    type Map = FuzzArrayMap;
}

static_helper_set!(
    FuzzEbpfContext,
    HelperSet::new([
        (1, EbpfHelperImpl::<FuzzEbpfContext>(helper_map_lookup)),
        (2, EbpfHelperImpl::<FuzzEbpfContext>(helper_read_mem)),
    ])
);

#[derive(Arbitrary, Debug)]
struct FuzzEbpfInput {
    normalize_regs: bool,
    append_exit: bool,
    allow_ptr_leaks: bool,
    init_map_byte: u8,
    mutable_init: u32,
    packet_bytes: Vec<u8>,
    raw_insns: Vec<u64>,
}

#[fuzz]
fn fuzz_ebpf_verifier(input: FuzzEbpfInput) {
    let mut code: Vec<EbpfInstruction> = input
        .raw_insns
        .into_iter()
        .take(96)
        .map(|raw| {
            let mut insn = EbpfInstruction::from(raw);
            if input.normalize_regs {
                insn.set_dst_reg(insn.dst_reg() % 11);
                insn.set_src_reg(insn.src_reg() % 11);
            }
            insn
        })
        .collect();

    if input.append_exit {
        code.push(EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0));
    }

    let map = FuzzArrayMap::new(input.init_map_byte);
    let calling_context = CallingContext {
        maps: vec![*map.schema()],
        helpers: HELPER_DEFS.clone(),
        args: vec![FUZZ_ARG_TYPE.clone()],
        packet_type: Some(FUZZ_ARG_TYPE.clone()),
        allow_ptr_leaks: input.allow_ptr_leaks,
    };

    let Ok(verified) = verify_program(code, calling_context, &mut NullVerifierLogger) else {
        return;
    };

    let maps = vec![map];
    let Ok(program) = link_program::<FuzzEbpfContext>(&verified, maps) else {
        return;
    };

    let mut packet_buf: Vec<u8> = input.packet_bytes.into_iter().take(256).collect();
    let ptr_range = packet_buf.as_mut_ptr_range();

    #[repr(C)]
    struct GuardedArg {
        pre: u64,
        arg: FuzzContextArg,
        post: u64,
    }

    let mut guarded = GuardedArg {
        pre: CANARY,
        arg: FuzzContextArg {
            read_only_field: READ_ONLY_INIT,
            _pad0: 0,
            data: ptr_range.start as u64,
            data_end: ptr_range.end as u64,
            mutable_field: input.mutable_init,
            _pad1: 0,
        },
        post: CANARY,
    };

    let _ = program.run_with_1_argument(&mut (), EbpfPtr::from(&mut guarded.arg));
    drop(program);

    assert_eq!(guarded.pre, CANARY);
    assert_eq!(guarded.post, CANARY);
    assert_eq!(guarded.arg.read_only_field, READ_ONLY_INIT);
    assert_eq!(guarded.arg.data, ptr_range.start as u64);
    assert_eq!(guarded.arg.data_end, ptr_range.end as u64);
}
