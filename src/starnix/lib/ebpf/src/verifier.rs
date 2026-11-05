// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![allow(unused_variables)]

use crate::scalar_value::{ScalarValueData, U32Range, U32ScalarValueData, U64Range};
use crate::visitor::{BpfVisitor, ProgramCounter, Register, Source};
use crate::{
    ARGUMENT_COUNT, BPF_ATOMIC, BPF_CALL, BPF_CLS_MASK, BPF_CMPXCHG, BPF_DW, BPF_EXIT, BPF_JA,
    BPF_JMP, BPF_JMP32, BPF_LDDW, BPF_MAX_INSTS, BPF_PSEUDO_MAP_IDX, BPF_PSEUDO_MAP_IDX_VALUE,
    BPF_STACK_SIZE, BPF_STX, BPF_SUB_OP_MASK, BPF_W, DataWidth, EbpfInstruction,
    GENERAL_REGISTER_COUNT, MapFlags, MapSchema, REGISTER_COUNT, VerifierError, VerifierErrorKind,
};
use byteorder::{BigEndian, ByteOrder, LittleEndian, NativeEndian};
use linux_uapi::{bpf_map_type, bpf_map_type_BPF_MAP_TYPE_ARRAY};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use zerocopy::IntoBytes;

const U32_MAX: u64 = u32::MAX as u64;
/// Maximum allowed offset for `PtrToArray` (packet) pointers.
///
/// Soundness only requires bounding offsets enough to prevent 64-bit pointer
/// wraparound at runtime before comparing against `data_end`, so this limit
/// could potentially be much larger; `0xffff` (64 KiB - 1) is chosen to match
/// Linux's `MAX_PACKET_OFF`.
const MAX_PACKET_OFFSET: u64 = 0xffff;

/// A trait to receive the log from the verifier.
pub trait VerifierLogger {
    /// Returns whether logging is currently enabled and can accept output.
    ///
    /// Verifiers check this before evaluating log messages or formatting strings.
    fn is_enabled(&self) -> bool {
        true
    }

    /// Log a line. The line is always a correct encoded ASCII string.
    fn log(&mut self, line: &[u8]);
}

/// A `VerifierLogger` that drops all its content.
pub struct NullVerifierLogger;

impl VerifierLogger for NullVerifierLogger {
    fn is_enabled(&self) -> bool {
        false
    }

    fn log(&mut self, line: &[u8]) {
        debug_assert!(line.is_ascii());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluLogOp {
    Add32,
    Add64,
    And32,
    And64,
    Arsh32,
    Arsh64,
    Div32,
    Div64,
    Lsh32,
    Lsh64,
    Mod32,
    Mod64,
    Mov32,
    Mov64,
    Mul32,
    Mul64,
    Or32,
    Or64,
    Rsh32,
    Rsh64,
    Sub32,
    Sub64,
    Xor32,
    Xor64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JmpLogOp {
    Jeq32,
    Jeq64,
    Jne32,
    Jne64,
    Jge32,
    Jge64,
    Jgt32,
    Jgt64,
    Jle32,
    Jle64,
    Jlt32,
    Jlt64,
    Jsge32,
    Jsge64,
    Jsgt32,
    Jsgt64,
    Jsle32,
    Jsle64,
    Jslt32,
    Jslt64,
    Jset32,
    Jset64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicLogOp {
    Add32,
    Add64,
    And32,
    And64,
    Or32,
    Or64,
    Xor32,
    Xor64,
    Xchg32,
    Xchg64,
    Cmpxchg32,
    Cmpxchg64,
}

/// Format-free structured log events emitted by the core verifier.
#[derive(Copy, Debug)]
pub enum VerifierLogEvent {
    Alu { op: AluLogOp, dst: Register, src: Source },
    Neg { is_32: bool, dst: Register },
    Endian { to_be: bool, width: DataWidth, dst: Register },
    Call { index: u32 },
    Exit,
    Jump { offset: i16 },
    CondJump { op: JmpLogOp, dst: Register, src: Source, offset: i16 },
    Atomic { op: AtomicLogOp, fetch: bool, dst: Register, offset: i16, src: Register },
    Load { width: DataWidth, dst: Register, src: Register, offset: i16 },
    LddwImm { dst: Register, value: u64 },
    LddwMapByIndex { dst: Register, map_index: u32 },
    LddwMapValueByIndex { dst: Register, map_index: u32, offset: u32 },
    LoadFromPacket { width: DataWidth, offset: i32, register_offset: Option<Register> },
    StoreReg { width: DataWidth, dst: Register, offset: i16, src: Register },
    StoreImm { width: DataWidth, dst: Register, offset: i16, value: u64 },
}

impl Clone for VerifierLogEvent {
    fn clone(&self) -> Self {
        *self
    }
}

impl PartialEq for VerifierLogEvent {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Alu { op: o1, dst: d1, src: s1 }, Self::Alu { op: o2, dst: d2, src: s2 }) => {
                o1 == o2 && d1 == d2 && s1 == s2
            }
            (Self::Neg { is_32: b1, dst: d1 }, Self::Neg { is_32: b2, dst: d2 }) => {
                b1 == b2 && d1 == d2
            }
            (
                Self::Endian { to_be: b1, width: w1, dst: d1 },
                Self::Endian { to_be: b2, width: w2, dst: d2 },
            ) => b1 == b2 && w1 == w2 && d1 == d2,
            (Self::Call { index: i1 }, Self::Call { index: i2 }) => i1 == i2,
            (Self::Exit, Self::Exit) => true,
            (Self::Jump { offset: o1 }, Self::Jump { offset: o2 }) => o1 == o2,
            (
                Self::CondJump { op: o1, dst: d1, src: s1, offset: off1 },
                Self::CondJump { op: o2, dst: d2, src: s2, offset: off2 },
            ) => o1 == o2 && d1 == d2 && s1 == s2 && off1 == off2,
            (
                Self::Atomic { op: o1, fetch: f1, dst: d1, offset: off1, src: s1 },
                Self::Atomic { op: o2, fetch: f2, dst: d2, offset: off2, src: s2 },
            ) => o1 == o2 && f1 == f2 && d1 == d2 && off1 == off2 && s1 == s2,
            (
                Self::Load { width: w1, dst: d1, src: s1, offset: off1 },
                Self::Load { width: w2, dst: d2, src: s2, offset: off2 },
            ) => w1 == w2 && d1 == d2 && s1 == s2 && off1 == off2,
            (Self::LddwImm { dst: d1, value: v1 }, Self::LddwImm { dst: d2, value: v2 }) => {
                d1 == d2 && v1 == v2
            }
            (
                Self::LddwMapByIndex { dst: d1, map_index: m1 },
                Self::LddwMapByIndex { dst: d2, map_index: m2 },
            ) => d1 == d2 && m1 == m2,
            (
                Self::LddwMapValueByIndex { dst: d1, map_index: m1, offset: off1 },
                Self::LddwMapValueByIndex { dst: d2, map_index: m2, offset: off2 },
            ) => d1 == d2 && m1 == m2 && off1 == off2,
            (
                Self::LoadFromPacket { width: w1, offset: off1, register_offset: r1 },
                Self::LoadFromPacket { width: w2, offset: off2, register_offset: r2 },
            ) => {
                w1 == w2
                    && off1 == off2
                    && match (r1, r2) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => true,
                        _ => false,
                    }
            }
            (
                Self::StoreReg { width: w1, dst: d1, offset: off1, src: s1 },
                Self::StoreReg { width: w2, dst: d2, offset: off2, src: s2 },
            ) => w1 == w2 && d1 == d2 && off1 == off2 && s1 == s2,
            (
                Self::StoreImm { width: w1, dst: d1, offset: off1, value: v1 },
                Self::StoreImm { width: w2, dst: d2, offset: off2, value: v2 },
            ) => w1 == w2 && d1 == d2 && off1 == off2 && v1 == v2,
            _ => false,
        }
    }
}

impl Eq for VerifierLogEvent {}

/// Structured logger interface for the core eBPF verifier.
pub trait CoreVerifierLogger {
    fn is_enabled(&self) -> bool {
        true
    }

    fn log_instruction(&mut self, pc: ProgramCounter, opcode: u8, event: VerifierLogEvent);

    fn log_error(&mut self, error: &VerifierError);
}

/// A `CoreVerifierLogger` that drops all log events.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NullCoreVerifierLogger;

impl CoreVerifierLogger for NullCoreVerifierLogger {
    fn is_enabled(&self) -> bool {
        false
    }

    fn log_instruction(&mut self, _pc: ProgramCounter, _opcode: u8, _event: VerifierLogEvent) {}

    fn log_error(&mut self, _error: &VerifierError) {}
}

fn alu_op_str(op: AluLogOp) -> &'static str {
    match op {
        AluLogOp::Add32 => "add32",
        AluLogOp::Add64 => "add",
        AluLogOp::And32 => "and32",
        AluLogOp::And64 => "and",
        AluLogOp::Arsh32 => "arsh32",
        AluLogOp::Arsh64 => "arsh",
        AluLogOp::Div32 => "div32",
        AluLogOp::Div64 => "div",
        AluLogOp::Lsh32 => "lsh32",
        AluLogOp::Lsh64 => "lsh",
        AluLogOp::Mod32 => "mod32",
        AluLogOp::Mod64 => "mod",
        AluLogOp::Mov32 => "mov32",
        AluLogOp::Mov64 => "mov",
        AluLogOp::Mul32 => "mul32",
        AluLogOp::Mul64 => "mul",
        AluLogOp::Or32 => "or32",
        AluLogOp::Or64 => "or",
        AluLogOp::Rsh32 => "rsh32",
        AluLogOp::Rsh64 => "rsh",
        AluLogOp::Sub32 => "sub32",
        AluLogOp::Sub64 => "sub",
        AluLogOp::Xor32 => "xor32",
        AluLogOp::Xor64 => "xor",
    }
}

fn jmp_op_str(op: JmpLogOp) -> &'static str {
    match op {
        JmpLogOp::Jeq32 => "jeq32",
        JmpLogOp::Jeq64 => "jeq",
        JmpLogOp::Jne32 => "jne32",
        JmpLogOp::Jne64 => "jne",
        JmpLogOp::Jge32 => "jge32",
        JmpLogOp::Jge64 => "jge",
        JmpLogOp::Jgt32 => "jgt32",
        JmpLogOp::Jgt64 => "jgt",
        JmpLogOp::Jle32 => "jle32",
        JmpLogOp::Jle64 => "jle",
        JmpLogOp::Jlt32 => "jlt32",
        JmpLogOp::Jlt64 => "jlt",
        JmpLogOp::Jsge32 => "jsge32",
        JmpLogOp::Jsge64 => "jsge",
        JmpLogOp::Jsgt32 => "jsgt32",
        JmpLogOp::Jsgt64 => "jsgt",
        JmpLogOp::Jsle32 => "jsle32",
        JmpLogOp::Jsle64 => "jsle",
        JmpLogOp::Jslt32 => "jslt32",
        JmpLogOp::Jslt64 => "jslt",
        JmpLogOp::Jset32 => "jset32",
        JmpLogOp::Jset64 => "jset",
    }
}

fn atomic_op_str(op: AtomicLogOp) -> &'static str {
    match op {
        AtomicLogOp::Add32 => "add32",
        AtomicLogOp::Add64 => "add",
        AtomicLogOp::And32 => "and32",
        AtomicLogOp::And64 => "and",
        AtomicLogOp::Or32 => "or32",
        AtomicLogOp::Or64 => "or",
        AtomicLogOp::Xor32 => "xor32",
        AtomicLogOp::Xor64 => "xor",
        AtomicLogOp::Xchg32 => "xchg32",
        AtomicLogOp::Xchg64 => "xchg",
        AtomicLogOp::Cmpxchg32 => "cmpxchg32",
        AtomicLogOp::Cmpxchg64 => "cmpxchg",
    }
}

struct VerifierLoggerAdapter<'a> {
    inner: &'a mut dyn VerifierLogger,
}

impl CoreVerifierLogger for VerifierLoggerAdapter<'_> {
    fn is_enabled(&self) -> bool {
        self.inner.is_enabled()
    }

    fn log_instruction(&mut self, pc: ProgramCounter, opcode: u8, event: VerifierLogEvent) {
        if !self.inner.is_enabled() {
            return;
        }
        let body = match event {
            VerifierLogEvent::Alu { op, dst, src } => {
                format!("{} {}, {}", alu_op_str(op), display_register(dst), display_source(src))
            }
            VerifierLogEvent::Neg { is_32, dst } => {
                format!("{} {}", if is_32 { "neg32" } else { "neg" }, display_register(dst))
            }
            VerifierLogEvent::Endian { to_be, width, dst } => {
                format!(
                    "{}{} {}",
                    if to_be { "be" } else { "le" },
                    width.bits(),
                    display_register(dst)
                )
            }
            VerifierLogEvent::Call { index } => format!("call 0x{index:x}"),
            VerifierLogEvent::Exit => "exit".to_string(),
            VerifierLogEvent::Jump { offset } => format!("ja {offset}"),
            VerifierLogEvent::CondJump { op, dst, src, offset } => {
                format!(
                    "{} {}, {}, {}",
                    jmp_op_str(op),
                    display_register(dst),
                    display_source(src),
                    print_jump_offset(offset)
                )
            }
            VerifierLogEvent::Atomic { op, fetch, dst, offset, src } => {
                format!(
                    "lock {}{} [{}{}], {}",
                    if fetch { "fetch " } else { "" },
                    atomic_op_str(op),
                    display_register(dst),
                    print_offset(offset),
                    display_register(src)
                )
            }
            VerifierLogEvent::Load { width, dst, src, offset } => {
                format!(
                    "ldx{} {}, [{}{}]",
                    width.str(),
                    display_register(dst),
                    display_register(src),
                    print_offset(offset)
                )
            }
            VerifierLogEvent::LddwImm { dst, value } => {
                format!("lddw {}, 0x{value:x}", display_register(dst))
            }
            VerifierLogEvent::LddwMapByIndex { dst, map_index } => {
                format!("lddw {}, map_by_index({map_index:x})", display_register(dst))
            }
            VerifierLogEvent::LddwMapValueByIndex { dst, map_index, offset } => {
                format!(
                    "lddw {}, map_value_by_index({map_index:x})+{offset}",
                    display_register(dst)
                )
            }
            VerifierLogEvent::LoadFromPacket { width, offset, register_offset } => {
                match register_offset {
                    Some(reg) => {
                        format!(
                            "ldp{} {}{}",
                            width.str(),
                            display_register(reg),
                            print_offset(offset)
                        )
                    }
                    None => format!("ldp{} {}", width.str(), print_offset(offset)),
                }
            }
            VerifierLogEvent::StoreReg { width, dst, offset, src } => {
                format!(
                    "stx{} [{}{}], {}",
                    width.str(),
                    display_register(dst),
                    print_offset(offset),
                    display_register(src)
                )
            }
            VerifierLogEvent::StoreImm { width, dst, offset, value } => {
                format!(
                    "st{} [{}{}], 0x{value:x}",
                    width.str(),
                    display_register(dst),
                    print_offset(offset)
                )
            }
        };
        let line = format!("{pc}: ({opcode:02x}) {body}");
        self.inner.log(line.as_bytes());
    }

    fn log_error(&mut self, error: &VerifierError) {
        self.inner.log(error.to_string().as_bytes());
    }
}

/// An identifier for a memory buffer accessible by an ebpf program. The identifiers are built as a
/// chain of unique identifier so that a buffer can contain multiple pointers to the same type and
/// the verifier can distinguish between the different instances.
/// The namespace of a `MemoryId`, used to prevent collisions between different
/// sources of identifiers.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug, Ord, PartialOrd)]
pub enum Namespace {
    /// For static structure identifiers (e.g., `SkBuff`, `BpfSock`) defined in `program_type.rs`.
    Hardcoded,
    /// For IDs generated by `MemoryId::new()` using the global counter.
    Generated,
    /// For IDs generated by `VerificationContext::next_id()` using the local counter.
    Verification,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Ord, PartialOrd)]
pub struct MemoryId {
    namespace: Namespace,
    id: u64,
    parent: Option<Arc<MemoryId>>,
}

impl MemoryId {
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl From<u64> for MemoryId {
    fn from(id: u64) -> Self {
        Self { namespace: Namespace::Hardcoded, id, parent: None }
    }
}

/// A counter that allows to generate new ids for parameters. The namespace is the same as for id
/// generated for types while verifying an ebpf program. Because different sources of identifiers
/// use different namespaces, this counter can start at 0.
static BPF_TYPE_IDENTIFIER_COUNTER: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

impl MemoryId {
    /// Build a `MemoryId` from a raw u64.
    ///
    /// This is supposed to be used by the `ebpf_api` crate to build static identifiers (e.g.
    /// for hardcoded program contexts like `SkBuff`), but not elsewhere.
    pub const fn from_raw(id: u64) -> MemoryId {
        Self { namespace: Namespace::Hardcoded, id, parent: None }
    }

    pub fn new() -> MemoryId {
        Self {
            namespace: Namespace::Generated,
            id: BPF_TYPE_IDENTIFIER_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            parent: None,
        }
    }

    /// Build a new id such that `other` is prepended to the chain of parent of `self`.
    fn prepended(&self, other: MemoryId) -> Self {
        match &self.parent {
            None => {
                MemoryId { namespace: self.namespace, id: self.id, parent: Some(Arc::new(other)) }
            }
            Some(parent) => MemoryId {
                namespace: self.namespace,
                id: self.id,
                parent: Some(Arc::new(parent.prepended(other))),
            },
        }
    }

    /// Returns whether the parent of `self` is `parent`
    fn has_parent(&self, parent: &MemoryId) -> bool {
        match &self.parent {
            None => false,
            Some(p) => p.as_ref() == parent,
        }
    }

    /// Returns whether `self` and `other` represent the same type. This is true if both have the
    /// same id and if they both have parent, parents must also match.
    fn matches(&self, other: &MemoryId) -> bool {
        if self.namespace != other.namespace || self.id != other.id {
            return false;
        };
        match (&self.parent, &other.parent) {
            (Some(p1), Some(p2)) => p1.matches(p2.as_ref()),
            _ => true,
        }
    }
}

/// The type of a field in a struct pointed by `Type::PtrToStruct`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FieldType {
    /// Read-only scalar value.
    Scalar { size: usize },

    /// Mutable scalar value.
    MutableScalar { size: usize },

    /// A pointer to the kernel memory. The full buffer is `buffer_size` bytes long.
    PtrToMemory { is_32_bit: bool, id: MemoryId, buffer_size: usize },

    /// A nullable pointer to the kernel memory. The full buffer is `buffer_size` bytes long.
    NullablePtrToMemory { is_32_bit: bool, id: MemoryId, buffer_size: usize },

    /// A pointer to the kernel memory. The full buffer size is determined by an instance of
    /// `PtrToEndArray` with the same `id`.
    PtrToArray { is_32_bit: bool, id: MemoryId },

    /// A pointer to the kernel memory that represents the first non accessible byte of a
    /// `PtrToArray` with the same `id`.
    PtrToEndArray { is_32_bit: bool, id: MemoryId },
}

/// Definition of a field in a `Type::PtrToStruct`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDescriptor {
    /// The offset at which the field is located.
    pub offset: usize,

    /// The type of the pointed memory. Currently the verifier supports only `PtrToArray`,
    /// `PtrToStruct`, `PtrToEndArray` and `ScalarValue`.
    pub field_type: FieldType,
}

impl FieldDescriptor {
    fn size(&self) -> usize {
        match self.field_type {
            FieldType::Scalar { size } | FieldType::MutableScalar { size } => size,
            FieldType::PtrToMemory { is_32_bit, .. }
            | FieldType::NullablePtrToMemory { is_32_bit, .. }
            | FieldType::PtrToArray { is_32_bit, .. }
            | FieldType::PtrToEndArray { is_32_bit, .. } => {
                if is_32_bit {
                    4
                } else {
                    8
                }
            }
        }
    }
}

/// The offset and width of a field in a struct.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Field {
    offset: i16,
    width: DataWidth,
}

impl Field {
    fn new(offset: i16, width: DataWidth) -> Self {
        Self { offset, width }
    }
}

/// Defines field layout in a struct pointed by `Type::PtrToStruct`.
#[derive(Debug, PartialEq, Eq, Default)]
pub struct StructDescriptor {
    /// The list of fields.
    pub fields: Vec<FieldDescriptor>,
}

impl StructDescriptor {
    /// Return true if `self` is a subtype of `super_struct`.
    fn is_subtype(&self, super_struct: &StructDescriptor) -> bool {
        // Check that `super_struct.fields` is a subset of `fields`.
        for super_field in super_struct.fields.iter() {
            if self.fields.iter().find(|field| *field == super_field).is_none() {
                return false;
            }
        }
        true
    }

    /// Finds the field type for load/store at the specified location. None is returned if the
    /// access is invalid and the program must be rejected.
    fn find_field(&self, base_offset: ScalarValueData, field: Field) -> Option<&FieldDescriptor> {
        // Struct accesses must use a statically known, naturally aligned offset because
        // context fields are remapped by static offset at link time.
        let offset = base_offset + field.offset;
        if !offset.is_known() {
            return None;
        }
        let offset = usize::try_from(offset.value).ok()?;
        let width_bytes = field.width.bytes();
        if !offset.is_multiple_of(width_bytes) {
            return None;
        }
        let field_desc =
            self.fields.iter().find(|f| f.offset <= offset && offset < f.offset + f.size())?;
        let is_valid_load = match field_desc.field_type {
            FieldType::Scalar { size } | FieldType::MutableScalar { size } => {
                // For scalars check that the access is within the bounds of the field.
                offset.checked_add(width_bytes)? <= field_desc.offset + size
            }
            FieldType::PtrToMemory { is_32_bit, .. }
            | FieldType::NullablePtrToMemory { is_32_bit, .. }
            | FieldType::PtrToArray { is_32_bit, .. }
            | FieldType::PtrToEndArray { is_32_bit, .. } => {
                let expected_width = if is_32_bit { DataWidth::U32 } else { DataWidth::U64 };
                // Pointer loads are expected to load the whole field.
                offset == field_desc.offset && field.width == expected_width
            }
        };

        is_valid_load.then_some(field_desc)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryParameterSize {
    /// The memory buffer have the given size.
    Value(u64),
    /// The memory buffer size is given by the parameter in the given index.
    Reference { index: u8 },
}

impl MemoryParameterSize {
    fn size(&self, context: &ComputationContext) -> Result<u64, VerifierErrorKind> {
        match self {
            Self::Value(size) => Ok(*size),
            Self::Reference { index } => {
                assert!(*index < ARGUMENT_COUNT);
                let size_type = context.reg(index + 1)?;
                match size_type {
                    Type::ScalarValue(data) if data.is_known() => Ok(data.value),
                    _ => Err(VerifierErrorKind::NonConstantBufferSize),
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapTypeFilter {
    AllowList(&'static [bpf_map_type]),
    DenyList(&'static [bpf_map_type]),
}

impl MapTypeFilter {
    pub fn is_allowed(&self, map_type: bpf_map_type) -> bool {
        match self {
            MapTypeFilter::AllowList(types) => types.contains(&map_type),
            MapTypeFilter::DenyList(types) => !types.contains(&map_type),
        }
    }
}

/// Indicates the origin and mutability of a memory buffer referenced by
/// `Type::PtrToMemory`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerOrigin {
    /// A pointer to a value in a read-only eBPF map (`BPF_F_RDONLY_PROG`).
    MapReadOnly,
    /// A pointer to a value in a writable eBPF map.
    MapWritable,
    /// A read-only pointer to kernel memory (e.g., packet payload in
    /// `sk_buff`).
    KernelReadOnly,
    /// A writable pointer to kernel memory.
    KernelWritable,
}

impl PointerOrigin {
    /// Returns true if the memory referenced by this pointer can be written to.
    pub fn is_writable(self) -> bool {
        match self {
            Self::MapWritable | Self::KernelWritable => true,
            Self::MapReadOnly | Self::KernelReadOnly => false,
        }
    }

    /// Returns true if the pointer points to an eBPF map value.
    pub fn is_map_value(self) -> bool {
        match self {
            Self::MapReadOnly | Self::MapWritable => true,
            Self::KernelReadOnly | Self::KernelWritable => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Type {
    /// A number.
    ScalarValue(ScalarValueData),
    /// A pointer to a map object.
    ConstPtrToMap { id: u64, schema: MapSchema },
    /// A pointer into the stack.
    PtrToStack { offset: StackOffset },
    /// A pointer to the kernel memory. The full buffer is `buffer_size` bytes long. The pointer is
    /// situated at `offset` from the start of the buffer.
    PtrToMemory { id: MemoryId, offset: ScalarValueData, buffer_size: u64, origin: PointerOrigin },
    /// A pointer to a struct with the specified `StructDescriptor`.
    PtrToStruct { id: MemoryId, offset: ScalarValueData, descriptor: Arc<StructDescriptor> },
    /// A pointer to the kernel memory. The full buffer size is determined by an instance of
    /// `PtrToEndArray` with the same `id`. The pointer is situadted at `offset` from the start of
    /// the buffer.
    PtrToArray { id: MemoryId, offset: ScalarValueData },
    /// A pointer to the kernel memory that represents the first non accessible byte of a
    /// `PtrToArray` with the same `id`.
    PtrToEndArray { id: MemoryId },
    /// A pointer that might be null and must be validated before being referenced.
    NullOr { id: MemoryId, inner: Arc<Type> },
    /// An object that must be passed to a method with an associated `ReleaseParameter` before the
    /// end of the program.
    Releasable { id: MemoryId, inner: Arc<Type> },
    /// A function parameter that must be a `ScalarValue` when called.
    ScalarValueParameter,
    /// A function parameter that must be a `ConstPtrToMap` when called.
    ConstPtrToMapParameter { filter: MapTypeFilter, must_be_writable: bool },
    /// A function parameter that must be a key of a map.
    MapKeyParameter {
        /// The index in the arguments list that contains a `ConstPtrToMap` for the map this key is
        /// associated with.
        map_ptr_index: u8,
    },
    /// A function parameter that must be a value of a map.
    MapValueParameter {
        /// The index in the arguments list that contains a `ConstPtrToMap` for the map this key is
        /// associated with.
        map_ptr_index: u8,
    },
    /// A function parameter that must be a pointer to memory.
    MemoryParameter {
        /// The index in the arguments list that contains a scalar value containing the size of the
        /// memory.
        size: MemoryParameterSize,
        /// Whether this memory is read by the function.
        input: bool,
        /// Whether this memory is written by the function.
        output: bool,
    },
    /// A function return value that is either null, or the given type.
    NullOrParameter(Box<Type>),
    /// A function parameter that must be a pointer to memory with the given id.
    StructParameter { id: MemoryId },
    /// The parameter should be the same as the specified argument passed to the program.
    ContextParameter { parameter_index: u8 },
    /// A function return value that must be passed to a method with an associated
    /// `ReleaseParameter` before the end of the program.
    ReleasableParameter { id: MemoryId, inner: Box<Type> },
    /// A function parameter that will release the value.
    ReleaseParameter { id: MemoryId },
    /// A function parameter that is not checked.
    AnyParameter,
}

/// Defines a partial ordering on `Type` instances, capturing the notion of how "broad"
/// a type is in terms of the set of potential values it represents.
///
/// The ordering is defined such that `t1 > t2` if a proof that an eBPF program terminates
/// in a state where a register or memory location has type `t1` is also a proof that
/// the program terminates in a state where that location has type `t2`.
///
/// In other words, a "broader" type represents a larger set of possible values, and
/// proving termination with a broader type implies termination with any narrower type.
///
/// Examples:
/// * `Type::ScalarValue(ScalarValueData({ unknown_mask: 0, .. }))` (a known scalar value) is less than
///   `Type::ScalarValue(ScalarValueData({ unknown_mask: u64::MAX, .. }))` (an unknown scalar value).
impl PartialOrd for Type {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // UNINITIALIZED is treated as the Top element (Greater than all other types).
        // If a path is proven safe when a register is UNINITIALIZED, it means the path
        // does not read that register. Consequently, it is safe to prune any state
        // that has a more specific type (like a pointer) in that register, because
        // the program will still not read it.
        match (self, other) {
            (Self::ScalarValue(data1), Self::ScalarValue(data2)) => data1.partial_cmp(data2),
            (Self::ScalarValue(data), _) => {
                (*data == ScalarValueData::UNINITIALIZED).then_some(Ordering::Greater)
            }
            (_, Self::ScalarValue(data)) => {
                (*data == ScalarValueData::UNINITIALIZED).then_some(Ordering::Less)
            }
            // If the values are equal, return the known result.
            _ if self == other => Some(Ordering::Equal),
            _ => None,
        }
    }
}

impl From<ScalarValueData> for Type {
    fn from(value: ScalarValueData) -> Self {
        Self::ScalarValue(value)
    }
}

impl From<u64> for Type {
    fn from(value: u64) -> Self {
        Self::ScalarValue(value.into())
    }
}

impl Default for Type {
    /// A new instance of `Type` where no bit has been written yet.
    fn default() -> Self {
        Self::UNINITIALIZED.clone()
    }
}

impl Type {
    /// An uninitialized value.
    pub const UNINITIALIZED: Self = Self::ScalarValue(ScalarValueData::UNINITIALIZED);

    /// A `Type` where the data is usable by userspace, but the value is not known by the verifier.
    pub const UNKNOWN_SCALAR: Self = Self::ScalarValue(ScalarValueData::UNKNOWN_WRITTEN);

    /// The mask associated with a data of size `width`.
    fn mask(width: DataWidth) -> u64 {
        if width == DataWidth::U64 { u64::MAX } else { (1 << width.bits()) - 1 }
    }

    /// Return the underlying `ScalarValueData` if `self` is a scalar with all bytes initialized.
    fn written_scalar(&self) -> Option<ScalarValueData> {
        match self {
            Self::ScalarValue(data) if data.is_fully_initialized() => Some(*data),
            _ => None,
        }
    }

    /// Return true if `self` is a scalar with all bytes initialized.
    fn is_written_scalar(&self) -> bool {
        self.written_scalar().is_some()
    }

    /// Return true if `self` has all bytes initialized.
    fn is_initialized(&self) -> bool {
        match self {
            Self::ScalarValue(data) => data.is_fully_initialized(),
            _ => true,
        }
    }

    /// Return true if `self` is a subtype of `super_type`.
    pub fn is_subtype(&self, super_type: &Type) -> bool {
        match (self, super_type) {
            // Anything can be used in place of an uninitialized value.
            (_, Self::ScalarValue(data)) if data.is_uninitialized() => true,

            (
                Self::PtrToStruct { id: id1, offset: offset1, descriptor: descriptor1 },
                Self::PtrToStruct { id: id2, offset: offset2, descriptor: descriptor2 },
            ) => id1 == id2 && offset1 <= offset2 && descriptor1.is_subtype(descriptor2),

            // Every type is a subtype of itself.
            (self_type, super_type) if self_type == super_type => true,

            _ => false,
        }
    }

    /// Return true is `self` is guaranteed to be non-zero
    pub fn is_non_zero(&self) -> bool {
        match self {
            Self::ScalarValue(d) => d.min() > 0,
            Self::PtrToStack { offset } => {
                offset.reg().is_fully_initialized() && offset.reg().max() <= (BPF_STACK_SIZE as u64)
            }
            Self::PtrToMemory { offset, buffer_size, .. } => {
                offset.is_fully_initialized() && offset.max() <= *buffer_size
            }
            Self::PtrToStruct { offset, .. } => offset.is_zero(),
            Self::Releasable { inner, .. } => inner.is_non_zero(),
            _ => false,
        }
    }

    fn inner(&self, context: &ComputationContext) -> Result<&Type, VerifierErrorKind> {
        match self {
            Self::Releasable { id, inner } => {
                if context.resources.contains(id) {
                    Ok(&inner)
                } else {
                    Err(VerifierErrorKind::UseAfterRelease)
                }
            }
            _ => Ok(self),
        }
    }

    /// Returns a copy of this pointer with its offset replaced by `offset`, looking through
    /// `Releasable` so that the resource stays tracked. Other types are returned unchanged.
    fn with_offset(&self, offset: ScalarValueData) -> Self {
        match self {
            Self::Releasable { id, inner } => {
                Self::Releasable { id: id.clone(), inner: Arc::new(inner.with_offset(offset)) }
            }
            Self::PtrToStack { .. } => Self::PtrToStack { offset: StackOffset(offset) },
            Self::PtrToMemory { id, buffer_size, origin, .. } => Self::PtrToMemory {
                id: id.clone(),
                offset,
                buffer_size: *buffer_size,
                origin: *origin,
            },
            Self::PtrToStruct { id, descriptor, .. } => {
                Self::PtrToStruct { id: id.clone(), offset, descriptor: descriptor.clone() }
            }
            Self::PtrToArray { id, .. } => Self::PtrToArray { id: id.clone(), offset },
            _ => self.clone(),
        }
    }

    fn constrain_equal_offsets(
        context: &mut ComputationContext,
        type1: &Self,
        type2: &Self,
        offset1: ScalarValueData,
        offset2: ScalarValueData,
    ) -> Result<(Self, Self), VerifierErrorKind> {
        // Both pointers share the same base, so they are equal iff their offsets are
        // equal. Constrain the offsets, and keep the rest of each type (including any
        // `Releasable` wrapper) so that neither pointer loses information.
        let (new_offset1, new_offset2) = Self::constraint(
            context,
            JumpType::Eq,
            JumpWidth::W64,
            Type::ScalarValue(offset1),
            Type::ScalarValue(offset2),
        )?;
        let offset1 = match new_offset1 {
            Type::ScalarValue(offset) => offset,
            _ => offset1,
        };
        let offset2 = match new_offset2 {
            Type::ScalarValue(offset) => offset,
            _ => offset2,
        };
        Ok((type1.with_offset(offset1), type2.with_offset(offset2)))
    }

    /// Constraints `type1` and `type2` for a conditional jump with the specified `jump_type` and
    /// `jump_width`.
    fn constraint(
        context: &mut ComputationContext,
        jump_type: JumpType,
        jump_width: JumpWidth,
        type1: Self,
        type2: Self,
    ) -> Result<(Self, Self), VerifierErrorKind> {
        let result = match (jump_width, jump_type, type1.inner(context)?, type2.inner(context)?) {
            (JumpWidth::W64, JumpType::Eq, Type::ScalarValue(data1), Type::ScalarValue(data2)) => {
                if data1.is_fully_initialized()
                    && data2.is_fully_initialized()
                    && data1.can_be_equal(*data2)
                {
                    let umin = std::cmp::max(data1.min(), data2.min());
                    let umax = std::cmp::min(data1.max(), data2.max());
                    let v = Type::ScalarValue(ScalarValueData::new(
                        data1.value | data2.value,
                        data1.unknown_mask & data2.unknown_mask,
                        0,
                        U64Range::new(umin, umax),
                    ));
                    (v.clone(), v)
                } else {
                    (type1, type2)
                }
            }
            (JumpWidth::W32, JumpType::Eq, Type::ScalarValue(data1), Type::ScalarValue(data2)) => {
                if data1.is_fully_initialized()
                    && data2.is_fully_initialized()
                    && U32ScalarValueData::from(*data1)
                        .can_be_equal(U32ScalarValueData::from(*data2))
                {
                    // Refine ranges only when both operands fit in 32 bits; a range
                    // straddling 2^32 can have low bits below its min, so refining would
                    // drop reachable values.
                    let both_fit_u32 = data1.max() <= U32_MAX && data2.max() <= U32_MAX;
                    let (urange1, urange2) = if both_fit_u32 {
                        let umin = std::cmp::max(data1.min(), data2.min());
                        let umax = std::cmp::min(data1.max(), data2.max());
                        let urange = U64Range::new(umin, umax);
                        (urange, urange)
                    } else {
                        (data1.urange, data2.urange)
                    };
                    let value1 = data1.value | (data2.value & U32_MAX);
                    let unknown_mask1 = data1.unknown_mask & (data2.unknown_mask | (U32_MAX << 32));
                    let value2 = data2.value | (data1.value & U32_MAX);
                    let unknown_mask2 = data2.unknown_mask & (data1.unknown_mask | (U32_MAX << 32));
                    if let (Some(s1), Some(s2)) = (
                        ScalarValueData::try_new(value1, unknown_mask1, 0, urange1),
                        ScalarValueData::try_new(value2, unknown_mask2, 0, urange2),
                    ) {
                        (Type::ScalarValue(s1), Type::ScalarValue(s2))
                    } else {
                        (type1, type2)
                    }
                } else {
                    (type1, type2)
                }
            }
            (
                JumpWidth::W64,
                JumpType::Eq | JumpType::Ge,
                Type::ScalarValue(data),
                Type::NullOr { id, inner },
            )
            | (
                JumpWidth::W64,
                JumpType::Eq | JumpType::Le,
                Type::NullOr { id, inner },
                Type::ScalarValue(data),
            ) if data.is_zero() => {
                inner.unregister_resource(context);
                context.set_null(id, true);
                let zero = Type::from(0);
                (zero.clone(), zero)
            }
            (JumpWidth::W64, jump_type, Type::NullOr { id, inner }, Type::ScalarValue(data))
                if jump_type.is_strict() && data.is_zero() =>
            {
                context.set_null(id, false);
                let inner = (**inner).clone();
                (inner, type2)
            }
            (JumpWidth::W64, jump_type, Type::ScalarValue(data), Type::NullOr { id, inner })
                if jump_type.is_strict() && data.is_zero() =>
            {
                context.set_null(id, false);
                let inner = (**inner).clone();
                (type1, inner)
            }

            (JumpWidth::W64, JumpType::Lt, Type::ScalarValue(lhs), Type::ScalarValue(rhs)) => {
                debug_assert!(lhs.min() < u64::MAX);
                debug_assert!(rhs.max() > 0);
                let new_max_lhs = std::cmp::min(lhs.max(), rhs.max() - 1);
                debug_assert!(lhs.min() <= new_max_lhs);
                let new_min_rhs = std::cmp::max(rhs.min(), lhs.min() + 1);
                debug_assert!(new_min_rhs <= rhs.max());
                let new_range_lhs = U64Range::new(lhs.min(), new_max_lhs);
                let new_range_rhs = U64Range::new(new_min_rhs, rhs.max());
                (lhs.update_range(new_range_lhs).into(), rhs.update_range(new_range_rhs).into())
            }
            (JumpWidth::W64, JumpType::Gt, Type::ScalarValue(lhs), Type::ScalarValue(rhs)) => {
                debug_assert!(rhs.min() < u64::MAX);
                debug_assert!(lhs.max() > 0);
                let new_min_lhs = std::cmp::max(lhs.min(), rhs.min() + 1);
                debug_assert!(new_min_lhs <= lhs.max());
                let new_max_rhs = std::cmp::min(rhs.max(), lhs.max() - 1);
                debug_assert!(rhs.min() <= new_max_rhs);
                let new_range_lhs = U64Range::new(new_min_lhs, lhs.max());
                let new_range_rhs = U64Range::new(rhs.min(), new_max_rhs);
                (lhs.update_range(new_range_lhs).into(), rhs.update_range(new_range_rhs).into())
            }

            (JumpWidth::W64, JumpType::Le, Type::ScalarValue(lhs), Type::ScalarValue(rhs)) => {
                let new_max_lhs = std::cmp::min(lhs.max(), rhs.max());
                debug_assert!(lhs.min() <= new_max_lhs);
                let new_min_rhs = std::cmp::max(rhs.min(), lhs.min());
                debug_assert!(new_min_rhs <= rhs.max());
                let new_range_lhs = U64Range::new(lhs.min(), new_max_lhs);
                let new_range_rhs = U64Range::new(new_min_rhs, rhs.max());
                (lhs.update_range(new_range_lhs).into(), rhs.update_range(new_range_rhs).into())
            }
            (JumpWidth::W64, JumpType::Ge, Type::ScalarValue(lhs), Type::ScalarValue(rhs)) => {
                let new_min_lhs = std::cmp::max(lhs.min(), rhs.min());
                debug_assert!(new_min_lhs <= lhs.max());
                let new_max_rhs = std::cmp::min(rhs.max(), lhs.max());
                debug_assert!(rhs.min() <= new_max_rhs);
                let new_range_lhs = U64Range::new(new_min_lhs, lhs.max());
                let new_range_rhs = U64Range::new(rhs.min(), new_max_rhs);
                (lhs.update_range(new_range_lhs).into(), rhs.update_range(new_range_rhs).into())
            }

            (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToArray { id: id1, offset },
                Type::PtrToEndArray { id: id2 },
            )
            | (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToEndArray { id: id1 },
                Type::PtrToArray { id: id2, offset },
            )
            | (
                JumpWidth::W64,
                JumpType::Le,
                Type::PtrToArray { id: id1, offset },
                Type::PtrToEndArray { id: id2 },
            )
            | (
                JumpWidth::W64,
                JumpType::Ge,
                Type::PtrToEndArray { id: id1 },
                Type::PtrToArray { id: id2, offset },
            ) if id1 == id2 => {
                context.update_array_bounds(id1.clone(), *offset);
                (type1, type2)
            }
            (
                JumpWidth::W64,
                JumpType::Lt,
                Type::PtrToArray { id: id1, offset },
                Type::PtrToEndArray { id: id2 },
            )
            | (
                JumpWidth::W64,
                JumpType::Gt,
                Type::PtrToEndArray { id: id1 },
                Type::PtrToArray { id: id2, offset },
            ) if id1 == id2 => {
                let bound =
                    offset.checked_add_u64(1).ok_or(VerifierErrorKind::PointerOffsetOverflow)?;
                context.update_array_bounds(id1.clone(), bound);
                (type1, type2)
            }
            (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToStack { offset: StackOffset(offset1) },
                Type::PtrToStack { offset: StackOffset(offset2) },
            ) => Self::constrain_equal_offsets(context, &type1, &type2, *offset1, *offset2)?,
            (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToMemory { id: id1, offset: offset1, .. },
                Type::PtrToMemory { id: id2, offset: offset2, .. },
            )
            | (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToStruct { id: id1, offset: offset1, .. },
                Type::PtrToStruct { id: id2, offset: offset2, .. },
            )
            | (
                JumpWidth::W64,
                JumpType::Eq,
                Type::PtrToArray { id: id1, offset: offset1 },
                Type::PtrToArray { id: id2, offset: offset2 },
            ) if id1 == id2 => {
                Self::constrain_equal_offsets(context, &type1, &type2, *offset1, *offset2)?
            }
            _ => (type1, type2),
        };
        Ok(result)
    }

    fn match_parameter_type(
        &self,
        verification_context: &VerificationContext,
        context: &ComputationContext,
        helper_name: &str,
        parameter_type: &Type,
        index: usize,
        next: &mut ComputationContext,
    ) -> Result<(), VerifierErrorKind> {
        match (parameter_type, self) {
            (Type::NullOrParameter(t), Type::ScalarValue(data))
                if data.is_known() && data.value == 0 =>
            {
                Ok(())
            }
            (Type::NullOrParameter(t), _) => self.match_parameter_type(
                verification_context,
                context,
                helper_name,
                t,
                index,
                next,
            ),
            (Type::ScalarValueParameter, Type::ScalarValue(data))
                if data.is_fully_initialized() =>
            {
                Ok(())
            }
            (
                Type::ConstPtrToMapParameter { filter, must_be_writable },
                Type::ConstPtrToMap { schema, .. },
            ) => {
                if *must_be_writable && schema.flags.contains(MapFlags::ProgReadOnly) {
                    return Err(VerifierErrorKind::WriteToReadOnlyMap);
                }
                let map_type = schema.map_type;
                if !filter.is_allowed(map_type) {
                    return Err(VerifierErrorKind::InvalidMapTypeForHelper(map_type));
                }
                Ok(())
            }
            (
                Type::MapKeyParameter { map_ptr_index },
                Type::PtrToMemory { offset, buffer_size, .. },
            ) => {
                let schema = context.get_map_schema(*map_ptr_index)?;
                context.check_memory_access(*offset, *buffer_size, 0, schema.key_size as usize)
            }
            (Type::MapKeyParameter { map_ptr_index }, Type::PtrToStack { offset }) => {
                let schema = context.get_map_schema(*map_ptr_index)?;
                context.stack.read_data_ptr(*offset, schema.key_size as u64)
            }
            (
                Type::MapValueParameter { map_ptr_index },
                Type::PtrToMemory { offset, buffer_size, .. },
            ) => {
                let schema = context.get_map_schema(*map_ptr_index)?;
                context.check_memory_access(*offset, *buffer_size, 0, schema.value_size as usize)
            }
            (Type::MapValueParameter { map_ptr_index }, Type::PtrToStack { offset }) => {
                let schema = context.get_map_schema(*map_ptr_index)?;
                context.stack.read_data_ptr(*offset, schema.value_size as u64)
            }
            (
                Type::MemoryParameter { size, output, .. },
                Type::PtrToMemory { offset, buffer_size, origin, .. },
            ) => {
                if *output && !origin.is_writable() {
                    return Err(VerifierErrorKind::WriteToReadOnlyMemory);
                }
                let expected_size = size.size(context)?;
                let offset_max = offset.max();
                if offset_max > *buffer_size || offset_max == u64::MAX {
                    return Err(VerifierErrorKind::OutOfBoundsMemoryAccess);
                }
                let size_left = *buffer_size - offset_max;
                if expected_size > size_left || expected_size == u64::MAX {
                    return Err(VerifierErrorKind::OutOfBoundsMemoryAccess);
                }
                Ok(())
            }

            (Type::MemoryParameter { size, input, output }, Type::PtrToStack { offset }) => {
                let size = size.size(context)?;
                if size > BPF_STACK_SIZE as u64 {
                    return Err(VerifierErrorKind::OutOfBoundsMemoryAccess);
                }
                offset.check_valid_offset()?;
                let buffer_end = offset.add(size);
                if !buffer_end.is_within_stack() {
                    Err(VerifierErrorKind::OutOfBoundsMemoryAccess)
                } else {
                    if *output {
                        next.stack.write_data_ptr(*offset, size)?;
                    }
                    if *input {
                        context.stack.read_data_ptr(*offset, size)?;
                    }
                    Ok(())
                }
            }
            (
                Type::StructParameter { id: id1 },
                Type::PtrToMemory { id: id2, offset, .. }
                | Type::PtrToStruct { id: id2, offset, .. },
            ) if offset.is_zero() && id1.matches(id2) => Ok(()),
            (
                Type::ReleasableParameter { id: id1, inner: inner1 },
                Type::Releasable { id: id2, inner: inner2 },
            ) if id2.has_parent(id1) => {
                if next.resources.contains(id2) {
                    inner2.match_parameter_type(
                        verification_context,
                        context,
                        helper_name,
                        inner1,
                        index,
                        next,
                    )
                } else {
                    Err(VerifierErrorKind::UseAfterRelease)
                }
            }
            (Type::ContextParameter { parameter_index }, arg_type) => {
                let _ = arg_type.inner(next)?;
                if verification_context.calling_context.args.get(*parameter_index as usize)
                    == Some(arg_type)
                {
                    Ok(())
                } else {
                    Err(VerifierErrorKind::ExpectedProgramArgument(*parameter_index))
                }
            }
            (Type::ReleaseParameter { id: id1 }, Type::Releasable { id: id2, inner })
                if id2.has_parent(id1) =>
            {
                if !next.resources.contains(id2) {
                    return Err(VerifierErrorKind::DoubleRelease);
                }
                // Only the unmodified base pointer of a releasable resource may be released.
                let base_offset = match inner.as_ref() {
                    Type::PtrToMemory { offset, .. } | Type::PtrToStruct { offset, .. } => offset,
                    _ => return Err(VerifierErrorKind::HelperArgumentTypeMismatch(index)),
                };
                if !base_offset.is_zero() {
                    return Err(VerifierErrorKind::HelperArgumentTypeMismatch(index));
                }
                next.resources.remove(id2);
                Ok(())
            }
            (_, Type::Releasable { id, inner }) => {
                if !next.resources.contains(id) {
                    return Err(VerifierErrorKind::UseAfterRelease);
                }
                inner.match_parameter_type(
                    verification_context,
                    context,
                    helper_name,
                    parameter_type,
                    index,
                    next,
                )
            }
            (Type::AnyParameter, _) => Ok(()),

            _ => Err(VerifierErrorKind::HelperArgumentTypeMismatch(index)),
        }
    }

    /// If this `Type` is an instance of NullOr with the given `null_id`, replace it wither either
    /// 0 or the subtype depending on `is_null`
    fn set_null(&mut self, null_id: &MemoryId, is_null: bool) {
        match self {
            Type::NullOr { id, inner } if id == null_id => {
                if is_null {
                    *self = Type::from(0);
                } else {
                    *self = (**inner).clone();
                }
            }
            _ => {}
        }
    }

    fn unregister_resource(&self, context: &mut ComputationContext) {
        if let Type::Releasable { id, .. } = self {
            context.resources.remove(id);
        }
    }

    fn stack_input_size(
        &self,
        comp: &ComputationContext,
    ) -> Result<Option<u64>, VerifierErrorKind> {
        match self {
            Type::MemoryParameter { size, input: true, .. } => Ok(Some(size.size(comp)?)),
            Type::MapKeyParameter { map_ptr_index } => {
                Ok(Some(comp.get_map_schema(*map_ptr_index)?.key_size as u64))
            }
            Type::MapValueParameter { map_ptr_index } => {
                Ok(Some(comp.get_map_schema(*map_ptr_index)?.value_size as u64))
            }
            Type::NullOrParameter(inner) | Type::ReleasableParameter { inner, .. } => {
                inner.stack_input_size(comp)
            }
            _ => Ok(None),
        }
    }

    fn debug_assert_valid_signature_type(&self, args: &[Type]) {
        match self {
            Type::MapKeyParameter { map_ptr_index } | Type::MapValueParameter { map_ptr_index } => {
                debug_assert!(matches!(
                    args.get(usize::from(*map_ptr_index)),
                    Some(Type::ConstPtrToMapParameter { .. })
                ));
            }
            Type::MemoryParameter { size: MemoryParameterSize::Reference { index }, .. } => {
                debug_assert!(matches!(
                    args.get(usize::from(*index)),
                    Some(Type::ScalarValueParameter)
                ));
            }
            Type::ContextParameter { parameter_index } => {
                debug_assert!(*parameter_index < ARGUMENT_COUNT);
            }
            Type::NullOrParameter(inner) => {
                debug_assert!(matches!(
                    inner.as_ref(),
                    Type::PtrToMemory { .. }
                        | Type::PtrToStruct { .. }
                        | Type::ConstPtrToMapParameter { .. }
                        | Type::MapKeyParameter { .. }
                        | Type::MapValueParameter { .. }
                        | Type::MemoryParameter { .. }
                        | Type::StructParameter { .. }
                        | Type::ContextParameter { .. }
                        | Type::ReleasableParameter { .. }
                ));
                inner.debug_assert_valid_signature_type(args);
            }
            Type::ReleasableParameter { inner, .. } => {
                debug_assert!(matches!(
                    inner.as_ref(),
                    Type::PtrToMemory { .. }
                        | Type::PtrToStruct { .. }
                        | Type::MemoryParameter { .. }
                        | Type::MapKeyParameter { .. }
                        | Type::MapValueParameter { .. }
                        | Type::StructParameter { .. }
                ));
                inner.debug_assert_valid_signature_type(args);
            }
            _ => {}
        }
    }

    /// Partially Compares two iterators of comparable items.
    ///
    /// This function iterates through both input iterators simultaneously and compares the corresponding elements.
    /// The comparison continues until:
    /// 1. Both iterators are exhausted and all elements were considered equal, in which case it returns `Some(Ordering::Equal)`.
    /// 2. All pairs of corresponding elements that are not equal have the same ordering (`Ordering::Less` or `Ordering::Greater`), in which case it returns `Some(Ordering)` reflecting that consistent ordering.
    /// 3. One iterator is exhausted before the other, or any comparison between elements yields `None`, or not all non-equal pairs have the same ordering, in which case it returns `None`.
    fn compare_list<'a>(
        mut l1: impl Iterator<Item = &'a Self>,
        mut l2: impl Iterator<Item = &'a Self>,
    ) -> Option<Ordering> {
        let mut result = Ordering::Equal;
        loop {
            match (l1.next(), l2.next()) {
                (None, None) => return Some(result),
                (_, None) | (None, _) => return None,
                (Some(v1), Some(v2)) => {
                    result = associate_orderings(result, v1.partial_cmp(v2)?)?;
                }
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct FunctionSignature {
    args: Vec<Type>,
    return_value: Type,
    invalidate_array_bounds: bool,
}

#[derive(Clone, Debug)]
pub struct FunctionSignatureBuilder {
    pub args: Vec<Type>,
    pub return_value: Type,
    pub invalidate_array_bounds: bool,
}

impl FunctionSignatureBuilder {
    pub fn build(self) -> FunctionSignature {
        assert!(self.args.len() <= usize::from(ARGUMENT_COUNT));
        for arg in &self.args {
            arg.debug_assert_valid_signature_type(&self.args);
        }
        self.return_value.debug_assert_valid_signature_type(&self.args);
        FunctionSignature {
            args: self.args,
            return_value: self.return_value,
            invalidate_array_bounds: self.invalidate_array_bounds,
        }
    }
}

#[derive(Clone, Debug)]
pub struct HelperDefinition {
    pub index: u32,
    pub name: &'static str,
    pub signature: FunctionSignature,
}

#[derive(Debug, Default)]
pub struct CallingContext {
    /// List of map schemas of the associated map. The maps can be accessed using LDDW instruction
    /// with `src_reg=BPF_PSEUDO_MAP_IDX`.
    pub maps: Vec<MapSchema>,
    /// The registered external functions.
    pub helpers: HashMap<u32, &'static HelperDefinition>,
    /// The args of the program.
    pub args: Vec<Type>,
    /// Packet type. Normally it should be either `None` or `args[0]`.
    pub packet_type: Option<Type>,
    /// Whether pointer values may be coerced to scalars (`CAP_PERFMON` or `CAP_SYS_ADMIN`).
    pub allow_ptr_leaks: bool,
}

enum ResolvedLddw {
    Imm(u64),
    MapPtr { map_index: u32, schema: MapSchema },
    MapValuePtr { map_index: u32, schema: MapSchema, offset: u32 },
}

impl CallingContext {
    pub fn register_map(&mut self, schema: MapSchema) -> usize {
        let index = self.maps.len();
        self.maps.push(schema);
        index
    }

    fn resolve_lddw(
        &self,
        src: u8,
        lower: i32,
        next_imm: i32,
    ) -> Result<ResolvedLddw, VerifierErrorKind> {
        match src {
            0 => {
                let value = ((lower as u32) as u64) | (((next_imm as u32) as u64) << 32);
                Ok(ResolvedLddw::Imm(value))
            }
            BPF_PSEUDO_MAP_IDX => {
                let map_index = lower as u32;
                let schema = usize::try_from(lower)
                    .ok()
                    .and_then(|idx| self.maps.get(idx))
                    .copied()
                    .ok_or(VerifierErrorKind::InvalidMapIndex(map_index))?;
                Ok(ResolvedLddw::MapPtr { map_index, schema })
            }
            BPF_PSEUDO_MAP_IDX_VALUE => {
                let map_index = lower as u32;
                let schema = usize::try_from(lower)
                    .ok()
                    .and_then(|idx| self.maps.get(idx))
                    .copied()
                    .ok_or(VerifierErrorKind::InvalidMapIndex(map_index))?;
                if schema.map_type != bpf_map_type_BPF_MAP_TYPE_ARRAY {
                    return Err(VerifierErrorKind::LddwMapValueNotArray(
                        map_index,
                        schema.map_type,
                    ));
                }
                if schema.max_entries == 0 {
                    return Err(VerifierErrorKind::EmptyArrayMap);
                }
                let offset = u32::try_from(next_imm)
                    .ok()
                    .filter(|&off| off < schema.value_size)
                    .ok_or(VerifierErrorKind::InvalidMapValueOffset(next_imm, schema.value_size))?;
                Ok(ResolvedLddw::MapValuePtr { map_index, schema, offset })
            }
            _ => Err(VerifierErrorKind::UnsupportedLddwSource(src)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct StructAccess {
    pub pc: ProgramCounter,

    // Memory Id of the struct being accessed.
    pub memory_id: MemoryId,

    // Offset of the field being loaded.
    pub field_offset: usize,

    // Indicates that this is a 32-bit pointer load. These instructions must be remapped.
    pub is_32_bit_ptr_load: bool,
}

#[derive(Debug, Clone)]
pub struct VerifiedEbpfProgram {
    pub(crate) code: Vec<EbpfInstruction>,
    pub(crate) args: Vec<Type>,
    pub(crate) struct_access_instructions: Vec<StructAccess>,
    pub(crate) maps: Vec<MapSchema>,
}

impl VerifiedEbpfProgram {
    pub fn code(&self) -> &[EbpfInstruction] {
        &self.code
    }

    pub fn struct_access_instructions(&self) -> &[StructAccess] {
        &self.struct_access_instructions
    }

    pub fn from_verified_code(
        code: Vec<EbpfInstruction>,
        args: Vec<Type>,
        struct_access_instructions: Vec<StructAccess>,
        maps: Vec<MapSchema>,
    ) -> Self {
        Self { code, args, struct_access_instructions, maps }
    }

    pub fn maps(&self) -> &[MapSchema] {
        &self.maps
    }
}

/// Verify the given code depending on the type of the parameters and the registered external
/// functions. Returned `VerifiedEbpfProgram` should be linked in order to execute it.
///
/// Note that `code` may be modified during verification, in particular by replacing unreachable
/// instructions with `ja -1` so dead branches are ignored during linking.
pub fn verify_program(
    code: Vec<EbpfInstruction>,
    calling_context: CallingContext,
    logger: &mut dyn VerifierLogger,
) -> Result<VerifiedEbpfProgram, VerifierError> {
    let mut adapter = VerifierLoggerAdapter { inner: logger };
    if code.len() > BPF_MAX_INSTS {
        return error_and_log(
            &mut adapter,
            VerifierError { kind: VerifierErrorKind::ProgramTooLarge, pc: None },
        );
    }
    // Pre-scan the program to ensure all `BPF_LDDW` and `BPF_JMP | BPF_CALL` instructions are
    // structurally well-formed and have valid map/call operands, even in unreachable code:
    // 1. `link_program_internal` linearly scans and rewrites `BPF_LDDW` map loads and
    //    `BPF_JMP | BPF_CALL` helper calls across the entire instruction array.
    // 2. Enforcing `code == 0` on the second slot of every `BPF_LDDW` guarantees that any jump
    //    into the middle of an `LDDW` is rejected during verification as an invalid opcode.
    //
    // This pass also computes the prune points: the targets of jumps and the instructions
    // following a conditional jump or a `cmpxchg` (which also branches into two states). Every
    // loop and every join of two branches goes through one of them, and states are only compared
    // with and recorded as terminating contexts at these points.
    let mut terminating_contexts: Vec<Option<TerminatingContexts>> =
        (0..code.len()).map(|_| None).collect();
    let mut scan_pc = 0;
    while scan_pc < code.len() {
        let step_result = (|| -> Result<usize, VerifierErrorKind> {
            let inst = &code[scan_pc];
            if inst.code() == BPF_LDDW {
                let next_instruction =
                    code.get(scan_pc + 1).ok_or(VerifierErrorKind::IncompleteLddw)?;
                if next_instruction.code() != 0
                    || next_instruction.offset() != 0
                    || next_instruction.src_reg() != 0
                    || next_instruction.dst_reg() != 0
                {
                    return Err(VerifierErrorKind::MalformedLddw);
                }
                calling_context.resolve_lddw(inst.src_reg(), inst.imm(), next_instruction.imm())?;
                Ok(2)
            } else {
                if inst.code() == (BPF_JMP | BPF_CALL) && inst.src_reg() != 0 {
                    return Err(VerifierErrorKind::UnsupportedCallType(inst.src_reg()));
                }
                let class = inst.code() & BPF_CLS_MASK;
                let op = inst.code() & BPF_SUB_OP_MASK;
                let is_cmpxchg = (inst.code() == (BPF_STX | BPF_ATOMIC | BPF_W)
                    || inst.code() == (BPF_STX | BPF_ATOMIC | BPF_DW))
                    && inst.imm() as u8 == BPF_CMPXCHG;
                if (class == BPF_JMP || class == BPF_JMP32) && op != BPF_CALL && op != BPF_EXIT {
                    // Invalid targets are ignored here, and rejected if they are reached.
                    let target = scan_pc.checked_add_signed(isize::from(inst.offset()) + 1);
                    if let Some(entry) = target.and_then(|pc| terminating_contexts.get_mut(pc)) {
                        *entry = Some(Default::default());
                    }
                    if op != BPF_JA {
                        if let Some(entry) = terminating_contexts.get_mut(scan_pc + 1) {
                            *entry = Some(Default::default());
                        }
                    }
                } else if is_cmpxchg {
                    if let Some(entry) = terminating_contexts.get_mut(scan_pc + 1) {
                        *entry = Some(Default::default());
                    }
                }
                Ok(1)
            }
        })();
        match step_result {
            Ok(advance) => scan_pc += advance,
            Err(kind) => {
                return error_and_log(&mut adapter, VerifierError { kind, pc: Some(scan_pc) });
            }
        }
    }

    let mut initial_context = ComputationContext::default();
    assert!(calling_context.args.len() <= usize::from(ARGUMENT_COUNT));
    for (i, t) in calling_context.args.iter().enumerate() {
        // The parameter registers are r1 to r5.
        initial_context
            .set_reg((i + 1) as u8, t.clone())
            .map_err(|kind| VerifierError { kind, pc: None })?;
    }
    let code_len = code.len();
    let mut visited = vec![false; code_len];
    let mut worklist = Worklist::new();
    worklist.push(WorklistEntry { context: initial_context, parent: None });
    let mut arena = ExplorerArena::new();
    let mut verification_context =
        VerificationContext::new(calling_context, adapter.is_enabled(), code, terminating_contexts);
    while let Some(entry) = worklist.pop() {
        verify_worklist_entry(
            entry,
            &mut worklist,
            &mut arena,
            &mut visited,
            &mut verification_context,
            &mut adapter,
        )?;
    }

    let VerificationContext {
        calling_context: CallingContext { maps, args, .. },
        mut code,
        memory_access_instructions,
        ..
    } = verification_context;

    // Sanitize unreachable instructions to `ja -1` (matching Linux's `sanitize_dead_code`) so dead
    // branches containing e.g. unknown helper IDs do not fail during `link_program_internal`.
    let dead_insn = EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, -1, 0);
    let mut pc = 0;
    while pc < code.len() {
        if code[pc].code() == BPF_LDDW {
            if !visited[pc] {
                code[pc] = dead_insn;
                code[pc + 1] = dead_insn;
            }
            pc += 2;
        } else {
            if !visited[pc] {
                code[pc] = dead_insn;
            }
            pc += 1;
        }
    }

    let struct_access_instructions = memory_access_instructions
        .into_iter()
        .filter_map(|access| match access {
            MemoryAccess::Struct(s) => Some(s),
            MemoryAccess::Unaccessed | MemoryAccess::NonStruct => None,
        })
        .collect::<Vec<_>>();
    Ok(VerifiedEbpfProgram { code, struct_access_instructions, maps, args })
}

/// An in-flight ancestor state in `ExplorerArena` waiting for all of its child
/// control-flow branches to terminate or prune before backward data-dependency
/// propagation can proceed through `context`.
struct ExplorerNode {
    context: ComputationContext,
    parent: Option<usize>,
    pending_children: usize,
    dependencies: DataDependencies,
}

/// Index-addressed arena of live `ExplorerNode`s with LIFO slot recycling.
///
/// Reusing vacated slot indices prevents unbounded `Vec` growth on diamond
/// control-flow graphs without requiring `Rc`/`Cell` interior mutability. Both
/// `nodes` and `free_indices` use cursor-indexed operations rather than
/// `Vec::pop` to keep Charon/Aeneas LLBC translation simple.
struct ExplorerArena {
    nodes: Vec<Option<ExplorerNode>>,
    free_indices: Vec<usize>,
    free_len: usize,
}

impl ExplorerArena {
    fn new() -> Self {
        Self { nodes: Vec::new(), free_indices: Vec::new(), free_len: 0 }
    }

    fn push(&mut self, node: ExplorerNode) -> usize {
        if self.free_len > 0 {
            self.free_len -= 1;
            let idx = self.free_indices[self.free_len];
            self.nodes[idx] = Some(node);
            idx
        } else {
            let idx = self.nodes.len();
            self.nodes.push(Some(node));
            idx
        }
    }

    /// Merges `child_deps` into `parent_idx`, decrements its `pending_children`
    /// counter, and extracts + recycles the node once all child branches have
    /// completed.
    fn complete_child(
        &mut self,
        parent_idx: usize,
        child_deps: DataDependencies,
    ) -> Option<ExplorerNode> {
        let ready = match &mut self.nodes[parent_idx] {
            Some(parent_node) => {
                parent_node.dependencies = parent_node.dependencies.merge(child_deps);
                parent_node.pending_children -= 1;
                parent_node.pending_children == 0
            }
            None => false,
        };
        if !ready {
            return None;
        }
        let node = core::mem::replace(&mut self.nodes[parent_idx], None);
        if node.is_some() {
            if self.free_len < self.free_indices.len() {
                self.free_indices[self.free_len] = parent_idx;
            } else {
                self.free_indices.push(parent_idx);
            }
            self.free_len += 1;
        }
        node
    }
}

struct WorklistEntry {
    context: ComputationContext,
    parent: Option<usize>,
}

/// Explicit LIFO DFS stack of states awaiting symbolic execution.
///
/// Uses cursor-indexed `Option` slot replacement rather than `Vec::pop` so
/// Charon/Aeneas LLBC translation avoids `Vec::pop` borrowing patterns while
/// reusing allocated capacity across pushes and pops.
struct Worklist {
    entries: Vec<Option<WorklistEntry>>,
    len: usize,
}

impl Worklist {
    fn new() -> Self {
        Self { entries: Vec::new(), len: 0 }
    }

    fn push(&mut self, entry: WorklistEntry) {
        if self.len < self.entries.len() {
            self.entries[self.len] = Some(entry);
            self.len += 1;
        } else {
            self.entries.push(Some(entry));
            self.len += 1;
        }
    }

    fn pop(&mut self) -> Option<WorklistEntry> {
        if self.len == 0 {
            None
        } else {
            self.len -= 1;
            core::mem::replace(&mut self.entries[self.len], None)
        }
    }
}

fn clear_dead_registers(current: &mut ComputationContext, deps: DataDependencies) {
    let mut reg = 0usize;
    while reg < (GENERAL_REGISTER_COUNT as usize) {
        if !deps.has_reg(reg as u8) {
            current.registers[reg] = Type::UNINITIALIZED;
        }
        reg += 1;
    }
}

/// Propagates backward data dependencies and records broadened states at prune
/// points up the completed ancestor chain:
///
/// 1. Given `current_in` at `pc` and the union `current_deps` of registers and
///    stack slots read by its successors, `DependencyTracker` visits `inst` to
///    compute `next_deps` (removing overwritten locations and adding read ones).
/// 2. If `pc` is a prune point (`terminating_contexts[pc]` is `Some`), any
///    register or stack slot not in `next_deps` is broadened to `UNINITIALIZED`
///    (the top element of the abstract domain) and inserted into
///    `terminating_contexts[pc]` so later states with narrower/equal live types
///    can be pruned without re-exploring the subgraph.
/// 3. `next_deps` is merged into `parent_idx` in `arena`.
/// 4. If all child branches of `parent_idx` have now terminated or pruned
///    (`pending_children == 0`), the parent `ExplorerNode` is recycled from
///    `arena` and the loop continues up the ancestor chain iteratively without
///    recursion, `Rc`/`Cell` interior mutability, or deep state clones.
fn terminate_context_chain(
    initial_current: ComputationContext,
    mut current_deps: DataDependencies,
    mut parent_idx: Option<usize>,
    arena: &mut ExplorerArena,
    verification_context: &mut VerificationContext,
) -> Result<(), VerifierError> {
    let mut current_opt: Option<ComputationContext> = Some(initial_current);
    let mut loop_err: Option<VerifierError> = None;
    while current_opt.is_some() && loop_err.is_none() {
        if let Some(current_in) = core::mem::replace(&mut current_opt, None) {
            let pc = current_in.pc;
            let inst = verification_context.code[pc];
            let mut tracker = DependencyTracker { context: current_in, deps: current_deps };
            match tracker.visit(verification_context, inst) {
                Ok(()) => {
                    let DependencyTracker { context: mut current, deps: next_deps } = tracker;
                    if let Some(ref mut tc) = verification_context.terminating_contexts[pc] {
                        clear_dead_registers(&mut current, next_deps);
                        current.stack.retain(next_deps.stack);
                        tc.insert(current, next_deps);
                    }

                    if let Some(p_idx) = parent_idx {
                        if let Some(parent_node) = arena.complete_child(p_idx, next_deps) {
                            current_opt = Some(parent_node.context);
                            current_deps = parent_node.dependencies;
                            parent_idx = parent_node.parent;
                        }
                    }
                }
                Err(kind) => {
                    loop_err = Some(VerifierError { kind, pc: Some(pc) });
                }
            }
        }
    }
    match loop_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn verify_worklist_entry<L: CoreVerifierLogger>(
    entry: WorklistEntry,
    worklist: &mut Worklist,
    arena: &mut ExplorerArena,
    visited: &mut Vec<bool>,
    verification_context: &mut VerificationContext,
    logger: &mut L,
) -> Result<(), VerifierError> {
    let mut context = entry.context;
    let parent_idx = entry.parent;
    let code_len = verification_context.code.len();

    let pruned_deps = if context.pc < code_len {
        match &verification_context.terminating_contexts[context.pc] {
            Some(tc) => tc.find_greater_or_equal_deps(&context),
            None => None,
        }
    } else {
        None
    };

    if let Some(ending_deps) = pruned_deps {
        if let Some(p_idx) = parent_idx {
            if let Some(parent_node) = arena.complete_child(p_idx, ending_deps) {
                if let Err(err) = terminate_context_chain(
                    parent_node.context,
                    parent_node.dependencies,
                    parent_node.parent,
                    arena,
                    verification_context,
                ) {
                    return error_and_log(logger, err);
                }
            }
        }
        return Ok(());
    }

    if verification_context.iteration > 10 * BPF_MAX_INSTS {
        return error_and_log(
            logger,
            VerifierError { kind: VerifierErrorKind::ComplexityLimitExceeded, pc: None },
        );
    }
    if context.pc >= code_len {
        return error_and_log(
            logger,
            VerifierError { kind: VerifierErrorKind::FellOffProgramEnd, pc: Some(context.pc) },
        );
    }

    visited[context.pc] = true;
    verification_context.log_enabled = logger.is_enabled();
    verification_context.pending_log = None;
    verification_context.pending_successors.clear();
    let inst = verification_context.code[context.pc];
    let visit_res = context.visit(verification_context, inst);
    if let Some((log_pc, opcode, log_ev)) =
        core::mem::replace(&mut verification_context.pending_log, None)
    {
        logger.log_instruction(log_pc, opcode, log_ev);
    }
    if let Err(kind) = visit_res {
        verification_context.pending_successors.clear();
        return error_and_log(logger, VerifierError { kind, pc: Some(context.pc) });
    }

    let num_succ = verification_context.pending_successors.len();
    if num_succ > 0 {
        let node_idx = arena.push(ExplorerNode {
            context,
            parent: parent_idx,
            pending_children: num_succ,
            dependencies: DataDependencies::default(),
        });
        let mut s_i = 0;
        while s_i < num_succ {
            if let Some(succ) =
                core::mem::replace(&mut verification_context.pending_successors[s_i], None)
            {
                worklist.push(WorklistEntry { context: succ, parent: Some(node_idx) });
            }
            s_i += 1;
        }
        verification_context.pending_successors.clear();
    } else if let Err(err) = terminate_context_chain(
        context,
        DataDependencies::default(),
        parent_idx,
        arena,
        verification_context,
    ) {
        return error_and_log(logger, err);
    }
    verification_context.iteration += 1;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MemoryAccess {
    Unaccessed,
    NonStruct,
    Struct(StructAccess),
}

struct VerificationContext {
    /// The type information for the program arguments and the registered functions.
    calling_context: CallingContext,
    /// Whether structured instruction logging is currently enabled.
    log_enabled: bool,
    /// Pending structured log event emitted during the most recent instruction visit.
    pending_log: Option<(ProgramCounter, u8, VerifierLogEvent)>,
    /// Successor `ComputationContext`s produced while visiting the current instruction.
    pending_successors: Vec<Option<ComputationContext>>,
    /// The program being analyzed.
    code: Vec<EbpfInstruction>,
    /// A counter used to generated unique ids for memory buffers and maps.
    counter: u64,
    /// The current iteration of the verifier. Used to ensure termination by limiting the number of
    /// iteration before bailing out.
    iteration: usize,
    /// Keep track of the context that terminates at a given pc. The list of context will all be
    /// incomparables as each time a bigger context is computed, the smaller ones are removed from
    /// the list. Indexed directly by `ProgramCounter` (`0..code.len()`) for O(1) lookup, and
    /// `None` if the pc is not a prune point.
    terminating_contexts: Vec<Option<TerminatingContexts>>,
    /// Per-PC record of whether a memory instruction accesses a `PtrToStruct` (`Struct`) or a
    /// non-struct pointer (`NonStruct`). Indexed directly by `ProgramCounter` (`0..code.len()`) to
    /// ensure a single instruction PC never mixes `PtrToStruct` rewriting with raw stack, buffer,
    /// or packet accesses, or accesses inconsistent struct fields.
    memory_access_instructions: Vec<MemoryAccess>,
}

impl VerificationContext {
    fn new(
        calling_context: CallingContext,
        log_enabled: bool,
        code: Vec<EbpfInstruction>,
        terminating_contexts: Vec<Option<TerminatingContexts>>,
    ) -> Self {
        assert_eq!(code.len(), terminating_contexts.len());
        let memory_access_instructions = vec![MemoryAccess::Unaccessed; code.len()];
        Self {
            calling_context,
            log_enabled,
            pending_log: None,
            pending_successors: Vec::new(),
            code,
            counter: 0,
            iteration: 0,
            terminating_contexts,
            memory_access_instructions,
        }
    }

    fn push_successor(&mut self, next: ComputationContext) {
        self.pending_successors.push(Some(next));
    }

    fn next_id(&mut self) -> MemoryId {
        let id = self.counter;
        self.counter += 1;
        MemoryId { namespace: Namespace::Verification, id, parent: None }
    }

    fn emit_log(&mut self, pc: ProgramCounter, event: VerifierLogEvent) {
        if self.log_enabled {
            debug_assert!(self.pending_log.is_none());
            let opcode = self.code[pc].code();
            self.pending_log = Some((pc, opcode, event));
        }
    }

    /// Register an instruction that loads or stores memory, recording `Some(struct_access)` for
    /// struct field accesses and `None` for non-struct accesses.
    fn register_memory_access(
        &mut self,
        pc: ProgramCounter,
        struct_access: Option<StructAccess>,
    ) -> Result<(), VerifierErrorKind> {
        match (&self.memory_access_instructions[pc], struct_access) {
            (MemoryAccess::Unaccessed, Some(access)) => {
                self.memory_access_instructions[pc] = MemoryAccess::Struct(access);
            }
            (MemoryAccess::Unaccessed, None) => {
                self.memory_access_instructions[pc] = MemoryAccess::NonStruct;
            }
            (MemoryAccess::NonStruct, None) => {}
            (MemoryAccess::Struct(existing), Some(access)) => {
                if *existing != access {
                    return Err(VerifierErrorKind::InconsistentStructFieldAccess);
                }
            }
            (MemoryAccess::Struct(_), None) | (MemoryAccess::NonStruct, Some(_)) => {
                return Err(VerifierErrorKind::InconsistentMemoryAccess);
            }
        }
        Ok(())
    }
}

const STACK_ELEMENT_SIZE: usize = std::mem::size_of::<u64>();

/// An offset inside the stack. The offset is from the end of the stack.
/// downward.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StackOffset(ScalarValueData);

impl Default for StackOffset {
    fn default() -> Self {
        Self(BPF_STACK_SIZE.into())
    }
}

impl StackOffset {
    /// Returns an error if the current offset is not valid for element access, distinguishing
    /// variable offsets from out of bounds ones.
    fn check_valid_offset(&self) -> Result<(), VerifierErrorKind> {
        if !self.0.is_known() {
            return Err(VerifierErrorKind::VariableStackOffset);
        }
        if self.0.value >= (BPF_STACK_SIZE as u64) {
            return Err(VerifierErrorKind::StackAccessOutOfBounds);
        }
        Ok(())
    }

    /// Whether the current offset is within the stack bounds, inclusive of `BPF_STACK_SIZE`.
    fn is_within_stack(&self) -> bool {
        self.0.is_known() && self.0.value <= (BPF_STACK_SIZE as u64)
    }

    /// The value of the register.
    fn reg(&self) -> ScalarValueData {
        self.0
    }

    /// The index into the stack array this offset points to. Can be called only if
    /// `is_within_stack()` is true.
    fn array_index(&self) -> usize {
        debug_assert!(self.is_within_stack());
        usize::try_from(self.0.value).unwrap() / STACK_ELEMENT_SIZE
    }

    /// The offset inside the aligned u64 in the stack.
    fn sub_index(&self) -> usize {
        debug_assert!(self.is_within_stack());
        usize::try_from(self.0.value).unwrap() % STACK_ELEMENT_SIZE
    }

    fn add<T: Into<ScalarValueData>>(self, rhs: T) -> Self {
        Self(self.0 + rhs.into())
    }
}

// The initialized elements of the stack are tracked in a `u64` bitmask.
const _: () = assert!(BPF_STACK_SIZE / STACK_ELEMENT_SIZE <= u64::BITS as usize);

/// Returns an iterator over the indices of the bits set in `mask`, in increasing order.
fn bit_indices(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let index = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(index)
    })
}

/// The state of the stack
///
/// Only the initialized elements are stored, densely and in increasing index order. The storage is
/// shared between the clones made for each verified instruction and copied on write. This makes
/// cloning cheap and comparing two stacks, the hot path of state pruning, a linear scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Stack {
    /// Bit `i` is set iff element `i` is initialized.
    mask: u64,
    /// The initialized elements, in increasing index order.
    data: Arc<Vec<Type>>,
}

impl Stack {
    fn bit(index: usize) -> u64 {
        assert!(index < u64::BITS as usize);
        1 << index
    }

    /// Returns the position of the element at `index` in `data`, or the position where it must be
    /// inserted if it is not initialized.
    fn position(&self, index: usize) -> usize {
        (self.mask & (Self::bit(index) - 1)).count_ones() as usize
    }

    /// Replace all instances of the NullOr type with the given `null_id` to either 0 or the
    /// subtype depending on `is_null`
    fn set_null(&mut self, null_id: &MemoryId, is_null: bool) {
        if !self.data.iter().any(|t| matches!(t, Type::NullOr { id, .. } if id == null_id)) {
            return;
        }
        for t in Arc::make_mut(&mut self.data).iter_mut() {
            t.set_null(null_id, is_null);
        }
    }

    fn get(&self, index: usize) -> &Type {
        if self.mask & Self::bit(index) == 0 {
            &Type::UNINITIALIZED
        } else {
            &self.data[self.position(index)]
        }
    }

    fn set(&mut self, index: usize, t: Type) {
        let bit = Self::bit(index);
        let position = self.position(index);
        let is_set = self.mask & bit != 0;
        if t == Type::UNINITIALIZED {
            if is_set {
                Arc::make_mut(&mut self.data).remove(position);
                self.mask &= !bit;
            }
        } else if is_set {
            if self.data[position] != t {
                Arc::make_mut(&mut self.data)[position] = t;
            }
        } else {
            Arc::make_mut(&mut self.data).insert(position, t);
            self.mask |= bit;
        }
    }

    /// Uninitializes all the elements whose bit is not set in `mask`.
    fn retain(&mut self, mask: u64) {
        if self.mask & !mask == 0 {
            return;
        }
        if mask == 0 {
            match Arc::get_mut(&mut self.data) {
                Some(data) => data.clear(),
                None => self.data = Default::default(),
            }
            self.mask = 0;
            return;
        }

        let mut indices = bit_indices(self.mask);
        Arc::make_mut(&mut self.data).retain(|_| mask & Self::bit(indices.next().unwrap()) != 0);
        self.mask &= mask;
    }

    fn extract_sub_value(value: u64, offset: usize, byte_count: usize) -> u64 {
        NativeEndian::read_uint(&value.as_bytes()[offset..], byte_count)
    }

    fn insert_sub_value(mut original: u64, value: u64, width: DataWidth, offset: usize) -> u64 {
        let byte_count = width.bytes();
        let original_buf = original.as_mut_bytes();
        let value_buf = value.as_bytes();
        original_buf[offset..(byte_count + offset)].copy_from_slice(&value_buf[..byte_count]);
        original
    }

    fn write_data_ptr(
        &mut self,
        mut offset: StackOffset,
        bytes: u64,
    ) -> Result<(), VerifierErrorKind> {
        for i in 0..bytes {
            self.store(offset, Type::UNKNOWN_SCALAR, DataWidth::U8)?;
            offset = offset.add(1);
        }
        Ok(())
    }

    fn read_data_ptr(&self, offset: StackOffset, bytes: u64) -> Result<(), VerifierErrorKind> {
        let read_element = |index: usize,
                            start_offset: usize,
                            end_offset: usize|
         -> Result<(), VerifierErrorKind> {
            match self.get(index) {
                Type::ScalarValue(data) => {
                    debug_assert!(end_offset > start_offset);
                    let unwritten_bits = Self::extract_sub_value(
                        data.unwritten_mask,
                        start_offset,
                        end_offset - start_offset,
                    );
                    if unwritten_bits == 0 {
                        Ok(())
                    } else {
                        Err(VerifierErrorKind::UninitializedStackRead)
                    }
                }
                _ => Err(VerifierErrorKind::NonScalarStackRead),
            }
        };
        if bytes == 0 {
            return Ok(());
        }

        if bytes as usize > BPF_STACK_SIZE {
            return Err(VerifierErrorKind::StackAccessOutOfBounds);
        }

        offset.check_valid_offset()?;

        let end_offset = offset.add(bytes);
        if !end_offset.is_within_stack() {
            return Err(VerifierErrorKind::StackAccessOutOfBounds);
        }

        // Handle the case where all the data is contained in a single element excluding the last
        // byte (the case when the read ends at an element edge, i.e. `end_offset.sub_index()==0`,
        // is covered by the default path below).
        if offset.array_index() == end_offset.array_index() {
            return read_element(offset.array_index(), offset.sub_index(), end_offset.sub_index());
        }

        // Handle the first element, that might be partial.
        read_element(offset.array_index(), offset.sub_index(), STACK_ELEMENT_SIZE)?;

        // Handle the last element, that might be partial.
        if end_offset.sub_index() != 0 {
            read_element(end_offset.array_index(), 0, end_offset.sub_index())?;
        }

        // Handle the any full type between beginning and end.
        for i in (offset.array_index() + 1)..end_offset.array_index() {
            read_element(i, 0, STACK_ELEMENT_SIZE)?;
        }

        Ok(())
    }

    fn store(
        &mut self,
        offset: StackOffset,
        value: Type,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        offset.check_valid_offset()?;
        if offset.sub_index() % width.bytes() != 0 {
            return Err(VerifierErrorKind::MisalignedStackAccess);
        }

        let index = offset.array_index();
        if width == DataWidth::U64 {
            self.set(index, value);
        } else {
            match value {
                Type::ScalarValue(data) => {
                    if Self::extract_sub_value(data.unwritten_mask, 0, width.bytes()) != 0 {
                        return Err(VerifierErrorKind::InvalidStoredValue);
                    }
                    let old_data = match self.get(index) {
                        Type::ScalarValue(data) => *data,
                        _ => {
                            // The value in the stack is not a scalar. Let consider it an scalar
                            // value with no written bits.
                            ScalarValueData::UNINITIALIZED
                        }
                    };
                    let sub_index = offset.sub_index();
                    let value =
                        Self::insert_sub_value(old_data.value, data.value, width, sub_index);
                    let unknown_mask = Self::insert_sub_value(
                        old_data.unknown_mask,
                        data.unknown_mask,
                        width,
                        sub_index,
                    );
                    let unwritten_mask = Self::insert_sub_value(
                        old_data.unwritten_mask,
                        data.unwritten_mask,
                        width,
                        sub_index,
                    );
                    let urange = U64Range::compute_range_for_bytes_swap(
                        old_data.urange,
                        data.urange,
                        sub_index,
                        0,
                        width.bytes(),
                    );
                    self.set(
                        index,
                        Type::ScalarValue(ScalarValueData::new(
                            value,
                            unknown_mask,
                            unwritten_mask,
                            urange,
                        )),
                    );
                }
                _ => {
                    return Err(VerifierErrorKind::PartialNonScalarStackStore);
                }
            }
        }
        Ok(())
    }

    fn load(&self, offset: StackOffset, width: DataWidth) -> Result<Type, VerifierErrorKind> {
        offset.check_valid_offset()?;
        if offset.sub_index() % width.bytes() != 0 {
            return Err(VerifierErrorKind::MisalignedStackAccess);
        }

        let index = offset.array_index();
        let loaded_type = self.get(index).clone();
        let result = if width == DataWidth::U64 {
            loaded_type
        } else {
            match loaded_type {
                Type::ScalarValue(data) => {
                    let sub_index = offset.sub_index();
                    let value = Self::extract_sub_value(data.value, sub_index, width.bytes());
                    let unknown_mask =
                        Self::extract_sub_value(data.unknown_mask, sub_index, width.bytes());
                    let unwritten_mask =
                        Self::extract_sub_value(data.unwritten_mask, sub_index, width.bytes());
                    let urange = U64Range::compute_range_for_bytes_swap(
                        0.into(),
                        data.urange,
                        0,
                        sub_index,
                        width.bytes(),
                    );
                    Type::ScalarValue(ScalarValueData::new(
                        value,
                        unknown_mask,
                        unwritten_mask,
                        urange,
                    ))
                }
                _ => {
                    return Err(VerifierErrorKind::PartialNonScalarStackLoad);
                }
            }
        };
        if !result.is_initialized() {
            return Err(VerifierErrorKind::UninitializedStackRead);
        }
        Ok(result)
    }
}

/// Two types are ordered with `t1` > `t2` if a proof that a program in a state `t1` finish is also
/// a proof that a program in a state `t2` finish.
impl PartialOrd for Stack {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.mask == other.mask && Arc::ptr_eq(&self.data, &other.data) {
            return Some(Ordering::Equal);
        }
        let mut result = match (self.mask & !other.mask != 0, !self.mask & other.mask != 0) {
            (true, true) => return None,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => Ordering::Equal,
        };
        for index in bit_indices(self.mask & other.mask) {
            result = associate_orderings(result, self.get(index).partial_cmp(other.get(index))?)?;
        }
        Some(result)
    }
}

/// The state of the computation as known by the verifier at a given point in time.
#[derive(Debug, Default, PartialEq)]
struct ComputationContext {
    /// The program counter.
    pc: ProgramCounter,
    /// Register 0 to 9.
    registers: [Type; GENERAL_REGISTER_COUNT as usize],
    /// The state of the stack.
    stack: Stack,
    /// The dynamically known bounds of buffers indexed by their ids.
    array_bounds: BTreeMap<MemoryId, u64>,
    /// The currently allocated resources.
    resources: BTreeSet<MemoryId>,
}

#[cfg(test)]
impl Clone for ComputationContext {
    fn clone(&self) -> Self {
        Self {
            pc: self.pc,
            registers: self.registers.clone(),
            stack: self.stack.clone(),
            array_bounds: self.array_bounds.clone(),
            resources: self.resources.clone(),
        }
    }
}

impl ComputationContext {
    /// Replace all instances of the NullOr type with the given `null_id` to either 0 or the
    /// subtype depending on `is_null`
    fn set_null(&mut self, null_id: &MemoryId, is_null: bool) {
        for i in 0..self.registers.len() {
            self.registers[i].set_null(null_id, is_null);
        }
        self.stack.set_null(null_id, is_null);
    }

    fn reg(&self, index: Register) -> Result<Type, VerifierErrorKind> {
        if index >= REGISTER_COUNT {
            return Err(VerifierErrorKind::InvalidRegister(index));
        }
        if index < GENERAL_REGISTER_COUNT {
            Ok(self.registers[index as usize].clone())
        } else {
            Ok(Type::PtrToStack { offset: StackOffset::default() })
        }
    }

    fn set_reg(&mut self, index: Register, reg_type: Type) -> Result<(), VerifierErrorKind> {
        if index >= REGISTER_COUNT {
            return Err(VerifierErrorKind::InvalidRegister(index));
        }
        if index >= GENERAL_REGISTER_COUNT {
            return Err(VerifierErrorKind::WriteToReadOnlyRegister(index));
        }
        self.registers[index as usize] = reg_type;
        Ok(())
    }

    fn update_array_bounds(&mut self, id: MemoryId, new_bound: ScalarValueData) {
        let new_bound_min = new_bound.min();
        self.array_bounds
            .entry(id)
            .and_modify(|v| *v = std::cmp::max(*v, new_bound_min))
            .or_insert(new_bound_min);
    }

    fn get_map_schema(&self, argument: u8) -> Result<MapSchema, VerifierErrorKind> {
        assert!(argument < ARGUMENT_COUNT);
        match self.reg(argument + 1)? {
            Type::ConstPtrToMap { schema, .. } => Ok(schema),
            _ => Err(VerifierErrorKind::HelperArgumentNotMap(argument)),
        }
    }

    fn next(&self) -> Result<Self, VerifierErrorKind> {
        self.jump_with_offset(0)
    }

    /// Returns a new `ComputationContext` where the pc has jump by `offset + 1`. In particular,
    /// the next instruction is reached with `jump_with_offset(0)`.
    ///
    /// This does not check that the target is inside the program: falling off the end of the
    /// program is reported by the main verification loop. Use `checked_jump_with_offset` for
    /// explicit jumps.
    fn jump_with_offset(&self, offset: i16) -> Result<Self, VerifierErrorKind> {
        let pc = self
            .pc
            .checked_add_signed(offset.into())
            .and_then(|v| v.checked_add_signed(1))
            .ok_or(VerifierErrorKind::JumpOutOfBounds)?;
        let result = Self {
            pc,
            registers: self.registers.clone(),
            stack: self.stack.clone(),
            array_bounds: self.array_bounds.clone(),
            resources: self.resources.clone(),
        };
        Ok(result)
    }

    /// Same as `jump_with_offset`, but also fails if the target of the jump is outside of the
    /// program.
    fn checked_jump_with_offset(
        &self,
        verification_context: &VerificationContext,
        offset: i16,
    ) -> Result<Self, VerifierErrorKind> {
        let result = self.jump_with_offset(offset)?;
        if result.pc >= verification_context.code.len() {
            return Err(VerifierErrorKind::JumpOutOfBounds);
        }
        Ok(result)
    }

    fn check_memory_access(
        &self,
        dst_offset: ScalarValueData,
        dst_buffer_size: u64,
        instruction_offset: i16,
        width: usize,
    ) -> Result<(), VerifierErrorKind> {
        let base_range = dst_offset.urange + instruction_offset;
        let end = base_range
            .max
            .checked_add(width as u64)
            .ok_or(VerifierErrorKind::OutOfBoundsMemoryAccess)?;
        if end > dst_buffer_size || base_range.max == u64::MAX {
            return Err(VerifierErrorKind::OutOfBoundsMemoryAccess);
        }
        Ok(())
    }

    /// Checks that the atomic access to `addr + field.offset` is allowed: it
    /// must target either the stack or a map value, and it must be naturally
    /// aligned for `field.width`.
    ///
    /// The stack and map values are at least 8-byte aligned, so it is
    /// sufficient to check the offset of the access relative to the start of
    /// the buffer. The offset is tracked as a `ScalarValueData`, so the check
    /// requires the low bits of the offset to be known and zero.
    fn check_atomic_access(&self, addr: &Type, field: Field) -> Result<(), VerifierErrorKind> {
        let addr = addr.inner(self)?;
        let base_offset = match *addr {
            Type::PtrToStack { offset } => offset.reg(),
            Type::PtrToMemory { offset, origin, .. } if origin.is_map_value() => offset,
            _ => return Err(VerifierErrorKind::AtomicAccessNotAllowed),
        };
        let alignment_mask = (field.width.bytes() as u64) - 1;
        // Adding a constant preserves the low bits of the result only if the
        // low bits of the other operand are known.
        if base_offset.unknown_mask & alignment_mask != 0
            || base_offset.value.wrapping_add_signed(field.offset.into()) & alignment_mask != 0
        {
            return Err(VerifierErrorKind::MisalignedAtomicAccess);
        }
        Ok(())
    }

    fn store_memory(
        &mut self,
        context: &mut VerificationContext,
        pc: ProgramCounter,
        addr: &Type,
        field: Field,
        value: Type,
    ) -> Result<(), VerifierErrorKind> {
        let addr = addr.inner(self)?;
        let is_initialized_scalar =
            matches!(value, Type::ScalarValue(data) if data.is_fully_initialized());
        let struct_access = match *addr {
            Type::PtrToStack { offset } => {
                let offset_sum = offset.add(field.offset);
                self.stack.store(offset_sum, value, field.width)?;
                None
            }
            Type::PtrToMemory { offset, buffer_size, origin, .. } if origin.is_writable() => {
                self.check_memory_access(offset, buffer_size, field.offset, field.width.bytes())?;
                None
            }
            Type::PtrToMemory { .. } => {
                return Err(VerifierErrorKind::WriteToReadOnlyMemory);
            }
            Type::PtrToStruct { ref id, offset, ref descriptor, .. } => {
                let field_desc = descriptor
                    .find_field(offset, field)
                    .ok_or(VerifierErrorKind::InvalidStructFieldAccess)?;

                if !matches!(field_desc.field_type, FieldType::MutableScalar { .. }) {
                    return Err(VerifierErrorKind::WriteToReadOnlyField);
                }

                Some(StructAccess {
                    pc,
                    memory_id: id.clone(),
                    field_offset: field_desc.offset,
                    is_32_bit_ptr_load: false,
                })
            }
            Type::PtrToArray { ref id, offset } => {
                self.check_memory_access(
                    offset,
                    *self.array_bounds.get(&id).unwrap_or(&0),
                    field.offset,
                    field.width.bytes(),
                )?;
                None
            }
            _ => return Err(VerifierErrorKind::StoreToNonPointer),
        };

        // Private data should not be leaked outside the stack.
        if !matches!(*addr, Type::PtrToStack { .. }) && !is_initialized_scalar {
            return Err(VerifierErrorKind::InvalidStoredValue);
        }
        context.register_memory_access(pc, struct_access)?;
        Ok(())
    }

    fn load_memory(
        &self,
        context: &mut VerificationContext,
        addr: &Type,
        field: Field,
    ) -> Result<Type, VerifierErrorKind> {
        let addr = addr.inner(self)?;
        let (loaded_type, struct_access) = match *addr {
            Type::PtrToStack { offset } => {
                let offset_sum = offset.add(field.offset);
                (self.stack.load(offset_sum, field.width)?, None)
            }
            Type::PtrToMemory { offset, buffer_size, .. } => {
                self.check_memory_access(offset, buffer_size, field.offset, field.width.bytes())?;
                (Type::UNKNOWN_SCALAR, None)
            }
            Type::PtrToStruct { ref id, offset, ref descriptor, .. } => {
                let field_desc = descriptor
                    .find_field(offset, field)
                    .ok_or(VerifierErrorKind::InvalidStructFieldAccess)?;

                let (return_type, is_32_bit_ptr_load) = match &field_desc.field_type {
                    FieldType::Scalar { .. } | FieldType::MutableScalar { .. } => {
                        (Type::UNKNOWN_SCALAR, false)
                    }
                    FieldType::PtrToArray { id: array_id, is_32_bit } => (
                        Type::PtrToArray { id: array_id.prepended(id.clone()), offset: 0.into() },
                        *is_32_bit,
                    ),
                    FieldType::PtrToEndArray { id: array_id, is_32_bit } => {
                        (Type::PtrToEndArray { id: array_id.prepended(id.clone()) }, *is_32_bit)
                    }
                    FieldType::PtrToMemory { id: memory_id, buffer_size, is_32_bit } => (
                        Type::PtrToMemory {
                            id: memory_id.prepended(id.clone()),
                            offset: 0.into(),
                            buffer_size: *buffer_size as u64,
                            origin: PointerOrigin::KernelReadOnly,
                        },
                        *is_32_bit,
                    ),
                    FieldType::NullablePtrToMemory { id: memory_id, buffer_size, is_32_bit } => {
                        let id = memory_id.prepended(id.clone());
                        (
                            Type::NullOr {
                                id: id.clone(),
                                inner: Arc::new(Type::PtrToMemory {
                                    id,
                                    offset: 0.into(),
                                    buffer_size: *buffer_size as u64,
                                    origin: PointerOrigin::KernelReadOnly,
                                }),
                            },
                            *is_32_bit,
                        )
                    }
                };

                (
                    return_type,
                    Some(StructAccess {
                        pc: self.pc,
                        memory_id: id.clone(),
                        field_offset: field_desc.offset,
                        is_32_bit_ptr_load,
                    }),
                )
            }
            Type::PtrToArray { ref id, offset } => {
                self.check_memory_access(
                    offset,
                    *self.array_bounds.get(&id).unwrap_or(&0),
                    field.offset,
                    field.width.bytes(),
                )?;
                (Type::UNKNOWN_SCALAR, None)
            }
            _ => return Err(VerifierErrorKind::LoadFromNonPointer),
        };
        context.register_memory_access(self.pc, struct_access)?;
        Ok(loaded_type)
    }

    /**
     * Given the given `return_value` in a method signature, return the concrete type to use,
     * updating the `next` context is needed.
     */
    fn resolve_return_value(
        &self,
        verification_context: &mut VerificationContext,
        return_value: &Type,
        next: &mut ComputationContext,
    ) -> Result<Type, VerifierErrorKind> {
        match return_value {
            Type::ReleasableParameter { id, inner } => {
                let id = verification_context.next_id().prepended(id.clone());
                next.resources.insert(id.clone());
                Ok(Type::Releasable {
                    id,
                    inner: Arc::new(self.resolve_return_value(
                        verification_context,
                        inner,
                        next,
                    )?),
                })
            }
            Type::NullOrParameter(t) => {
                let id = verification_context.next_id();
                Ok(Type::NullOr {
                    id,
                    inner: Arc::new(self.resolve_return_value(verification_context, t, next)?),
                })
            }
            Type::MapValueParameter { map_ptr_index } => {
                let schema = self.get_map_schema(*map_ptr_index)?;
                let id = verification_context.next_id();
                let origin = if schema.flags.contains(MapFlags::ProgReadOnly) {
                    PointerOrigin::MapReadOnly
                } else {
                    PointerOrigin::MapWritable
                };
                Ok(Type::PtrToMemory {
                    id,
                    offset: 0.into(),
                    buffer_size: schema.value_size as u64,
                    origin,
                })
            }
            Type::MemoryParameter { size, .. } => {
                let buffer_size = size.size(self)?;
                let id = verification_context.next_id();
                Ok(Type::PtrToMemory {
                    id,
                    offset: 0.into(),
                    buffer_size,
                    origin: PointerOrigin::MapWritable,
                })
            }
            Type::PtrToMemory { id, offset, buffer_size, origin } => {
                let id = id.prepended(verification_context.next_id());
                Ok(Type::PtrToMemory {
                    id,
                    offset: *offset,
                    buffer_size: *buffer_size,
                    origin: *origin,
                })
            }
            Type::PtrToStruct { id, offset, descriptor } => {
                let id = id.prepended(verification_context.next_id());
                Ok(Type::PtrToStruct { id, offset: *offset, descriptor: descriptor.clone() })
            }
            t => Ok(t.clone()),
        }
    }

    fn compute_source(&self, src: Source) -> Result<Type, VerifierErrorKind> {
        match src {
            Source::Reg(reg) => self.reg(reg),
            Source::Value(v) => Ok(v.into()),
        }
    }

    fn apply_computation(
        context: &ComputationContext,
        op1: Type,
        op2: Type,
        alu_type: AluType,
        op: impl Fn(ScalarValueData, ScalarValueData) -> ScalarValueData,
    ) -> Result<Type, VerifierErrorKind> {
        let result: Type = match (alu_type, op1.inner(context)?, op2.inner(context)?) {
            (_, Type::ScalarValue(data1), Type::ScalarValue(data2)) => op(*data1, *data2).into(),
            (
                AluType::Add,
                Type::ScalarValue(_),
                Type::PtrToStack { .. }
                | Type::PtrToMemory { .. }
                | Type::PtrToStruct { .. }
                | Type::PtrToArray { .. },
            ) => {
                return Self::apply_computation(context, op2, op1, alu_type, op);
            }
            // Pointer arithmetic with a scalar that is not fully initialized (either never
            // written, or derived from a pointer value) is prohibited: it would allow the
            // pointer value to leak through the resulting offset.
            (
                alu_type,
                Type::PtrToStack { .. }
                | Type::PtrToMemory { .. }
                | Type::PtrToStruct { .. }
                | Type::PtrToArray { .. },
                Type::ScalarValue(data),
            ) if alu_type.is_ptr_compatible() && !data.is_fully_initialized() => {
                return Err(VerifierErrorKind::UninitializedPointerArithmetic);
            }
            (alu_type, Type::PtrToStack { offset: x }, Type::ScalarValue(data))
                if alu_type.is_ptr_compatible() =>
            {
                const BPF_MAX_VAR_OFF: u64 = 1 << 29;
                let offset = op(x.reg(), *data);
                if offset.max() > BPF_MAX_VAR_OFF {
                    return Err(VerifierErrorKind::PointerOffsetOverflow);
                }
                Type::PtrToStack { offset: StackOffset(offset) }
            }
            (
                alu_type,
                Type::PtrToMemory { offset: x, .. } | Type::PtrToStruct { offset: x, .. },
                Type::ScalarValue(data),
            ) if alu_type.is_ptr_compatible() => {
                const BPF_MAX_VAR_OFF: u64 = 1 << 29;
                let offset = op(*x, *data);
                if offset.max() > BPF_MAX_VAR_OFF {
                    return Err(VerifierErrorKind::PointerOffsetOverflow);
                }
                op1.with_offset(offset)
            }
            (AluType::Add, Type::PtrToArray { offset: x, .. }, Type::ScalarValue(data)) => {
                let offset =
                    x.checked_add(*data).ok_or(VerifierErrorKind::PointerOffsetOverflow)?;
                if offset.max() > MAX_PACKET_OFFSET {
                    return Err(VerifierErrorKind::PointerOffsetOverflow);
                }
                op1.with_offset(offset)
            }
            (AluType::Sub, Type::PtrToArray { offset: x, .. }, Type::ScalarValue(data)) => {
                let offset =
                    x.checked_sub(*data).ok_or(VerifierErrorKind::PointerOffsetOverflow)?;
                if offset.max() > MAX_PACKET_OFFSET {
                    return Err(VerifierErrorKind::PointerOffsetOverflow);
                }
                op1.with_offset(offset)
            }
            (
                AluType::Sub,
                Type::PtrToMemory { id: id1, offset: x1, .. },
                Type::PtrToMemory { id: id2, offset: x2, .. },
            )
            | (
                AluType::Sub,
                Type::PtrToStruct { id: id1, offset: x1, .. },
                Type::PtrToStruct { id: id2, offset: x2, .. },
            )
            | (
                AluType::Sub,
                Type::PtrToArray { id: id1, offset: x1 },
                Type::PtrToArray { id: id2, offset: x2 },
            ) if id1 == id2 => Type::from(op(*x1, *x2)),
            (AluType::Sub, Type::PtrToStack { offset: x1 }, Type::PtrToStack { offset: x2 }) => {
                Type::from(op(x1.reg(), x2.reg()))
            }
            (
                AluType::Sub,
                Type::PtrToArray { id: id1, .. },
                Type::PtrToEndArray { id: id2, .. },
            )
            | (
                AluType::Sub,
                Type::PtrToEndArray { id: id1, .. },
                Type::PtrToArray { id: id2, .. },
            ) if id1 == id2 => Type::UNKNOWN_SCALAR,
            _ => Type::default(),
        };
        Ok(result)
    }

    fn alu(
        &self,
        log_op: Option<AluLogOp>,
        verification_context: &mut VerificationContext,
        dst: Register,
        src: Source,
        alu_type: AluType,
        op: impl Fn(ScalarValueData, ScalarValueData) -> ScalarValueData,
    ) -> Result<(), VerifierErrorKind> {
        if let Some(op) = log_op {
            verification_context.emit_log(self.pc, VerifierLogEvent::Alu { op, dst, src });
        }
        let op1 = self.reg(dst)?;
        let op2 = self.compute_source(src)?;
        let result = Self::apply_computation(self, op1, op2, alu_type, op)?;
        let mut next = self.next()?;
        next.set_reg(dst, result)?;
        verification_context.push_successor(next);
        Ok(())
    }

    fn log_atomic_operation(
        &self,
        op: AtomicLogOp,
        verification_context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) {
        verification_context
            .emit_log(self.pc, VerifierLogEvent::Atomic { op, fetch, dst, offset, src });
    }

    fn atomic_operation(
        &self,
        log_op: AtomicLogOp,
        verification_context: &mut VerificationContext,
        width: DataWidth,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
        op: impl FnOnce(ScalarValueData, ScalarValueData) -> ScalarValueData,
    ) -> Result<(), VerifierErrorKind> {
        self.log_atomic_operation(log_op, verification_context, fetch, dst, offset, src);
        let addr = self.reg(dst)?;
        let value = self.reg(src)?;
        let field = Field::new(offset, width);
        self.check_atomic_access(&addr, field)?;
        let loaded_type = self.load_memory(verification_context, &addr, field)?;
        let loaded_data =
            loaded_type.written_scalar().ok_or(VerifierErrorKind::NonScalarStackRead)?;
        let value_data = value.written_scalar().ok_or(VerifierErrorKind::InvalidStoredValue)?;
        let result = Type::from(op(loaded_data, value_data));
        let mut next = self.next()?;
        next.store_memory(verification_context, self.pc, &addr, field, result)?;
        if fetch {
            next.set_reg(src, loaded_type)?;
        }
        verification_context.push_successor(next);
        Ok(())
    }

    fn raw_atomic_cmpxchg(
        &self,
        log_op: AtomicLogOp,
        verification_context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
        jump_width: JumpWidth,
        op: impl Fn(ScalarValueData, ScalarValueData) -> Result<Option<bool>, ()>,
    ) -> Result<(), VerifierErrorKind> {
        self.log_atomic_operation(log_op, verification_context, true, dst, offset, src);
        let width = match jump_width {
            JumpWidth::W32 => DataWidth::U32,
            JumpWidth::W64 => DataWidth::U64,
        };
        let addr = self.reg(dst)?;
        let field = Field::new(offset, width);
        self.check_atomic_access(&addr, field)?;
        let dst = self.load_memory(verification_context, &addr, field)?;
        let value = self.reg(src)?;
        let r0 = self.reg(0)?;
        if !dst.is_written_scalar() {
            return Err(VerifierErrorKind::NonScalarStackRead);
        }
        if !value.is_written_scalar() {
            return Err(VerifierErrorKind::InvalidStoredValue);
        }
        if !r0.is_written_scalar() {
            return Err(VerifierErrorKind::InvalidComparison);
        }
        let branch = self.compute_branch(JumpType::Eq, jump_width, &dst, &r0, op)?;
        // r0 = dst
        if branch.unwrap_or(true) {
            let mut next = self.next()?;
            let (dst, r0) =
                Type::constraint(&mut next, JumpType::Eq, jump_width, dst.clone(), r0.clone())?;
            next.set_reg(0, dst)?;
            next.store_memory(verification_context, self.pc, &addr, field, value)?;
            verification_context.push_successor(next);
        }
        // r0 != dst
        if !branch.unwrap_or(false) {
            let mut next = self.next()?;
            let (dst, r0) = Type::constraint(&mut next, JumpType::Ne, jump_width, dst, r0)?;
            next.set_reg(0, dst.clone())?;
            next.store_memory(verification_context, self.pc, &addr, field, dst)?;
            verification_context.push_successor(next);
        }

        Ok(())
    }
    fn endianness<BO: ByteOrder>(
        &self,
        to_be: bool,
        verification_context: &mut VerificationContext,
        dst: Register,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        verification_context.emit_log(self.pc, VerifierLogEvent::Endian { to_be, width, dst });
        let bit_op = |value: u64| match width {
            DataWidth::U16 => BO::read_u16((value as u16).as_bytes()) as u64,
            DataWidth::U32 => BO::read_u32((value as u32).as_bytes()) as u64,
            DataWidth::U64 => BO::read_u64(value.as_bytes()),
            _ => {
                panic!("Unexpected bit width for endianness operation");
            }
        };
        let value = self.reg(dst)?;
        // Reject partially or uninitialized scalars (since 16- and 32-bit byte swaps
        // zero-extend the upper bits into `unwritten_mask == 0`). Pointers are rejected unless
        // `allow_ptr_leaks` is set, in which case they coerce to an unknown scalar.
        let new_value = match value.inner(self)? {
            Type::ScalarValue(data) if data.is_fully_initialized() => {
                Type::ScalarValue(ScalarValueData::new(
                    bit_op(data.value),
                    bit_op(data.unknown_mask),
                    0,
                    U64Range::max(),
                ))
            }
            Type::ScalarValue(_) => return Err(VerifierErrorKind::InvalidByteSwapTarget),
            _ if verification_context.calling_context.allow_ptr_leaks => Type::UNKNOWN_SCALAR,
            _ => return Err(VerifierErrorKind::InvalidByteSwapTarget),
        };
        let mut next = self.next()?;
        next.set_reg(dst, new_value)?;
        verification_context.push_successor(next);
        Ok(())
    }

    fn compute_branch(
        &self,
        jump_type: JumpType,
        jump_width: JumpWidth,
        op1: &Type,
        op2: &Type,
        op: impl Fn(ScalarValueData, ScalarValueData) -> Result<Option<bool>, ()>,
    ) -> Result<Option<bool>, VerifierErrorKind> {
        let eval_same_region_ptr = |sx: ScalarValueData,
                                    sy: ScalarValueData,
                                    in_bounds: bool|
         -> Result<Option<bool>, ()> {
            if !sx.is_fully_initialized() || !sy.is_fully_initialized() {
                return Err(());
            }
            match jump_type {
                JumpType::Eq | JumpType::Ne => op(sx, sy),
                JumpType::Gt | JumpType::Ge | JumpType::Lt | JumpType::Le => {
                    if in_bounds {
                        op(sx, sy)
                    } else {
                        Ok(None)
                    }
                }
                JumpType::LooseComparaison | JumpType::StrictComparaison | JumpType::Unknown => {
                    Ok(None)
                }
            }
        };
        // Unwrap Releasable operands (verifying they have not been released) so
        // pointer comparisons work on their underlying pointer types.
        match (jump_width, op1.inner(self)?, op2.inner(self)?) {
            (_, Type::ScalarValue(data1), Type::ScalarValue(data2)) => op(*data1, *data2),
            (JumpWidth::W64, Type::ScalarValue(data), Type::NullOr { .. })
            | (JumpWidth::W64, Type::NullOr { .. }, Type::ScalarValue(data))
                if data.is_zero() =>
            {
                Ok(None)
            }

            (JumpWidth::W64, Type::ScalarValue(data), t) if data.is_zero() && t.is_non_zero() => {
                let non_zero =
                    ScalarValueData::UNKNOWN_WRITTEN.update_range(U64Range::new(1, u64::MAX));
                op(0.into(), non_zero)
            }

            (JumpWidth::W64, t, Type::ScalarValue(data)) if data.is_zero() && t.is_non_zero() => {
                let non_zero =
                    ScalarValueData::UNKNOWN_WRITTEN.update_range(U64Range::new(1, u64::MAX));
                op(non_zero, 0.into())
            }

            (JumpWidth::W64, Type::PtrToStack { offset: x }, Type::PtrToStack { offset: y }) => {
                let in_bounds = x.reg().max() <= (BPF_STACK_SIZE as u64)
                    && y.reg().max() <= (BPF_STACK_SIZE as u64);
                eval_same_region_ptr(x.reg(), y.reg(), in_bounds)
            }

            (
                JumpWidth::W64,
                Type::PtrToMemory { id: id1, offset: x, buffer_size: b1, .. },
                Type::PtrToMemory { id: id2, offset: y, buffer_size: b2, .. },
            ) if *id1 == *id2 => {
                let in_bounds = x.max() <= *b1 && y.max() <= *b2;
                eval_same_region_ptr(*x, *y, in_bounds)
            }

            (
                JumpWidth::W64,
                Type::PtrToStruct { id: id1, offset: x, .. },
                Type::PtrToStruct { id: id2, offset: y, .. },
            ) if *id1 == *id2 => eval_same_region_ptr(*x, *y, x.is_zero() && y.is_zero()),

            (
                JumpWidth::W64,
                Type::PtrToArray { id: id1, offset: x, .. },
                Type::PtrToArray { id: id2, offset: y, .. },
            ) if *id1 == *id2 => {
                let bound = *self.array_bounds.get(id1).unwrap_or(&0);
                eval_same_region_ptr(*x, *y, x.max() <= bound && y.max() <= bound)
            }

            (JumpWidth::W64, Type::PtrToArray { id: id1, .. }, Type::PtrToEndArray { id: id2 })
            | (JumpWidth::W64, Type::PtrToEndArray { id: id1 }, Type::PtrToArray { id: id2, .. })
                if *id1 == *id2 =>
            {
                Ok(None)
            }

            _ => Err(()),
        }
        .map_err(|_| VerifierErrorKind::InvalidComparison)
    }

    fn conditional_jump(
        &self,
        log_op: JmpLogOp,
        verification_context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
        jump_type: JumpType,
        jump_width: JumpWidth,
        op: impl Fn(ScalarValueData, ScalarValueData) -> Result<Option<bool>, ()>,
    ) -> Result<(), VerifierErrorKind> {
        verification_context
            .emit_log(self.pc, VerifierLogEvent::CondJump { op: log_op, dst, src, offset });
        let op1 = self.reg(dst)?;
        let op2 = self.compute_source(src.clone())?;
        let apply_constraints_and_register = |mut next: Self,
                                              jump_type: JumpType|
         -> Result<Self, VerifierErrorKind> {
            if jump_type != JumpType::Unknown {
                let (new_op1, new_op2) =
                    Type::constraint(&mut next, jump_type, jump_width, op1.clone(), op2.clone())?;
                if dst < GENERAL_REGISTER_COUNT {
                    next.set_reg(dst, new_op1)?;
                }
                match src {
                    Source::Reg(r) if r < GENERAL_REGISTER_COUNT => {
                        next.set_reg(r, new_op2)?;
                    }
                    _ => {
                        // Nothing to do
                    }
                }
            }
            Ok(next)
        };
        let branch = self.compute_branch(jump_type, jump_width, &op1, &op2, op)?;
        if branch.unwrap_or(true) {
            // Do the jump
            verification_context.push_successor(apply_constraints_and_register(
                self.checked_jump_with_offset(verification_context, offset)?,
                jump_type,
            )?);
        }
        if !branch.unwrap_or(false) {
            // Skip the jump
            verification_context.push_successor(apply_constraints_and_register(
                self.jump_with_offset(0)?,
                jump_type.invert(),
            )?);
        }
        Ok(())
    }
}

/// Two types are ordered with `t1` > `t2` if a proof that a program in a state `t1` finish is also
/// a proof that a program in a state `t2` finish.
impl PartialOrd for ComputationContext {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.pc != other.pc || self.resources.len() != other.resources.len() {
            return None;
        }
        let mut result = Type::compare_list(self.registers.iter(), other.registers.iter())?;
        result = associate_orderings(result, self.stack.partial_cmp(&other.stack)?)?;
        if self.resources != other.resources {
            return None;
        }
        let mut array_bound_iter1 = self.array_bounds.iter().peekable();
        let mut array_bound_iter2 = other.array_bounds.iter().peekable();
        let result = loop {
            match (array_bound_iter1.peek().cloned(), array_bound_iter2.peek().cloned()) {
                (None, None) => break result,
                (None, _) => break associate_orderings(result, Ordering::Greater)?,
                (_, None) => break associate_orderings(result, Ordering::Less)?,
                (Some((k1, v1)), Some((k2, v2))) => match k1.cmp(k2) {
                    Ordering::Equal => {
                        array_bound_iter1.next();
                        array_bound_iter2.next();
                        // The comparison is intentionally reversed (v2.cmp(v1) instead of
                        // v1.cmp(v2)). `v1` is the bound of the explored state (`self`) and `v2` is
                        // the bound of the current state (`other`). A smaller bound value
                        // represents a stronger safety guarantee (fewer assumed valid bytes,
                        // meaning a more restricted program). Therefore, a state with a smaller
                        // bound dominates (is "Greater" than) a state with a larger bound.
                        result = associate_orderings(result, v2.cmp(v1))?;
                    }
                    v @ Ordering::Less => {
                        array_bound_iter1.next();
                        result = associate_orderings(result, v)?;
                    }
                    v @ Ordering::Greater => {
                        array_bound_iter2.next();
                        result = associate_orderings(result, v)?;
                    }
                },
            }
        };
        Some(result)
    }
}

/// Represents the read data dependencies of an eBPF program branch.
///
/// This struct tracks which registers and stack positions are *read* by the
/// instructions within a branch of the eBPF program.  This information is used
/// during branch cutting optimization to broaden terminating contexts.
///
/// The verifier assumes that data not read by a terminated branch is irrelevant
/// for future execution paths and can be safely cleared.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DataDependencies {
    /// A bitset of registers read by the children of a context.
    registers: u16,
    /// A bitset of stack positions read by the children of a context.
    stack: u64,
}

impl DataDependencies {
    #[inline]
    fn has_reg(&self, reg: Register) -> bool {
        (self.registers & (1_u16 << reg)) != 0
    }

    #[inline]
    fn add_reg(&mut self, reg: Register) {
        self.registers |= 1_u16 << reg;
    }

    #[inline]
    fn remove_reg(&mut self, reg: Register) -> bool {
        let mask = 1_u16 << reg;
        let was_set = (self.registers & mask) != 0;
        self.registers &= !mask;
        was_set
    }

    #[inline]
    fn add_stack(&mut self, slot: usize) {
        self.stack |= 1_u64 << slot;
    }

    #[inline]
    fn remove_stack(&mut self, slot: usize) -> bool {
        let mask = 1_u64 << slot;
        let was_set = (self.stack & mask) != 0;
        self.stack &= !mask;
        was_set
    }

    #[inline]
    fn add_stack_range(&mut self, start: usize, end: usize) {
        if end > start {
            let count = end - start;
            let mask = if count >= 64 { !0 } else { ((1_u64 << count) - 1) << start };
            self.stack |= mask;
        }
    }

    fn merge(self, other: Self) -> Self {
        Self { registers: self.registers | other.registers, stack: self.stack | other.stack }
    }

    fn alu(&mut self, dst: Register, src: Source) -> Result<(), VerifierErrorKind> {
        // Only do something if the dst is read, otherwise the computation doesn't matter.
        if self.has_reg(dst) {
            if let Source::Reg(src) = src {
                self.add_reg(src);
            }
        }
        Ok(())
    }

    fn jmp(&mut self, dst: Register, src: Source) -> Result<(), VerifierErrorKind> {
        self.add_reg(dst);
        if let Source::Reg(src) = src {
            self.add_reg(src);
        }
        Ok(())
    }

    fn atomic(
        &mut self,
        context: &ComputationContext,
        dst: Register,
        offset: i16,
        src: Register,
        is_cmpxchg: bool,
    ) -> Result<(), VerifierErrorKind> {
        let reg = context.reg(dst)?;
        let addr = reg.inner(context)?;
        if let Type::PtrToStack { offset: stack_offset } = *addr {
            let stack_offset = stack_offset.add(offset);
            stack_offset.check_valid_offset()?;
            let slot = stack_offset.array_index();
            self.add_stack(slot);
        }
        if is_cmpxchg {
            self.add_reg(0);
        }
        self.add_reg(src);
        self.add_reg(dst);
        Ok(())
    }
}

/// Pairs an owned `ComputationContext` with `DataDependencies` so backward
/// data-dependency propagation can implement `BpfVisitor<VerificationContext>`
/// and inspect register/stack types without storing borrows inside the visitor.
struct DependencyTracker {
    context: ComputationContext,
    deps: DataDependencies,
}

impl BpfVisitor<VerificationContext> for DependencyTracker {
    fn add(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn add64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn and(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn and64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn arsh(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn arsh64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn div(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn div64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn lsh(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn lsh64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn r#mod(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn mod64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn mul(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn mul64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn or(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn or64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn rsh(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn rsh64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn sub(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn sub64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn xor(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }
    fn xor64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.alu(dst, src)
    }

    fn mov(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        if src == Source::Reg(dst) || !self.deps.has_reg(dst) {
            return Ok(());
        }
        if let Source::Reg(src) = src {
            self.deps.add_reg(src);
        }
        self.deps.remove_reg(dst);
        Ok(())
    }
    fn mov64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.mov(context, dst, src)
    }

    fn neg(
        &mut self,
        _context: &mut VerificationContext,
        _dst: Register,
    ) -> Result<(), VerifierErrorKind> {
        // This is reading and writing the same value. This induces no change in dependencies.
        Ok(())
    }
    fn neg64(
        &mut self,
        _context: &mut VerificationContext,
        _dst: Register,
    ) -> Result<(), VerifierErrorKind> {
        // This is reading and writing the same value. This induces no change in dependencies.
        Ok(())
    }

    fn be(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        _width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        // The type of `dst` is always checked.
        self.deps.add_reg(dst);
        Ok(())
    }
    fn le(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        _width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        // The type of `dst` is always checked.
        self.deps.add_reg(dst);
        Ok(())
    }

    fn call_external(
        &mut self,
        context: &mut VerificationContext,
        index: u32,
    ) -> Result<(), VerifierErrorKind> {
        let Some(helper) = context.calling_context.helpers.get(&index) else {
            return Err(VerifierErrorKind::UnknownHelper(index));
        };
        // A helper reads the stack region each stack-input parameter argument
        // points at, so those stack slots are data dependencies, like load/store.
        let mut arg_index = 0usize;
        while arg_index < helper.signature.args.len() {
            let arg = &helper.signature.args[arg_index];
            let reg = self.context.reg((arg_index + 1) as Register)?;
            if let Type::PtrToStack { offset } = *reg.inner(&self.context)? {
                if let Some(input_size) = arg.stack_input_size(&self.context)? {
                    if input_size > 0 {
                        offset.check_valid_offset()?;
                        let end = offset.add(input_size);
                        if input_size > BPF_STACK_SIZE as u64 || !end.is_within_stack() {
                            return Err(VerifierErrorKind::StackAccessOutOfBounds);
                        }
                        let start_idx = offset.array_index();
                        let end_idx = end.array_index();
                        self.deps.add_stack_range(start_idx, end_idx);
                        if end.sub_index() != 0 {
                            self.deps.add_stack(end_idx);
                        }
                    }
                }
            }
            arg_index += 1;
        }
        // 0 is overwritten and 1 to 5 are scratch registers
        self.deps.registers &= !0b0011_1111;
        // 1 to k are parameters.
        let num_args = helper.signature.args.len();
        self.deps.registers |= ((1_u16 << num_args) - 1) << 1;
        Ok(())
    }

    fn exit(&mut self, _context: &mut VerificationContext) -> Result<(), VerifierErrorKind> {
        // This read r0 unconditionally.
        self.deps.add_reg(0);
        Ok(())
    }

    fn jump(
        &mut self,
        _context: &mut VerificationContext,
        _offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        // This doesn't do anything with values.
        Ok(())
    }

    fn jeq(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jeq64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jne(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jne64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jge(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jge64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jgt(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jgt64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jle(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jle64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jlt(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jlt64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsge(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsge64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsgt(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsgt64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsle(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jsle64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jslt(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jslt64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jset(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }
    fn jset64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.jmp(dst, src)
    }

    fn atomic_add(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_add64(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_and(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_and64(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_or(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_or64(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_xor(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_xor64(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_xchg(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_xchg64(
        &mut self,
        _context: &mut VerificationContext,
        _fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, false)
    }

    fn atomic_cmpxchg(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, true)
    }

    fn atomic_cmpxchg64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.atomic(&self.context, dst, offset, src, true)
    }

    fn load(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
        _width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.remove_reg(dst);
        let reg = self.context.reg(src)?;
        let addr = reg.inner(&self.context)?;
        if let Type::PtrToStack { offset: stack_offset } = *addr {
            let stack_offset = stack_offset.add(offset);
            stack_offset.check_valid_offset()?;
            self.deps.add_stack(stack_offset.array_index());
        }
        self.deps.add_reg(src);
        Ok(())
    }

    fn load64(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        _src: u8,
        _lower: u32,
    ) -> Result<(), VerifierErrorKind> {
        self.deps.remove_reg(dst);
        Ok(())
    }

    fn load_from_packet(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        src: Register,
        _offset: i32,
        register_offset: Option<Register>,
        _width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        // 1 to 5 are scratch registers (bits 1..=5)
        self.deps.registers &= !0b0011_1110;
        self.deps.remove_reg(dst);
        // The types of the packet and of the offset are always checked.
        self.deps.add_reg(src);
        if let Some(reg) = register_offset {
            self.deps.add_reg(reg);
        }
        Ok(())
    }

    fn store(
        &mut self,
        _context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Source,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        let reg = self.context.reg(dst)?;
        let addr = reg.inner(&self.context)?;
        self.deps.add_reg(dst);
        let src_is_live = if let Type::PtrToStack { offset: stack_offset } = *addr {
            let stack_offset = stack_offset.add(offset);
            stack_offset.check_valid_offset()?;
            width != DataWidth::U64 || self.deps.remove_stack(stack_offset.array_index())
        } else {
            true
        };
        if src_is_live {
            if let Source::Reg(src) = src {
                self.deps.add_reg(src);
            }
        }

        Ok(())
    }
}

#[derive(Debug)]
struct TerminatingContext {
    computation_context: ComputationContext,
    dependencies: DataDependencies,
    /// Known scalar register values of `computation_context`, cached to filter comparisons.
    known_scalars: KnownScalars,
}

/// The contexts known to terminate at a given pc. The contexts are pairwise incomparable: each
/// time a bigger context is inserted, the smaller ones are removed.
#[derive(Debug, Default)]
struct TerminatingContexts {
    contexts: Vec<TerminatingContext>,
}

impl TerminatingContexts {
    /// Returns the most recently inserted context that is greater than or equal to `context`.
    fn find_greater_or_equal(&self, context: &ComputationContext) -> Option<&TerminatingContext> {
        if self.contexts.is_empty() {
            return None;
        }
        let known_scalars = KnownScalars::new(context);
        self.contexts
            .iter()
            .rev()
            .find(|c| c.known_scalars >= known_scalars && c.computation_context >= *context)
    }

    fn find_greater_or_equal_deps(&self, context: &ComputationContext) -> Option<DataDependencies> {
        match self.find_greater_or_equal(context) {
            Some(c) => Some(c.dependencies),
            None => None,
        }
    }

    /// Inserts `context` unless a context greater than or equal to it is already present, and
    /// removes the contexts smaller than it.
    fn insert(&mut self, context: ComputationContext, dependencies: DataDependencies) {
        let known_scalars = KnownScalars::new(&context);
        let mut is_dominated = false;
        self.contexts.retain(|c| {
            // Skip the full comparison if the contexts are known to be incomparable. This does not
            // change the result: the full comparison would return `None`.
            if c.known_scalars.partial_cmp(&known_scalars).is_none() {
                return true;
            }
            match c.computation_context.partial_cmp(&context) {
                Some(Ordering::Less) => false,
                Some(Ordering::Equal) | Some(Ordering::Greater) => {
                    // If the list contains a context greater or equal to the current one, it
                    // should not be added.
                    is_dominated = true;
                    true
                }
                None => true,
            }
        });
        if !is_dominated {
            self.contexts.push(TerminatingContext {
                computation_context: context,
                dependencies,
                known_scalars,
            });
        }
    }
}

/// Tracks which general registers of a `ComputationContext` are constrained to a single known
/// constant scalar.
///
/// Used as a fast pre-filter before `ComputationContext::partial_cmp`: if `c1` has a known
/// constant `v` in register `i`, then `c1 >= c2` requires `c2` to also have `v` in register `i`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct KnownScalars {
    /// Bitmask of the registers holding a known scalar.
    mask: u16,
    /// The value of the registers in `mask`. The other values are 0.
    values: [u64; GENERAL_REGISTER_COUNT as usize],
}

impl KnownScalars {
    fn new(context: &ComputationContext) -> Self {
        let mut result = Self::default();
        for (i, reg) in context.registers.iter().enumerate() {
            if let Type::ScalarValue(data) = reg {
                if data.is_known() {
                    result.mask |= 1 << i;
                    result.values[i] = data.value;
                }
            }
        }
        result
    }
}

impl PartialOrd for KnownScalars {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        let result = match (self.mask & !other.mask != 0, !self.mask & other.mask != 0) {
            (true, true) => return None,
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => Ordering::Equal,
        };
        bit_indices((self.mask & other.mask).into())
            .all(|i| self.values[i] == other.values[i])
            .then_some(result)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AluType {
    Plain,
    Sub,
    Add,
}

impl AluType {
    /// Can this operation be done one a pointer and a scalar.
    fn is_ptr_compatible(&self) -> bool {
        match self {
            Self::Sub | Self::Add => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JumpWidth {
    W32,
    W64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JumpType {
    Eq,
    Ge,
    Gt,
    Le,
    LooseComparaison,
    Lt,
    Ne,
    StrictComparaison,
    Unknown,
}

impl JumpType {
    fn invert(&self) -> Self {
        match self {
            Self::Eq => Self::Ne,
            Self::Ge => Self::Lt,
            Self::Gt => Self::Le,
            Self::Le => Self::Gt,
            Self::LooseComparaison => Self::StrictComparaison,
            Self::Lt => Self::Ge,
            Self::Ne => Self::Eq,
            Self::StrictComparaison => Self::LooseComparaison,
            Self::Unknown => Self::Unknown,
        }
    }

    fn is_strict(&self) -> bool {
        match self {
            Self::Gt | Self::Lt | Self::Ne | Self::StrictComparaison => true,
            _ => false,
        }
    }
}

#[derive(Clone, Copy)]
struct DisplayRegister(Register);

impl std::fmt::Display for DisplayRegister {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "%r{}", self.0)
    }
}

fn display_register(register: Register) -> DisplayRegister {
    DisplayRegister(register)
}

#[derive(Clone, Copy)]
struct DisplaySource(Source);

impl std::fmt::Display for DisplaySource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Source::Reg(r) => display_register(r).fmt(f),
            Source::Value(v) => write!(f, "0x{v:x}"),
        }
    }
}

fn display_source(src: Source) -> DisplaySource {
    DisplaySource(src)
}

/// Visiting an instruction pushes the successors of `self` to `VerificationContext::pending_successors`.
impl BpfVisitor<VerificationContext> for ComputationContext {
    fn add(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Add32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x + y)
        })
    }
    fn add64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Add64), context, dst, src, AluType::Add, |x, y| x + y)
    }
    fn and(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::And32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x & y)
        })
    }
    fn and64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::And64), context, dst, src, AluType::Plain, |x, y| x & y)
    }
    fn arsh(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Arsh32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x.ashr(y))
        })
    }
    fn arsh64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Arsh64), context, dst, src, AluType::Plain, |x, y| x.ashr(y))
    }
    fn div(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Div32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x / y)
        })
    }
    fn div64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Div64), context, dst, src, AluType::Plain, |x, y| x / y)
    }
    fn lsh(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Lsh32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x << y)
        })
    }
    fn lsh64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Lsh64), context, dst, src, AluType::Plain, |x, y| x << y)
    }
    fn r#mod(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Mod32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x % y)
        })
    }
    fn mod64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Mod64), context, dst, src, AluType::Plain, |x, y| x % y)
    }
    fn mov(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Alu { op: AluLogOp::Mov32, dst, src });
        let src = self.compute_source(src)?;
        let value = match src {
            Type::ScalarValue(data) => {
                let value = (data.value as u32) as u64;
                let unknown_mask = (data.unknown_mask as u32) as u64;
                let unwritten_mask = (data.unwritten_mask as u32) as u64;
                let urange = U64Range::compute_range_for_bytes_swap(0.into(), data.urange, 0, 0, 4);
                Type::ScalarValue(ScalarValueData::new(value, unknown_mask, unwritten_mask, urange))
            }
            _ => Type::default(),
        };
        let mut next = self.next()?;
        next.set_reg(dst, value)?;
        context.push_successor(next);
        Ok(())
    }
    fn mov64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Alu { op: AluLogOp::Mov64, dst, src });
        let src = self.compute_source(src)?;
        let mut next = self.next()?;
        next.set_reg(dst, src)?;
        context.push_successor(next);
        Ok(())
    }
    fn mul(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Mul32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x * y)
        })
    }
    fn mul64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Mul64), context, dst, src, AluType::Plain, |x, y| x * y)
    }
    fn or(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Or32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x | y)
        })
    }
    fn or64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Or64), context, dst, src, AluType::Plain, |x, y| x | y)
    }
    fn rsh(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Rsh32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x >> y)
        })
    }
    fn rsh64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Rsh64), context, dst, src, AluType::Plain, |x, y| x >> y)
    }
    fn sub(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Sub32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x - y)
        })
    }
    fn sub64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Sub64), context, dst, src, AluType::Sub, |x, y| x - y)
    }
    fn xor(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Xor32), context, dst, src, AluType::Plain, |x, y| {
            alu32(x, y, |x, y| x ^ y)
        })
    }
    fn xor64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
    ) -> Result<(), VerifierErrorKind> {
        self.alu(Some(AluLogOp::Xor64), context, dst, src, AluType::Plain, |x, y| x ^ y)
    }

    fn neg(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Neg { is_32: true, dst });
        self.alu(None, context, dst, Source::Value(0), AluType::Plain, |x, y| {
            alu32(x, y, |x, _y| -x)
        })
    }
    fn neg64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Neg { is_32: false, dst });
        self.alu(None, context, dst, Source::Value(0), AluType::Plain, |x, _y| -x)
    }

    fn be(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        self.endianness::<BigEndian>(true, context, dst, width)
    }

    fn le(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        self.endianness::<LittleEndian>(false, context, dst, width)
    }

    fn call_external(
        &mut self,
        context: &mut VerificationContext,
        index: u32,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Call { index });
        let Some(helper) = context.calling_context.helpers.get(&index).cloned() else {
            return Err(VerifierErrorKind::UnknownHelper(index));
        };
        let HelperDefinition { signature, name, .. } = helper;
        let mut next = self.next()?;
        for (arg_index, arg) in signature.args.iter().enumerate() {
            let reg = (arg_index + 1) as u8;
            self.reg(reg)?.match_parameter_type(context, self, name, arg, arg_index, &mut next)?
        }
        // Parameters have been validated, specify the return value on return.
        if signature.invalidate_array_bounds {
            next.array_bounds.clear();
        }
        let value = self.resolve_return_value(context, &signature.return_value, &mut next)?;
        next.set_reg(0, value)?;
        for i in 1..=ARGUMENT_COUNT {
            next.set_reg(i, Type::default())?;
        }
        context.push_successor(next);
        Ok(())
    }

    fn exit(&mut self, context: &mut VerificationContext) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Exit);
        if !self.reg(0)?.is_written_scalar() {
            return Err(VerifierErrorKind::InvalidReturnValue);
        }
        if !self.resources.is_empty() {
            return Err(VerifierErrorKind::ResourceLeak);
        }
        Ok(())
    }

    fn jump(
        &mut self,
        context: &mut VerificationContext,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Jump { offset });
        let next = self.checked_jump_with_offset(context, offset)?;
        context.push_successor(next);
        Ok(())
    }

    fn jeq(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jeq32,
            context,
            dst,
            src,
            offset,
            JumpType::Eq,
            JumpWidth::W32,
            comp_eq32,
        )
    }
    fn jeq64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jeq64,
            context,
            dst,
            src,
            offset,
            JumpType::Eq,
            JumpWidth::W64,
            comp_eq64,
        )
    }
    fn jne(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jne32,
            context,
            dst,
            src,
            offset,
            JumpType::Ne,
            JumpWidth::W32,
            |x, y| Ok(comp_eq32(x, y)?.map(|eq| !eq)),
        )
    }
    fn jne64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jne64,
            context,
            dst,
            src,
            offset,
            JumpType::Ne,
            JumpWidth::W64,
            |x, y| Ok(comp_eq64(x, y)?.map(|eq| !eq)),
        )
    }
    fn jge(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jge32,
            context,
            dst,
            src,
            offset,
            JumpType::Ge,
            JumpWidth::W32,
            |x, y| {
                comp32(x, y, |x, y| {
                    // x >= y
                    if x.min >= y.max {
                        return Some(true);
                    }
                    if y.min > x.max {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jge64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jge64,
            context,
            dst,
            src,
            offset,
            JumpType::Ge,
            JumpWidth::W64,
            |x, y| {
                comp64(x, y, |x, y| {
                    // x >= y
                    if x.min >= y.max {
                        return Some(true);
                    }
                    if y.min > x.max {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jgt(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jgt32,
            context,
            dst,
            src,
            offset,
            JumpType::Gt,
            JumpWidth::W32,
            |x, y| {
                comp32(x, y, |x, y| {
                    // x > y
                    if x.min > y.max {
                        return Some(true);
                    }
                    if y.min >= x.max {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jgt64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jgt64,
            context,
            dst,
            src,
            offset,
            JumpType::Gt,
            JumpWidth::W64,
            |x, y| {
                comp64(x, y, |x, y| {
                    // x > y
                    if x.min > y.max {
                        return Some(true);
                    }
                    if y.min >= x.max {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jle(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jle32,
            context,
            dst,
            src,
            offset,
            JumpType::Le,
            JumpWidth::W32,
            |x, y| {
                comp32(x, y, |x, y| {
                    // x <= y
                    if x.max <= y.min {
                        return Some(true);
                    }
                    if y.max < x.min {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jle64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jle64,
            context,
            dst,
            src,
            offset,
            JumpType::Le,
            JumpWidth::W64,
            |x, y| {
                comp64(x, y, |x, y| {
                    // x <= y
                    if x.max <= y.min {
                        return Some(true);
                    }
                    if y.max < x.min {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jlt(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jlt32,
            context,
            dst,
            src,
            offset,
            JumpType::Lt,
            JumpWidth::W32,
            |x, y| {
                comp32(x, y, |x, y| {
                    // x < y
                    if x.max < y.min {
                        return Some(true);
                    }
                    if y.max <= x.min {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jlt64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jlt64,
            context,
            dst,
            src,
            offset,
            JumpType::Lt,
            JumpWidth::W64,
            |x, y| {
                comp64(x, y, |x, y| {
                    // x < y
                    if x.max < y.min {
                        return Some(true);
                    }
                    if y.max <= x.min {
                        return Some(false);
                    }
                    None
                })
            },
        )
    }
    fn jsge(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsge32,
            context,
            dst,
            src,
            offset,
            JumpType::LooseComparaison,
            JumpWidth::W32,
            |x, y| scomp32(x, y, |x, y| x >= y),
        )
    }
    fn jsge64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsge64,
            context,
            dst,
            src,
            offset,
            JumpType::LooseComparaison,
            JumpWidth::W64,
            |x, y| scomp64(x, y, |x, y| x >= y),
        )
    }
    fn jsgt(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsgt32,
            context,
            dst,
            src,
            offset,
            JumpType::StrictComparaison,
            JumpWidth::W32,
            |x, y| scomp32(x, y, |x, y| x > y),
        )
    }
    fn jsgt64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsgt64,
            context,
            dst,
            src,
            offset,
            JumpType::StrictComparaison,
            JumpWidth::W64,
            |x, y| scomp64(x, y, |x, y| x > y),
        )
    }
    fn jsle(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsle32,
            context,
            dst,
            src,
            offset,
            JumpType::LooseComparaison,
            JumpWidth::W32,
            |x, y| scomp32(x, y, |x, y| x <= y),
        )
    }
    fn jsle64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jsle64,
            context,
            dst,
            src,
            offset,
            JumpType::LooseComparaison,
            JumpWidth::W64,
            |x, y| scomp64(x, y, |x, y| x <= y),
        )
    }
    fn jslt(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jslt32,
            context,
            dst,
            src,
            offset,
            JumpType::StrictComparaison,
            JumpWidth::W32,
            |x, y| scomp32(x, y, |x, y| x < y),
        )
    }
    fn jslt64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jslt64,
            context,
            dst,
            src,
            offset,
            JumpType::StrictComparaison,
            JumpWidth::W64,
            |x, y| scomp64(x, y, |x, y| x < y),
        )
    }
    fn jset(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jset32,
            context,
            dst,
            src,
            offset,
            JumpType::Unknown,
            JumpWidth::W32,
            |x, y| {
                comp32(x, y, |x, y| {
                    // x & y != 0
                    if x.min != x.max || y.min != y.max {
                        return None;
                    }
                    Some(x.min & y.min != 0)
                })
            },
        )
    }
    fn jset64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Source,
        offset: i16,
    ) -> Result<(), VerifierErrorKind> {
        self.conditional_jump(
            JmpLogOp::Jset64,
            context,
            dst,
            src,
            offset,
            JumpType::Unknown,
            JumpWidth::W64,
            |x, y| {
                comp64(x, y, |x, y| {
                    // x & y != 0
                    if x.min != x.max || y.min != y.max {
                        return None;
                    }
                    Some(x.min & y.min != 0)
                })
            },
        )
    }

    fn atomic_add(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Add32,
            context,
            DataWidth::U32,
            fetch,
            dst,
            offset,
            src,
            |x, y| alu32(x, y, |x, y| x + y),
        )
    }

    fn atomic_add64(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Add64,
            context,
            DataWidth::U64,
            fetch,
            dst,
            offset,
            src,
            |x, y| x + y,
        )
    }

    fn atomic_and(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::And32,
            context,
            DataWidth::U32,
            fetch,
            dst,
            offset,
            src,
            |x, y| alu32(x, y, |x, y| x & y),
        )
    }

    fn atomic_and64(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::And64,
            context,
            DataWidth::U64,
            fetch,
            dst,
            offset,
            src,
            |x, y| x & y,
        )
    }

    fn atomic_or(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Or32,
            context,
            DataWidth::U32,
            fetch,
            dst,
            offset,
            src,
            |x, y| alu32(x, y, |x, y| x | y),
        )
    }

    fn atomic_or64(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Or64,
            context,
            DataWidth::U64,
            fetch,
            dst,
            offset,
            src,
            |x, y| x | y,
        )
    }

    fn atomic_xor(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Xor32,
            context,
            DataWidth::U32,
            fetch,
            dst,
            offset,
            src,
            |x, y| alu32(x, y, |x, y| x ^ y),
        )
    }

    fn atomic_xor64(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Xor64,
            context,
            DataWidth::U64,
            fetch,
            dst,
            offset,
            src,
            |x, y| x ^ y,
        )
    }

    fn atomic_xchg(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Xchg32,
            context,
            DataWidth::U32,
            fetch,
            dst,
            offset,
            src,
            |_, x| x,
        )
    }

    fn atomic_xchg64(
        &mut self,
        context: &mut VerificationContext,
        fetch: bool,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.atomic_operation(
            AtomicLogOp::Xchg64,
            context,
            DataWidth::U64,
            fetch,
            dst,
            offset,
            src,
            |_, x| x,
        )
    }

    fn atomic_cmpxchg(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.raw_atomic_cmpxchg(
            AtomicLogOp::Cmpxchg32,
            context,
            dst,
            offset,
            src,
            JumpWidth::W32,
            comp_eq32,
        )
    }

    fn atomic_cmpxchg64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
    ) -> Result<(), VerifierErrorKind> {
        self.raw_atomic_cmpxchg(
            AtomicLogOp::Cmpxchg64,
            context,
            dst,
            offset,
            src,
            JumpWidth::W64,
            comp_eq64,
        )
    }

    fn load(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Register,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        context.emit_log(self.pc, VerifierLogEvent::Load { width, dst, src, offset });
        let addr = self.reg(src)?;
        let loaded_type = self.load_memory(context, &addr, Field::new(offset, width))?;
        let mut next = self.next()?;
        next.set_reg(dst, loaded_type)?;
        context.push_successor(next);
        Ok(())
    }

    fn load64(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: u8,
        lower: u32,
    ) -> Result<(), VerifierErrorKind> {
        // The pre-scan has already guaranteed that `pc + 1` is valid and structurally well-formed.
        let next_imm = context.code[self.pc + 1].imm();

        let value = match context.calling_context.resolve_lddw(src, lower as i32, next_imm)? {
            ResolvedLddw::Imm(value) => {
                context.emit_log(self.pc, VerifierLogEvent::LddwImm { dst, value });
                Type::from(value)
            }
            ResolvedLddw::MapPtr { map_index, schema } => {
                context.emit_log(self.pc, VerifierLogEvent::LddwMapByIndex { dst, map_index });
                Type::ConstPtrToMap { id: map_index.into(), schema }
            }
            ResolvedLddw::MapValuePtr { map_index, schema, offset } => {
                context.emit_log(
                    self.pc,
                    VerifierLogEvent::LddwMapValueByIndex { dst, map_index, offset },
                );
                let id = context.next_id();
                let origin = if schema.flags.contains(MapFlags::ProgReadOnly) {
                    PointerOrigin::MapReadOnly
                } else {
                    PointerOrigin::MapWritable
                };
                Type::PtrToMemory {
                    id: MemoryId::from(id),
                    offset: offset.into(),
                    buffer_size: schema.value_size.into(),
                    origin,
                }
            }
        };

        let mut next = self.jump_with_offset(1)?;
        next.set_reg(dst, value.into())?;

        context.push_successor(next);
        Ok(())
    }

    fn load_from_packet(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        src: Register,
        offset: i32,
        register_offset: Option<Register>,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        context
            .emit_log(self.pc, VerifierLogEvent::LoadFromPacket { width, offset, register_offset });

        // Verify that `src` refers to a packet.
        let src_type = self.reg(src)?;
        let src_is_packet = match &context.calling_context.packet_type {
            Some(packet_type) => src_type == *packet_type,
            None => false,
        };
        if !src_is_packet {
            return Err(VerifierErrorKind::RegisterNotPacket(src));
        }

        if let Some(reg) = register_offset {
            let reg = self.reg(reg)?;
            if !reg.is_written_scalar() {
                return Err(VerifierErrorKind::UninitializedPacketOffset);
            }
        }
        // Handle the case where the load fails. Out-of-bounds packet loads terminate the
        // program and return `0` directly without reading `r0`, so only unreleased
        // resources need to be checked here.
        if !self.resources.is_empty() {
            return Err(VerifierErrorKind::ResourceLeak);
        }
        // `self` is not terminated here: it becomes the parent of `next`, and terminates with the
        // dependencies of both paths once `next` terminates. Terminating `self` here would record
        // it as a terminating context with the dependencies of the exit path only.

        // Handle the case where the load succeed.
        let mut next = self.next()?;
        next.set_reg(dst, Type::UNKNOWN_SCALAR)?;
        for i in 1..=ARGUMENT_COUNT {
            next.set_reg(i, Type::default())?;
        }
        context.push_successor(next);
        Ok(())
    }

    fn store(
        &mut self,
        context: &mut VerificationContext,
        dst: Register,
        offset: i16,
        src: Source,
        width: DataWidth,
    ) -> Result<(), VerifierErrorKind> {
        let value = match src {
            Source::Reg(r) => {
                context
                    .emit_log(self.pc, VerifierLogEvent::StoreReg { width, dst, offset, src: r });
                self.reg(r)?
            }
            Source::Value(v) => {
                context
                    .emit_log(self.pc, VerifierLogEvent::StoreImm { width, dst, offset, value: v });
                Type::from(v & Type::mask(width))
            }
        };
        let mut next = self.next()?;
        let addr = self.reg(dst)?;
        next.store_memory(context, self.pc, &addr, Field::new(offset, width), value)?;
        context.push_successor(next);
        Ok(())
    }
}

fn alu32(
    x: ScalarValueData,
    y: ScalarValueData,
    op: impl FnOnce(U32ScalarValueData, U32ScalarValueData) -> U32ScalarValueData,
) -> ScalarValueData {
    op(U32ScalarValueData::from(x), U32ScalarValueData::from(y)).into()
}

fn comp_eq64(x: ScalarValueData, y: ScalarValueData) -> Result<Option<bool>, ()> {
    if !x.is_fully_initialized() || !y.is_fully_initialized() {
        return Err(());
    }
    if x.min() == x.max() && x.min() == y.min() && x.min() == y.max() {
        return Ok(Some(true));
    }
    if !x.can_be_equal(y) {
        return Ok(Some(false));
    }
    Ok(None)
}

fn comp_eq32(x: ScalarValueData, y: ScalarValueData) -> Result<Option<bool>, ()> {
    comp_eq64(U32ScalarValueData::from(x).into(), U32ScalarValueData::from(y).into())
}

fn comp64(
    x: ScalarValueData,
    y: ScalarValueData,
    op: impl FnOnce(U64Range, U64Range) -> Option<bool>,
) -> Result<Option<bool>, ()> {
    if !x.is_fully_initialized() || !y.is_fully_initialized() {
        return Err(());
    }
    Ok(op(x.urange, y.urange))
}

fn comp32(
    x: ScalarValueData,
    y: ScalarValueData,
    op: impl FnOnce(U32Range, U32Range) -> Option<bool>,
) -> Result<Option<bool>, ()> {
    let x = U32ScalarValueData::from(x);
    let y = U32ScalarValueData::from(y);
    if !x.is_fully_initialized() || !y.is_fully_initialized() {
        return Err(());
    }
    Ok(op(x.urange, y.urange))
}

fn scomp64(
    x: ScalarValueData,
    y: ScalarValueData,
    op: impl FnOnce(i64, i64) -> bool,
) -> Result<Option<bool>, ()> {
    if !x.is_fully_initialized() || !y.is_fully_initialized() {
        return Err(());
    }
    if !x.is_known() || !y.is_known() {
        return Ok(None);
    }
    Ok(Some(op(x.value as i64, y.value as i64)))
}

fn scomp32(
    x: ScalarValueData,
    y: ScalarValueData,
    op: impl FnOnce(i32, i32) -> bool,
) -> Result<Option<bool>, ()> {
    let x = U32ScalarValueData::from(x);
    let y = U32ScalarValueData::from(y);
    if !x.is_fully_initialized() || !y.is_fully_initialized() {
        return Err(());
    }
    if !x.is_known() || !y.is_known() {
        return Ok(None);
    }
    Ok(Some(op(x.value as i32, y.value as i32)))
}

#[derive(Clone, Copy)]
struct DisplayOffset {
    offset: i32,
    show_zero: bool,
}

impl std::fmt::Display for DisplayOffset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.offset > 0 {
            write!(f, "+{}", self.offset)
        } else if self.offset < 0 || self.show_zero {
            write!(f, "{}", self.offset)
        } else {
            Ok(())
        }
    }
}

fn print_offset<T: Into<i32>>(offset: T) -> DisplayOffset {
    DisplayOffset { offset: offset.into(), show_zero: false }
}

fn print_jump_offset<T: Into<i32>>(offset: T) -> DisplayOffset {
    DisplayOffset { offset: offset.into(), show_zero: true }
}

fn error_and_log<T, L: CoreVerifierLogger>(
    logger: &mut L,
    err: VerifierError,
) -> Result<T, VerifierError> {
    logger.log_error(&err);
    Err(err)
}

fn associate_orderings(o1: Ordering, o2: Ordering) -> Option<Ordering> {
    match (o1, o2) {
        (o1, o2) if o1 == o2 => Some(o1),
        (o, Ordering::Equal) | (Ordering::Equal, o) => Some(o),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BPF_ADD, BPF_ALU64, BPF_JEQ, BPF_K, BPF_LDX, BPF_MEM, BPF_MOV, BPF_ST, BPF_SUB, BPF_X,
    };
    use linux_uapi::{EACCES, EINVAL};
    use test_util::{assert_geq, assert_leq};

    #[test]
    fn test_type_ordering() {
        let t0 = Type::from(0);
        let t1 = Type::from(1);
        let random = Type::AnyParameter;
        let unknown_written = Type::UNKNOWN_SCALAR;
        let unwritten = Type::default();

        assert_eq!(t0.partial_cmp(&t0), Some(Ordering::Equal));
        assert_eq!(t0.partial_cmp(&t1), None);
        assert_eq!(t0.partial_cmp(&random), None);
        assert_eq!(t0.partial_cmp(&unknown_written), Some(Ordering::Less));
        assert_eq!(t0.partial_cmp(&unwritten), Some(Ordering::Less));

        assert_eq!(t1.partial_cmp(&t0), None);
        assert_eq!(t1.partial_cmp(&t1), Some(Ordering::Equal));
        assert_eq!(t1.partial_cmp(&random), None);
        assert_eq!(t1.partial_cmp(&unknown_written), Some(Ordering::Less));
        assert_eq!(t1.partial_cmp(&unwritten), Some(Ordering::Less));

        assert_eq!(random.partial_cmp(&t0), None);
        assert_eq!(random.partial_cmp(&t1), None);
        assert_eq!(random.partial_cmp(&random), Some(Ordering::Equal));
        assert_eq!(random.partial_cmp(&unknown_written), None);
        assert_eq!(random.partial_cmp(&unwritten), Some(Ordering::Less));

        assert_eq!(unknown_written.partial_cmp(&t0), Some(Ordering::Greater));
        assert_eq!(unknown_written.partial_cmp(&t1), Some(Ordering::Greater));
        assert_eq!(unknown_written.partial_cmp(&random), None);
        assert_eq!(unknown_written.partial_cmp(&unknown_written), Some(Ordering::Equal));
        assert_eq!(unknown_written.partial_cmp(&unwritten), Some(Ordering::Less));

        assert_eq!(unwritten.partial_cmp(&t0), Some(Ordering::Greater));
        assert_eq!(unwritten.partial_cmp(&t1), Some(Ordering::Greater));
        assert_eq!(unwritten.partial_cmp(&random), Some(Ordering::Greater));
        assert_eq!(unwritten.partial_cmp(&unknown_written), Some(Ordering::Greater));
        assert_eq!(unwritten.partial_cmp(&unwritten), Some(Ordering::Equal));
    }

    #[test]
    fn test_stack_ordering() {
        let mut s1 = Stack::default();
        let mut s2 = Stack::default();

        assert_eq!(s1.partial_cmp(&s2), Some(Ordering::Equal));
        s1.set(0, 0.into());
        assert_eq!(s1.partial_cmp(&s1.clone()), Some(Ordering::Equal));
        assert_eq!(s1.partial_cmp(&s2), Some(Ordering::Less));
        assert_eq!(s2.partial_cmp(&s1), Some(Ordering::Greater));
        s2.set(0, Type::UNKNOWN_SCALAR);
        assert_eq!(s1.partial_cmp(&s2), Some(Ordering::Less));
        assert_eq!(s2.partial_cmp(&s1), Some(Ordering::Greater));
        s1.set(1, 1.into());
        assert_eq!(s1.partial_cmp(&s2), Some(Ordering::Less));
        assert_eq!(s2.partial_cmp(&s1), Some(Ordering::Greater));
        s2.set(2, 1.into());
        assert_eq!(s1.partial_cmp(&s2), None);
        assert_eq!(s2.partial_cmp(&s1), None);
    }

    #[test]
    fn test_stack_set_and_retain() {
        let mut s = Stack::default();
        for index in [5, 63, 0, 9] {
            s.set(index, (index as u64).into());
        }
        let mut copy = s.clone();
        s.set(5, 5.into());
        assert!(Arc::ptr_eq(&s.data, &copy.data));
        s.set_null(&MemoryId::new(), true);
        assert!(Arc::ptr_eq(&s.data, &copy.data));
        let mut copy_to_clear = copy.clone();
        assert_eq!(Arc::strong_count(&copy.data), 3);
        copy_to_clear.retain(0);
        assert_eq!(copy_to_clear.mask, 0);
        assert!(copy_to_clear.data.is_empty());
        assert_eq!(Arc::strong_count(&copy.data), 2);
        s.set(9, Type::UNINITIALIZED);
        s.set(10, Type::UNINITIALIZED);
        s.set(63, 1.into());
        assert_eq!(copy.get(9), &Type::from(9));
        assert_eq!(copy.get(63), &Type::from(63));
        let id = MemoryId::new();
        copy.set(5, Type::NullOr { id: id.clone(), inner: Type::from(42).into() });
        copy.set_null(&id, false);
        assert_eq!(copy.get(5), &Type::from(42));
        s.retain(!(1 << 5));
        assert_eq!(s.mask, 1 | (1 << 63));
        assert_eq!(*s.data, vec![Type::from(0), Type::from(1)]);
        for index in [5, 9, 10] {
            assert_eq!(s.get(index), &Type::UNINITIALIZED);
        }
        s.retain(0);
        assert_eq!(s.mask, 0);
        assert!(s.data.is_empty());
        assert_eq!(copy.mask, 1 | (1 << 5) | (1 << 9) | (1 << 63));
    }

    #[test]
    fn test_context_ordering() {
        let mut c1 = ComputationContext::default();
        let mut c2 = ComputationContext::default();

        assert_eq!(c1, c2);
        assert_eq!(c1.partial_cmp(&c2), Some(Ordering::Equal));

        c1.resources.insert(1.into());
        assert_ne!(c1, c2);
        assert_eq!(c1.partial_cmp(&c2), None);
        assert_eq!(c2.partial_cmp(&c1), None);
        c1.resources.clear();
        assert_eq!(c1, c2);

        c1.array_bounds.insert(1.into(), 5);
        assert_eq!(c1.partial_cmp(&c2), Some(Ordering::Less));
        assert_eq!(c2.partial_cmp(&c1), Some(Ordering::Greater));

        c2.array_bounds.insert(1.into(), 7);
        assert_eq!(c1.partial_cmp(&c2), Some(Ordering::Greater));
        assert_eq!(c2.partial_cmp(&c1), Some(Ordering::Less));

        c1.array_bounds.insert(2.into(), 9);
        assert_eq!(c1.partial_cmp(&c2), None);
        assert_eq!(c2.partial_cmp(&c1), None);

        c2.array_bounds.insert(2.into(), 9);
        assert_eq!(c1.partial_cmp(&c2), Some(Ordering::Greater));
        assert_eq!(c2.partial_cmp(&c1), Some(Ordering::Less));

        c2.array_bounds.insert(3.into(), 12);
        assert_eq!(c1.partial_cmp(&c2), Some(Ordering::Greater));
        assert_eq!(c2.partial_cmp(&c1), Some(Ordering::Less));

        c1.pc = 8;
        assert_eq!(c1.partial_cmp(&c2), None);
        assert_eq!(c2.partial_cmp(&c1), None);
    }

    /// A sample of types covering the cases distinguished by `Type::partial_cmp`.
    fn sample_types() -> Vec<Type> {
        let id = MemoryId::from(1);
        vec![
            Type::UNINITIALIZED,
            Type::UNKNOWN_SCALAR,
            Type::from(0),
            Type::from(1),
            Type::from(u64::MAX),
            Type::ScalarValue(ScalarValueData::new(0, 0xff, 0, U64Range::new(0, 0xff))),
            Type::ScalarValue(ScalarValueData::new(0, 0xff, 0, U64Range::new(0, 1))),
            Type::ScalarValue(ScalarValueData::new(0, 0xff, 0xff, U64Range::new(0, 0xff))),
            Type::ScalarValue(ScalarValueData::new(0x100, 0xff, 0, U64Range::new(0x100, 0x1ff))),
            Type::PtrToMemory {
                id: id.clone(),
                offset: 0.into(),
                buffer_size: 8,
                origin: PointerOrigin::MapWritable,
            },
            Type::PtrToArray { id, offset: 1.into() },
        ]
    }

    #[test]
    fn test_known_scalars_is_necessary_for_greater_or_equal() {
        let types = sample_types();
        // Check every pair of types in r0, and in r1 with a known scalar in r0.
        for t1 in types.iter() {
            for t2 in types.iter() {
                for r0 in [None, Some(Type::from(3))] {
                    let mut c1 = ComputationContext::default();
                    let mut c2 = ComputationContext::default();
                    let index = if r0.is_some() { 1 } else { 0 };
                    if let Some(r0) = r0 {
                        c1.set_reg(0, r0.clone()).unwrap();
                        c2.set_reg(0, r0).unwrap();
                    }
                    c1.set_reg(index, t1.clone()).unwrap();
                    c2.set_reg(index, t2.clone()).unwrap();
                    let k1 = KnownScalars::new(&c1);
                    let k2 = KnownScalars::new(&c2);
                    if matches!(c1.partial_cmp(&c2), Some(Ordering::Greater | Ordering::Equal)) {
                        assert!(k1 >= k2, "{t1:?} >= {t2:?}");
                    }
                    if matches!(c1.partial_cmp(&c2), Some(Ordering::Less | Ordering::Equal)) {
                        assert!(k1 <= k2, "{t1:?} <= {t2:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_known_scalars_filters_distinct_constants() {
        let mut c1 = ComputationContext::default();
        let mut c2 = ComputationContext::default();
        c1.set_reg(7, Type::from(1)).unwrap();
        c2.set_reg(7, Type::from(2)).unwrap();
        let k1 = KnownScalars::new(&c1);
        let k2 = KnownScalars::new(&c2);
        assert_eq!(k1.partial_cmp(&k2), None);
        assert_eq!(k2.partial_cmp(&k1), None);

        // An unknown or uninitialized register may be greater than a known one, but not less.
        c2.set_reg(7, Type::UNKNOWN_SCALAR).unwrap();
        let k2 = KnownScalars::new(&c2);
        assert!(k1 < k2);
        assert!(k1 < KnownScalars::default());
    }

    #[test]
    fn test_terminating_contexts_matches_unfiltered_search() {
        // Insert contexts in a fixed pseudo random order and check that the filtered search and
        // insertion behave exactly like a plain linear search over the full comparison.
        let types = sample_types();
        let mut contexts = TerminatingContexts::default();
        let mut reference: Vec<ComputationContext> = vec![];
        let mut seed = 17usize;
        for _ in 0..200 {
            let mut context = ComputationContext::default();
            for reg in 0..3 {
                seed = seed.wrapping_mul(1103515245).wrapping_add(12345);
                context.set_reg(reg, types[(seed >> 16) % types.len()].clone()).unwrap();
            }

            let expected = reference.iter().rposition(|c| *c >= context);
            let found = contexts.find_greater_or_equal(&context).map(|found| {
                contexts.contexts.iter().position(|c| std::ptr::eq(c, found)).unwrap()
            });
            assert_eq!(found, expected);

            let dominated = reference.iter().any(|c| *c >= context);
            reference.retain(|c| c.partial_cmp(&context) != Some(Ordering::Less));
            if !dominated {
                reference.push(context.clone());
            }
            contexts.insert(context, DataDependencies::default());
            assert_eq!(contexts.contexts.len(), reference.len());
            for (c, r) in contexts.contexts.iter().zip(reference.iter()) {
                assert_eq!(&c.computation_context, r);
            }
        }
    }

    #[test]
    fn test_stack_access() {
        let mut s = Stack::default();

        // Store data in the range [8, 26) and verify that `read_data_ptr()` fails for any
        // reads outside of that range.
        assert!(s.store(StackOffset(8.into()), Type::UNKNOWN_SCALAR, DataWidth::U64).is_ok());
        assert!(s.store(StackOffset(16.into()), Type::UNKNOWN_SCALAR, DataWidth::U64).is_ok());
        assert!(s.store(StackOffset(24.into()), Type::UNKNOWN_SCALAR, DataWidth::U16).is_ok());

        for offset in 0..32 {
            for end in (offset + 1)..32 {
                assert_eq!(
                    s.read_data_ptr(StackOffset(offset.into()), (end - offset) as u64).is_ok(),
                    offset >= 8 && end <= 26
                );
            }
        }

        // Verify that overflows are handled properly.
        assert!(s.read_data_ptr(StackOffset(12.into()), u64::MAX - 2).is_err());
    }

    #[test]
    fn test_compute_range_for_bytes_swap() {
        // Build a list of interesting values. Interesting values are all possible combination of
        // bytes being either 0, max value, or an intermediary value.
        let mut values = BTreeSet::<u64>::default();
        for v1 in &[0x00, 0x1, u64::MAX] {
            for v2 in &[0x00, 0x1, u64::MAX] {
                for v3 in &[0x00, 0x1, u64::MAX] {
                    values.insert(U64Range::assemble_slices((*v1, *v2, *v3), 1, 1));
                }
            }
        }
        // Replace the second byte of old by the first byte of new and return the result.
        let store = |old: u64, new: u64| (old & !0xff00) | ((new & 0xff) << 8);

        for old in &values {
            for new in &values {
                let s = store(*old, *new);
                for min_old in values.iter().filter(|v| *v <= old) {
                    for min_new in values.iter().filter(|v| *v <= new) {
                        for max_old in values.iter().filter(|v| *v >= old) {
                            for max_new in values.iter().filter(|v| *v >= new) {
                                let range = U64Range::compute_range_for_bytes_swap(
                                    U64Range::new(*min_old, *max_old),
                                    U64Range::new(*min_new, *max_new),
                                    1,
                                    0,
                                    1,
                                );
                                assert_leq!(range.min, s);
                                assert_geq!(range.max, s);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn test_type_constraint_ge_gt() {
        let mut context = ComputationContext::default();
        let (new_lhs, new_rhs) = Type::constraint(
            &mut context,
            JumpType::Ge,
            JumpWidth::W64,
            Type::UNKNOWN_SCALAR,
            Type::from(10),
        )
        .unwrap();

        if let Type::ScalarValue(data1) = new_lhs {
            assert_eq!(data1.min(), 10);
            assert_eq!(data1.max(), u64::MAX);
        } else {
            panic!("Expected ScalarValue");
        }

        if let Type::ScalarValue(data2) = new_rhs {
            assert_eq!(data2.min(), 10);
            assert_eq!(data2.max(), 10);
        } else {
            panic!("Expected ScalarValue");
        }

        let (new_lhs, _) = Type::constraint(
            &mut context,
            JumpType::Gt,
            JumpWidth::W64,
            Type::UNKNOWN_SCALAR,
            Type::from(10),
        )
        .unwrap();

        if let Type::ScalarValue(data1) = new_lhs {
            assert_eq!(data1.min(), 11);
            assert_eq!(data1.max(), u64::MAX);
        } else {
            panic!("Expected ScalarValue");
        }
    }

    #[test]
    fn test_type_constraint_lt_le() {
        let mut context = ComputationContext::default();
        let (new_lhs, _) = Type::constraint(
            &mut context,
            JumpType::Lt,
            JumpWidth::W64,
            Type::UNKNOWN_SCALAR,
            Type::from(10),
        )
        .unwrap();

        if let Type::ScalarValue(data1) = new_lhs {
            assert_eq!(data1.min(), 0);
            assert_eq!(data1.max(), 9);
        } else {
            panic!("Expected ScalarValue");
        }

        let (new_lhs, _) = Type::constraint(
            &mut context,
            JumpType::Le,
            JumpWidth::W64,
            Type::UNKNOWN_SCALAR,
            Type::from(10),
        )
        .unwrap();

        if let Type::ScalarValue(data1) = new_lhs {
            assert_eq!(data1.min(), 0);
            assert_eq!(data1.max(), 10);
        } else {
            panic!("Expected ScalarValue");
        }
    }

    #[test]
    fn test_type_constraint_w32() {
        let mut context = ComputationContext::default();
        let (new_lhs, _) = Type::constraint(
            &mut context,
            JumpType::Eq,
            JumpWidth::W32,
            Type::ScalarValue(ScalarValueData::UNKNOWN_WRITTEN),
            Type::from(10),
        )
        .unwrap();
        if let Type::ScalarValue(data1) = new_lhs {
            assert_eq!(data1.min(), 10);
            assert_eq!(data1.max(), 0xffff_ffff_0000_000a);
        } else {
            panic!("Expected ScalarValue");
        }
    }

    #[test]
    fn test_type_constraint_w32_straddling_min() {
        // A 32-bit equality only constrains the low 32 bits. When the comparison
        // partner's range straddles 2^32 (min <= U32_MAX < max), its low 32 bits
        // can be smaller than its minimum, so the other register's minimum must
        // not be raised. `data1` is in [0, 0x40]; `data2` is in [0x30, u64::MAX].
        // On the equal branch `data1` can still be 0 (e.g. when `data2 == 2^32`,
        // whose low 32 bits are 0), so its minimum must remain 0.
        let mut context = ComputationContext::default();
        let data1 = ScalarValueData::new(0, u64::MAX, 0, U64Range::new(0, 0x40));
        let data2 = ScalarValueData::new(0, u64::MAX, 0, U64Range::new(0x30, u64::MAX));
        let (new_lhs, _) = Type::constraint(
            &mut context,
            JumpType::Eq,
            JumpWidth::W32,
            Type::ScalarValue(data1),
            Type::ScalarValue(data2),
        )
        .unwrap();
        if let Type::ScalarValue(data) = new_lhs {
            assert_eq!(data.min(), 0);
            assert_eq!(data.max(), 0x40);
        } else {
            panic!("Expected ScalarValue");
        }
    }

    #[test]
    fn test_type_constraint_null_or() {
        let mut context = ComputationContext::default();
        let id = MemoryId::new();
        let null_or = Type::NullOr { id: id.clone(), inner: Arc::new(Type::UNKNOWN_SCALAR) };
        let (new_lhs, _) =
            Type::constraint(&mut context, JumpType::Eq, JumpWidth::W64, null_or, Type::from(0))
                .unwrap();
        if let Type::ScalarValue(data) = new_lhs {
            assert_eq!(data.value, 0);
        } else {
            panic!("Expected zero ScalarValue");
        }
    }

    #[test]
    fn test_type_constraint_array_bounds() {
        let mut context = ComputationContext::default();
        let id = MemoryId::new();
        let _ = Type::constraint(
            &mut context,
            JumpType::Le,
            JumpWidth::W64,
            Type::PtrToArray { id: id.clone(), offset: 22.into() },
            Type::PtrToEndArray { id: id.clone() },
        )
        .unwrap();
        assert_eq!(context.array_bounds.get(&id), Some(&22));
    }

    fn make_verification_context() -> VerificationContext {
        VerificationContext::new(
            CallingContext::default(),
            false,
            vec![EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0)],
            vec![None],
        )
    }

    /// Verifies that multiple invocations returning PtrToMemory receive
    /// distinct MemoryIds to prevent ASLR pointer arithmetic between separate
    /// allocations, while still matching the static parameter templates.
    #[test]
    fn test_resolve_return_value_unique_ids() {
        let mut verification_context = make_verification_context();
        let comp_ctx = ComputationContext::default();

        let static_id = MemoryId::from_raw(42);
        let ret_template = Type::PtrToMemory {
            id: static_id.clone(),
            offset: 0.into(),
            buffer_size: 64,
            origin: PointerOrigin::KernelReadOnly,
        };

        let mut next1 = ComputationContext::default();
        let t1 = comp_ctx
            .resolve_return_value(&mut verification_context, &ret_template, &mut next1)
            .unwrap();
        let mut next2 = ComputationContext::default();
        let t2 = comp_ctx
            .resolve_return_value(&mut verification_context, &ret_template, &mut next2)
            .unwrap();

        assert_ne!(t1, t2);
        let (Type::PtrToMemory { id: id1, .. }, Type::PtrToMemory { id: id2, .. }) = (&t1, &t2)
        else {
            panic!("Expected PtrToMemory");
        };
        assert_ne!(id1, id2);
        assert!(static_id.matches(id1));
        assert!(static_id.matches(id2));
    }

    /// Verifies that multiple releasable allocations are tracked individually
    /// in resources, releasing one does not remove the other, and passing a
    /// released resource to a helper parameter is rejected.
    #[test]
    fn test_resolve_return_value_releasable_resource_tracking() {
        let mut verification_context = make_verification_context();
        let comp_ctx = ComputationContext::default();

        let static_id = MemoryId::from_raw(99);
        let releasable_template = Type::ReleasableParameter {
            id: static_id.clone(),
            inner: Box::new(Type::PtrToMemory {
                id: static_id.clone(),
                offset: 0.into(),
                buffer_size: 64,
                origin: PointerOrigin::KernelReadOnly,
            }),
        };

        let mut next = ComputationContext::default();
        let t1 = comp_ctx
            .resolve_return_value(&mut verification_context, &releasable_template, &mut next)
            .unwrap();
        let t2 = comp_ctx
            .resolve_return_value(&mut verification_context, &releasable_template, &mut next)
            .unwrap();

        assert_eq!(next.resources.len(), 2);
        let (Type::Releasable { id: id1, .. }, Type::Releasable { id: id2, .. }) = (&t1, &t2)
        else {
            panic!("Expected Releasable");
        };
        assert_ne!(id1, id2);
        assert!(next.resources.contains(id1));
        assert!(next.resources.contains(id2));

        // Release one
        let mut next_after_free = next.clone();
        t1.match_parameter_type(
            &verification_context,
            &comp_ctx,
            "test_free",
            &Type::ReleaseParameter { id: static_id.clone() },
            0,
            &mut next_after_free,
        )
        .unwrap();
        assert_eq!(next_after_free.resources.len(), 1);
        assert!(!next_after_free.resources.contains(id1));
        assert!(next_after_free.resources.contains(id2));

        // Passing released t1 to general helper must fail
        let mut next_uaf = next_after_free.clone();
        let err = t1.match_parameter_type(
            &verification_context,
            &comp_ctx,
            "test_helper",
            &Type::MemoryParameter {
                size: MemoryParameterSize::Value(64),
                input: true,
                output: false,
            },
            0,
            &mut next_uaf,
        );
        assert_eq!(err, Err(VerifierErrorKind::UseAfterRelease));

        // Passing released t1 to ContextParameter or AnyParameter must also report UseAfterRelease.
        assert_eq!(
            t1.match_parameter_type(
                &verification_context,
                &comp_ctx,
                "test_ctx",
                &Type::ContextParameter { parameter_index: 0 },
                0,
                &mut next_after_free.clone(),
            ),
            Err(VerifierErrorKind::UseAfterRelease),
        );
        assert_eq!(
            t1.match_parameter_type(
                &verification_context,
                &comp_ctx,
                "test_any",
                &Type::AnyParameter,
                0,
                &mut next_after_free.clone(),
            ),
            Err(VerifierErrorKind::UseAfterRelease),
        );

        // Releasing an already-released resource reports DoubleRelease even at a non-zero offset.
        let t1_offset = t1.with_offset(8.into());
        assert_eq!(
            t1_offset.match_parameter_type(
                &verification_context,
                &comp_ctx,
                "test_free",
                &Type::ReleaseParameter { id: static_id },
                0,
                &mut next_after_free.clone(),
            ),
            Err(VerifierErrorKind::DoubleRelease),
        );

        // Comparing an unreleased Releasable pointer for 64-bit equality with an unrelated pointer
        // must preserve the Releasable wrapper on `t2`.
        let other_ptr = Type::PtrToMemory {
            id: MemoryId::new(),
            offset: 0.into(),
            buffer_size: 64,
            origin: PointerOrigin::KernelReadOnly,
        };
        assert_eq!(
            Type::constraint(
                &mut next_after_free,
                JumpType::Eq,
                JumpWidth::W64,
                other_ptr.clone(),
                t2.clone(),
            ),
            Ok((other_ptr, t2)),
        );
    }

    #[test]
    fn ptr_to_struct_ordering() {
        let desc1 = Arc::new(StructDescriptor {
            fields: vec![
                FieldDescriptor { offset: 0, field_type: FieldType::Scalar { size: 4 } },
                FieldDescriptor { offset: 4, field_type: FieldType::MutableScalar { size: 4 } },
            ],
        });
        let desc1_same_contents = Arc::new(StructDescriptor {
            fields: vec![
                FieldDescriptor { offset: 0, field_type: FieldType::Scalar { size: 4 } },
                FieldDescriptor { offset: 4, field_type: FieldType::MutableScalar { size: 4 } },
            ],
        });
        let desc_other = Arc::new(StructDescriptor {
            fields: vec![FieldDescriptor { offset: 0, field_type: FieldType::Scalar { size: 4 } }],
        });

        let id = MemoryId::from_raw(1);
        let ptr_a =
            Type::PtrToStruct { id: id.clone(), offset: 0.into(), descriptor: Arc::clone(&desc1) };
        let ptr_b_shared_arc =
            Type::PtrToStruct { id: id.clone(), offset: 0.into(), descriptor: Arc::clone(&desc1) };
        let ptr_c_distinct_arc = Type::PtrToStruct {
            id: id.clone(),
            offset: 0.into(),
            descriptor: Arc::clone(&desc1_same_contents),
        };
        let ptr_different_offset =
            Type::PtrToStruct { id: id.clone(), offset: 4.into(), descriptor: Arc::clone(&desc1) };
        let ptr_other_desc =
            Type::PtrToStruct { id, offset: 0.into(), descriptor: Arc::clone(&desc_other) };

        // Shared Arc (pointer-equal fast path) and distinct Arc with equal fields both compare
        // Equal.
        assert_eq!(ptr_a.partial_cmp(&ptr_b_shared_arc), Some(Ordering::Equal));
        assert_eq!(ptr_a.partial_cmp(&ptr_c_distinct_arc), Some(Ordering::Equal));
        assert_eq!(ptr_a.partial_cmp(&ptr_different_offset), None);
        assert_eq!(ptr_a.partial_cmp(&ptr_other_desc), None);

        // Non-scalars are strictly narrower than UNINITIALIZED and incomparable with initialized
        // or narrowed uninitialized scalars.
        let narrowed_uninit = Type::ScalarValue(ScalarValueData::UNINITIALIZED & 7.into());
        assert_eq!(ptr_a.partial_cmp(&Type::UNINITIALIZED), Some(Ordering::Less));
        assert_eq!(Type::UNINITIALIZED.partial_cmp(&ptr_a), Some(Ordering::Greater));
        assert_eq!(ptr_a.partial_cmp(&Type::UNKNOWN_SCALAR), None);
        assert_eq!(Type::UNKNOWN_SCALAR.partial_cmp(&ptr_a), None);
        assert_eq!(ptr_a.partial_cmp(&narrowed_uninit), None);
        assert_eq!(narrowed_uninit.partial_cmp(&ptr_a), None);

        // Narrowed uninitialized scalar (`unwritten_mask == u64::MAX`, `urange == [0, 7]`) is
        // strictly narrower than `Type::UNINITIALIZED`, broader than `5`, and incomparable with
        // out-of-range `1000`.
        assert_eq!(Type::UNINITIALIZED.partial_cmp(&narrowed_uninit), Some(Ordering::Greater));
        assert_eq!(narrowed_uninit.partial_cmp(&Type::UNINITIALIZED), Some(Ordering::Less));
        assert_eq!(narrowed_uninit.partial_cmp(&Type::from(5)), Some(Ordering::Greater));
        assert_eq!(Type::from(5).partial_cmp(&narrowed_uninit), Some(Ordering::Less));
        assert_eq!(narrowed_uninit.partial_cmp(&Type::from(1000)), None);
        assert_eq!(Type::from(1000).partial_cmp(&narrowed_uninit), None);
    }

    #[test]
    fn stack_ordering_disjoint_and_overlapping_keys() {
        let mut s_broad = Stack::default();
        let mut s_narrow = Stack::default();

        // Populate s_narrow at keys 1, 3, 5; keep s_broad empty (all UNINITIALIZED).
        s_narrow.set(1, Type::from(10));
        s_narrow.set(3, Type::from(20));
        s_narrow.set(5, Type::from(30));
        assert_eq!(s_broad.partial_cmp(&s_narrow), Some(Ordering::Greater));
        assert_eq!(s_narrow.partial_cmp(&s_broad), Some(Ordering::Less));

        // Add middle key 3 to s_broad with a broader type (UNKNOWN_SCALAR > 20).
        // s_narrow has an earlier key (1 < 3) and a later key (5 > 3), exercising both
        // `Ordering::Greater` on `k1.cmp(k2)` and `(None, Some(_))` after `s_broad` is exhausted.
        s_broad.set(3, Type::UNKNOWN_SCALAR);
        assert_eq!(s_broad.partial_cmp(&s_narrow), Some(Ordering::Greater));
        assert_eq!(s_narrow.partial_cmp(&s_broad), Some(Ordering::Less));

        // Setting a slot to UNINITIALIZED removes it from the map and preserves the ordering,
        // whereas a narrowed uninitialized scalar stays in the map and is strictly narrower than
        // an empty (all UNINITIALIZED) stack.
        s_broad.set(3, Type::UNINITIALIZED);
        assert!(s_broad.data.is_empty());
        assert_eq!(s_broad.partial_cmp(&s_narrow), Some(Ordering::Greater));
        let mut s_narrowed_uninit = Stack::default();
        s_narrowed_uninit.set(0, Type::ScalarValue(ScalarValueData::UNINITIALIZED & 7.into()));
        assert_eq!(s_broad.partial_cmp(&s_narrowed_uninit), Some(Ordering::Greater));
        assert_eq!(s_narrowed_uninit.partial_cmp(&s_broad), Some(Ordering::Less));

        // Conflicting orderings at overlapping keys must return None.
        s_broad.set(1, Type::from(10));
        s_broad.set(3, Type::UNKNOWN_SCALAR);
        s_broad.set(5, Type::from(99));
        assert_eq!(s_broad.partial_cmp(&s_narrow), None);
        assert_eq!(s_narrow.partial_cmp(&s_broad), None);
    }

    #[test]
    fn test_verifier_logger_is_enabled() {
        struct LimitedLogger {
            max_lines: usize,
            lines: Vec<String>,
        }

        impl VerifierLogger for LimitedLogger {
            fn is_enabled(&self) -> bool {
                self.lines.len() < self.max_lines
            }

            fn log(&mut self, line: &[u8]) {
                assert!(line.is_ascii());
                self.lines.push(std::str::from_utf8(line).unwrap().to_string());
            }
        }

        let code = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 0, 0, 0, 1),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];

        let mut full_logger = LimitedLogger { max_lines: usize::MAX, lines: vec![] };
        verify_program(code.clone(), CallingContext::default(), &mut full_logger).unwrap();
        assert_eq!(
            full_logger.lines,
            vec!["0: (b7) mov %r0, 0x0", "1: (07) add %r0, 0x1", "2: (95) exit"]
        );

        let mut capped_logger = LimitedLogger { max_lines: 2, lines: vec![] };
        verify_program(code, CallingContext::default(), &mut capped_logger).unwrap();
        assert_eq!(capped_logger.lines, vec!["0: (b7) mov %r0, 0x0", "1: (07) add %r0, 0x1"]);
    }

    /// Verifies that memory store instructions to read-only memory pointers are
    /// rejected, while stores to writable pointers succeed.
    #[test]
    fn test_read_only_map_value_store() {
        let mut context = make_verification_context();
        let mut next = ComputationContext::default();

        let ptr_with_origin = |origin| Type::PtrToMemory {
            id: MemoryId::new(),
            offset: 0.into(),
            buffer_size: 4,
            origin,
        };

        let u32_field = Field::new(0, DataWidth::U32);

        // Store to read-only memory must fail.
        let ro_map_ptr = ptr_with_origin(PointerOrigin::MapReadOnly);
        let err = next.store_memory(&mut context, 0, &ro_map_ptr, u32_field, Type::from(42));
        assert_eq!(err, Err(VerifierErrorKind::WriteToReadOnlyMemory));

        let ro_kernel_ptr = ptr_with_origin(PointerOrigin::KernelReadOnly);
        let err = next.store_memory(&mut context, 0, &ro_kernel_ptr, u32_field, Type::from(42));
        assert_eq!(err, Err(VerifierErrorKind::WriteToReadOnlyMemory));

        // Store to writable memory must succeed.
        let rw_map_ptr = ptr_with_origin(PointerOrigin::MapWritable);
        let res = next.store_memory(&mut context, 0, &rw_map_ptr, u32_field, Type::from(42));
        assert!(res.is_ok());

        let rw_kernel_ptr = ptr_with_origin(PointerOrigin::KernelWritable);
        let res = next.store_memory(&mut context, 0, &rw_kernel_ptr, u32_field, Type::from(42));
        assert!(res.is_ok());
    }

    /// Verifies that atomic operations are only allowed on naturally aligned
    /// addresses within the stack or a map value.
    #[test]
    fn test_atomic_access_checks() {
        let context = ComputationContext::default();

        let ptr_to_memory = |offset: ScalarValueData, origin| Type::PtrToMemory {
            id: MemoryId::new(),
            offset,
            buffer_size: 64,
            origin,
        };
        let ptr_to_stack =
            |offset: i16| Type::PtrToStack { offset: StackOffset::default().add(offset) };
        // An offset that is either 0 or 1: its low bit is unknown.
        let unknown_low_bit = ScalarValueData::new(0, 1, 0, U64Range::new(0, 1));
        // An offset that is either 0 or 8: its low 3 bits are known to be 0.
        let unknown_high_bits = ScalarValueData::new(0, 8, 0, U64Range::new(0, 8));

        let u32_field = |offset| Field::new(offset, DataWidth::U32);
        let u64_field = |offset| Field::new(offset, DataWidth::U64);

        // Aligned accesses to map values and the stack are allowed.
        for origin in [PointerOrigin::MapWritable, PointerOrigin::MapReadOnly] {
            let ptr = ptr_to_memory(0.into(), origin);
            assert_eq!(context.check_atomic_access(&ptr, u64_field(8)), Ok(()));
            assert_eq!(context.check_atomic_access(&ptr, u32_field(4)), Ok(()));
            let ptr = ptr_to_memory(4.into(), origin);
            assert_eq!(context.check_atomic_access(&ptr, u64_field(4)), Ok(()));
            assert_eq!(context.check_atomic_access(&ptr, u32_field(-4)), Ok(()));
            let ptr = ptr_to_memory(unknown_high_bits, origin);
            assert_eq!(context.check_atomic_access(&ptr, u64_field(16)), Ok(()));
        }
        assert_eq!(context.check_atomic_access(&ptr_to_stack(-8), u64_field(0)), Ok(()));
        assert_eq!(context.check_atomic_access(&ptr_to_stack(-4), u32_field(-4)), Ok(()));

        // Misaligned accesses are rejected, including when the alignment cannot
        // be proven because the low bits of the offset are unknown.
        let map_ptr = ptr_to_memory(0.into(), PointerOrigin::MapWritable);
        assert_eq!(
            context.check_atomic_access(&map_ptr, u64_field(4)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );
        assert_eq!(
            context.check_atomic_access(&map_ptr, u32_field(2)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );
        let map_ptr = ptr_to_memory(4.into(), PointerOrigin::MapWritable);
        assert_eq!(
            context.check_atomic_access(&map_ptr, u64_field(0)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );
        let map_ptr = ptr_to_memory(unknown_low_bit, PointerOrigin::MapWritable);
        assert_eq!(
            context.check_atomic_access(&map_ptr, u64_field(0)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );
        assert_eq!(
            context.check_atomic_access(&ptr_to_stack(-6), u32_field(0)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );
        assert_eq!(
            context.check_atomic_access(&ptr_to_stack(-8), u64_field(4)),
            Err(VerifierErrorKind::MisalignedAtomicAccess)
        );

        // Atomic accesses to other kinds of memory are rejected, even when
        // aligned.
        for origin in [PointerOrigin::KernelWritable, PointerOrigin::KernelReadOnly] {
            let ptr = ptr_to_memory(0.into(), origin);
            assert_eq!(
                context.check_atomic_access(&ptr, u64_field(8)),
                Err(VerifierErrorKind::AtomicAccessNotAllowed)
            );
        }
        assert_eq!(
            context.check_atomic_access(&Type::from(0), u64_field(0)),
            Err(VerifierErrorKind::AtomicAccessNotAllowed)
        );
    }

    #[test]
    fn test_struct_access_pc() {
        let descriptor = Arc::new(StructDescriptor {
            fields: vec![
                FieldDescriptor { offset: 0, field_type: FieldType::MutableScalar { size: 4 } },
                FieldDescriptor { offset: 4, field_type: FieldType::Scalar { size: 4 } },
                FieldDescriptor { offset: 8, field_type: FieldType::MutableScalar { size: 4 } },
                FieldDescriptor {
                    offset: 12,
                    field_type: FieldType::PtrToMemory {
                        is_32_bit: true,
                        id: MemoryId::from_raw(20),
                        buffer_size: 64,
                    },
                },
            ],
        });
        let memory_id = MemoryId::from_raw(1);
        let ptr = Type::PtrToStruct { id: memory_id.clone(), offset: 0.into(), descriptor };
        let calling_context = CallingContext { args: vec![ptr], ..CallingContext::default() };

        // Instructions:
        // PC 0: r0 = 0
        // PC 1: r2 = 42
        // PC 2: stw [r1 + 0], 10 (BPF_ST - store to offset 0)
        // PC 3: ldxw r3, [r1 + 4] (BPF_LDX - load scalar from offset 4 right after store at PC 2)
        // PC 4: stxw [r1 + 8], r2 (BPF_STX - store to offset 8)
        // PC 5: ldxw r4, [r1 + 12] (BPF_LDX - load 32-bit ptr from offset 12 right after store at PC 4)
        // PC 6: exit
        let code = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, 42),
            EbpfInstruction::new(BPF_ST | BPF_MEM | BPF_W, 1, 0, 0, 10),
            EbpfInstruction::new(BPF_LDX | BPF_MEM | BPF_W, 3, 1, 4, 0),
            EbpfInstruction::new(BPF_STX | BPF_MEM | BPF_W, 1, 2, 8, 0),
            EbpfInstruction::new(BPF_LDX | BPF_MEM | BPF_W, 4, 1, 12, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];

        let program = verify_program(code, calling_context, &mut NullVerifierLogger)
            .expect("verification failed");

        assert_eq!(
            program.struct_access_instructions(),
            &[
                StructAccess {
                    pc: 2,
                    memory_id: memory_id.clone(),
                    field_offset: 0,
                    is_32_bit_ptr_load: false,
                },
                StructAccess {
                    pc: 3,
                    memory_id: memory_id.clone(),
                    field_offset: 4,
                    is_32_bit_ptr_load: false,
                },
                StructAccess {
                    pc: 4,
                    memory_id: memory_id.clone(),
                    field_offset: 8,
                    is_32_bit_ptr_load: false,
                },
                StructAccess {
                    pc: 5,
                    memory_id: memory_id.clone(),
                    field_offset: 12,
                    is_32_bit_ptr_load: true,
                },
            ]
        );
    }

    #[test]
    fn test_mixed_struct_and_non_struct_memory_access() {
        let make_context = || {
            let descriptor = Arc::new(StructDescriptor {
                fields: vec![
                    FieldDescriptor { offset: 0, field_type: FieldType::MutableScalar { size: 4 } },
                    FieldDescriptor { offset: 4, field_type: FieldType::MutableScalar { size: 4 } },
                ],
            });
            CallingContext {
                args: vec![
                    Type::PtrToStruct { id: MemoryId::from_raw(1), offset: 0.into(), descriptor },
                    Type::PtrToMemory {
                        id: MemoryId::from_raw(2),
                        offset: 0.into(),
                        buffer_size: 8,
                        origin: PointerOrigin::KernelWritable,
                    },
                    Type::UNKNOWN_SCALAR,
                ],
                ..CallingContext::default()
            }
        };

        // Mixing `PtrToStruct` (`r1`) and `PtrToMemory` (`r2`) at a single load PC fails with
        // `InconsistentMemoryAccess` (`EINVAL`).
        let mixed_load = vec![
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 3, 0, 1, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 2, 0, 0),
            EbpfInstruction::new(BPF_LDX | BPF_MEM | BPF_W, 0, 1, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        let err = verify_program(mixed_load, make_context(), &mut NullVerifierLogger).unwrap_err();
        assert_eq!(
            err,
            VerifierError { kind: VerifierErrorKind::InconsistentMemoryAccess, pc: Some(2) }
        );
        assert_eq!(err.errno(), EINVAL);

        // Mixing `PtrToStruct` (`r1`) and `PtrToMemory` (`r2`) at a single store PC fails with
        // `InconsistentMemoryAccess` (`EINVAL`).
        let mixed_store = vec![
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 3, 0, 1, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 2, 0, 0),
            EbpfInstruction::new(BPF_ST | BPF_MEM | BPF_W, 1, 0, 0, 7),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        let err = verify_program(mixed_store, make_context(), &mut NullVerifierLogger).unwrap_err();
        assert_eq!(
            err,
            VerifierError { kind: VerifierErrorKind::InconsistentMemoryAccess, pc: Some(2) }
        );
        assert_eq!(err.errno(), EINVAL);

        // Accessing two different `PtrToStruct` field offsets at the same PC fails with
        // `InconsistentStructFieldAccess` (`EACCES`).
        let inconsistent_struct_field = vec![
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 3, 0, 1, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, 4),
            EbpfInstruction::new(BPF_LDX | BPF_MEM | BPF_W, 0, 1, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        let err =
            verify_program(inconsistent_struct_field, make_context(), &mut NullVerifierLogger)
                .unwrap_err();
        assert_eq!(
            err,
            VerifierError { kind: VerifierErrorKind::InconsistentStructFieldAccess, pc: Some(2) }
        );
        assert_eq!(err.errno(), EACCES);
    }

    #[test]
    fn test_ptr_to_array_max_packet_offset() {
        let make_context = || {
            let id = MemoryId::new();
            CallingContext {
                args: vec![
                    Type::PtrToArray { id: id.clone(), offset: 0.into() },
                    Type::PtrToEndArray { id },
                ],
                ..CallingContext::default()
            }
        };

        // `offset == MAX_PACKET_OFFSET` (`0xffff`) is accepted, as is subtracting back within
        // `[0, MAX_PACKET_OFFSET]`.
        let ok_at_max = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, MAX_PACKET_OFFSET as i32),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert!(verify_program(ok_at_max, make_context(), &mut NullVerifierLogger).is_ok());

        let ok_sub_from_max = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, MAX_PACKET_OFFSET as i32),
            EbpfInstruction::new(BPF_ALU64 | BPF_SUB | BPF_K, 1, 0, 0, MAX_PACKET_OFFSET as i32),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert!(verify_program(ok_sub_from_max, make_context(), &mut NullVerifierLogger).is_ok());

        // `offset == MAX_PACKET_OFFSET + 1` (`0x10000`) directly via `add %r1, 0x10000` fails with
        // `PointerOffsetOverflow`.
        let err_direct_over_max = vec![
            EbpfInstruction::new(
                BPF_ALU64 | BPF_ADD | BPF_K,
                1,
                0,
                0,
                (MAX_PACKET_OFFSET + 1) as i32,
            ),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_direct_over_max, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::PointerOffsetOverflow, pc: Some(0) })
        );

        // Reaching `0x10000` via `0xffff + 1` fails with `PointerOffsetOverflow` at the second
        // `add`.
        let err_step_over_max = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, MAX_PACKET_OFFSET as i32),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, 1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_step_over_max, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::PointerOffsetOverflow, pc: Some(1) })
        );

        // Negative immediate (`add %r1, -1`, sign-extended to `u64::MAX`) and `sub %r1, -1` at
        // `0xffff` both fail with `PointerOffsetOverflow`.
        let err_negative_add = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, -1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_negative_add, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::PointerOffsetOverflow, pc: Some(0) })
        );

        let err_negative_sub = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, MAX_PACKET_OFFSET as i32),
            EbpfInstruction::new(BPF_ALU64 | BPF_SUB | BPF_K, 1, 0, 0, -1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_negative_sub, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::PointerOffsetOverflow, pc: Some(1) })
        );
    }

    #[test]
    fn test_mem_param_stack_size_wraparound() {
        static READ_MEM_HELPER: std::sync::LazyLock<HelperDefinition> =
            std::sync::LazyLock::new(|| HelperDefinition {
                index: 1,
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
            });
        static WRITE_MEM_HELPER: std::sync::LazyLock<HelperDefinition> =
            std::sync::LazyLock::new(|| HelperDefinition {
                index: 2,
                name: "write_mem",
                signature: FunctionSignatureBuilder {
                    args: vec![
                        Type::MemoryParameter {
                            size: MemoryParameterSize::Reference { index: 1 },
                            input: false,
                            output: true,
                        },
                        Type::ScalarValueParameter,
                    ],
                    return_value: Type::UNKNOWN_SCALAR,
                    invalidate_array_bounds: false,
                }
                .build(),
            });
        static UNTOUCHED_MEM_HELPER: std::sync::LazyLock<HelperDefinition> =
            std::sync::LazyLock::new(|| HelperDefinition {
                index: 3,
                name: "untouched_mem",
                signature: FunctionSignatureBuilder {
                    args: vec![
                        Type::MemoryParameter {
                            size: MemoryParameterSize::Reference { index: 1 },
                            input: false,
                            output: false,
                        },
                        Type::ScalarValueParameter,
                    ],
                    return_value: Type::UNKNOWN_SCALAR,
                    invalidate_array_bounds: false,
                }
                .build(),
            });

        let make_context = || CallingContext {
            args: vec![Type::UNKNOWN_SCALAR],
            helpers: HashMap::from([
                (1, &*READ_MEM_HELPER),
                (2, &*WRITE_MEM_HELPER),
                (3, &*UNTOUCHED_MEM_HELPER),
            ]),
            ..CallingContext::default()
        };

        // At offset `r10 - 8` (`504`), passing `size = -504` (`u64::MAX - 503`) would wrap
        // `504 + size` modulo 2^64 to `0 <= BPF_STACK_SIZE` without the `size > BPF_STACK_SIZE`
        // guard, returning `StackAccessOutOfBounds` from `read_data_ptr`/`write_data_ptr` (or `Ok`
        // when neither `input` nor `output` is set) instead of `OutOfBoundsMemoryAccess`.
        for helper_id in [1, 2, 3] {
            let code = vec![
                EbpfInstruction::new(BPF_ST | BPF_MEM | BPF_DW, 10, 0, -8, 0),
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 10, 0, 0),
                EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, -8),
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, -504),
                EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, helper_id),
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            ];
            assert_eq!(
                verify_program(code, make_context(), &mut NullVerifierLogger).err(),
                Some(VerifierError {
                    kind: VerifierErrorKind::OutOfBoundsMemoryAccess,
                    pc: Some(4),
                }),
                "helper {helper_id} should reject wrapped stack buffer size with OutOfBoundsMemoryAccess",
            );
        }

        // `size == 0` at a valid constant stack offset (`r10 - 8`) succeeds, whereas `r10`
        // (`offset == BPF_STACK_SIZE`) and variable offsets are rejected by `check_valid_offset`.
        let ok_zero_size = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 10, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 1, 0, 0, -8),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, 1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert!(verify_program(ok_zero_size, make_context(), &mut NullVerifierLogger).is_ok());

        let err_zero_size_at_r10 = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 10, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, 1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_zero_size_at_r10, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::StackAccessOutOfBounds, pc: Some(2) })
        );

        let err_zero_size_var_offset = vec![
            EbpfInstruction::new(BPF_ALU64 | crate::BPF_AND | BPF_K, 1, 0, 0, 7),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 3, 10, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 3, 0, 0, -16),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_X, 3, 1, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 3, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, 1),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert_eq!(
            verify_program(err_zero_size_var_offset, make_context(), &mut NullVerifierLogger).err(),
            Some(VerifierError { kind: VerifierErrorKind::VariableStackOffset, pc: Some(6) })
        );
    }

    #[test]
    fn test_constraint_and_comp_eq_disjoint_known_bits() {
        let mut comp_ctx = ComputationContext::default();

        // Disjoint 64-bit scalars in `Type::constraint` must preserve `(type1, type2)` rather than
        // falling through to `(type1.clone(), type1)` and overwriting `type2`.
        let even = Type::from(2u64);
        let odd_1_or_3 = Type::ScalarValue(ScalarValueData::new(1, 2, 0, U64Range::new(1, 3)));
        assert_eq!(
            Type::constraint(
                &mut comp_ctx,
                JumpType::Eq,
                JumpWidth::W64,
                even.clone(),
                odd_1_or_3.clone()
            ),
            Ok((even, odd_1_or_3)),
        );

        // Disjoint same-base pointer offsets in `constrain_equal_offsets` must also preserve both
        // pointers' original offsets.
        let id = MemoryId::new();
        let ptr1 = Type::PtrToMemory {
            id: id.clone(),
            offset: 2u64.into(),
            buffer_size: 16,
            origin: PointerOrigin::MapWritable,
        };
        let ptr2 = Type::PtrToMemory {
            id,
            offset: ScalarValueData::new(1, 2, 0, U64Range::new(1, 3)),
            buffer_size: 16,
            origin: PointerOrigin::MapWritable,
        };
        assert_eq!(
            Type::constraint(
                &mut comp_ctx,
                JumpType::Eq,
                JumpWidth::W64,
                ptr1.clone(),
                ptr2.clone()
            ),
            Ok((ptr1, ptr2)),
        );

        // `JumpWidth::W32` with `data1` straddling `2^32` (`[0xffff_ffff, 0x1_0000_0002]`): low
        // 32-bit comparison against `3` can match in 32-bit projections, yet `{k*2^32 + 3}` has
        // empty intersection with `[0xffff_ffff, 0x1_0000_0002]`, so `Type::constraint` must leave
        // `(type1, type2)` unchanged rather than constructing an invalid `ScalarValueData`.
        let straddling = Type::ScalarValue(ScalarValueData::new(
            0,
            u64::MAX,
            0,
            U64Range::new(0xffff_ffff, 0x1_0000_0002),
        ));
        let three = Type::from(3u64);
        assert_eq!(
            Type::constraint(
                &mut comp_ctx,
                JumpType::Eq,
                JumpWidth::W32,
                straddling.clone(),
                three.clone()
            ),
            Ok((straddling, three)),
        );

        // Shared `common_mask` prefix (`[4, 5]` vs `{2, 6}`) and bit-`b` gap (`[2, 4]` vs `{1, 5}`).
        let prefix_x = ScalarValueData::new(0, 7, 0, U64Range::new(4, 5));
        let prefix_y = ScalarValueData::new(2, 4, 0, U64Range::new(2, 6));
        assert_eq!(comp_eq64(prefix_x, prefix_y), Ok(Some(false)));
        assert_eq!(comp_eq32(prefix_x, prefix_y), Ok(Some(false)));

        let gap_x = ScalarValueData::new(1, 6, 0, U64Range::new(1, 4));
        let gap_y = ScalarValueData::new(0, 5, 0, U64Range::new(2, 5));
        assert_eq!(comp_eq64(gap_x, gap_y), Ok(Some(false)));
        assert_eq!(comp_eq32(gap_x, gap_y), Ok(Some(false)));

        // Singleton-range scalar whose `unknown_mask` was not cleared (`ScalarValueData::new`
        // clamps `[4, 6]` against `value = 6, unknown_mask = 1` to `[6, 6]`) still constant-folds
        // equality with `6` to `Some(true)`.
        let singleton_with_unk = ScalarValueData::new(6, 1, 0, U64Range::new(4, 6));
        assert!(!singleton_with_unk.is_known());
        assert_eq!(comp_eq64(singleton_with_unk, 6u64.into()), Ok(Some(true)));
        assert_eq!(comp_eq32(singleton_with_unk, 6u64.into()), Ok(Some(true)));
    }

    #[test]
    fn test_lddw_map_value_offset_and_dead_code_sanitization() {
        let make_array_context = || {
            let mut ctx = CallingContext::default();
            ctx.register_map(MapSchema {
                map_type: bpf_map_type_BPF_MAP_TYPE_ARRAY,
                key_size: 4,
                value_size: 8,
                max_entries: 1,
                flags: MapFlags::empty(),
            });
            ctx
        };

        // Negative or `>= value_size` offsets in `BPF_PSEUDO_MAP_IDX_VALUE` must fail with
        // `InvalidMapValueOffset` (`EINVAL`), both when reachable and when unreachable.
        for bad_offset in [-4, 8, i32::MIN] {
            let reachable = vec![
                EbpfInstruction::new(BPF_LDDW, 1, BPF_PSEUDO_MAP_IDX_VALUE, 0, 0),
                EbpfInstruction::new(0, 0, 0, 0, bad_offset),
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            ];
            let err = verify_program(reachable, make_array_context(), &mut NullVerifierLogger)
                .unwrap_err();
            assert_eq!(
                err,
                VerifierError {
                    kind: VerifierErrorKind::InvalidMapValueOffset(bad_offset, 8),
                    pc: Some(0),
                }
            );
            assert_eq!(err.errno(), linux_uapi::EINVAL);

            let unreachable = vec![
                EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 0, 0, 0, 0),
                EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
                EbpfInstruction::new(BPF_LDDW, 1, BPF_PSEUDO_MAP_IDX_VALUE, 0, 0),
                EbpfInstruction::new(0, 0, 0, 0, bad_offset),
            ];
            assert_eq!(
                verify_program(unreachable, make_array_context(), &mut NullVerifierLogger).err(),
                Some(VerifierError {
                    kind: VerifierErrorKind::InvalidMapValueOffset(bad_offset, 8),
                    pc: Some(2),
                })
            );
        }

        // Valid `BPF_PSEUDO_MAP_IDX_VALUE` offset (`4 < 8`) verifies, preserves a visited `LDDW`'s
        // second slot (`pc = 1`), and sanitizes unvisited instructions (including an unreachable
        // unknown helper call and an unreachable valid `LDDW`) to `ja -1`.
        let code = vec![
            EbpfInstruction::new(BPF_LDDW, 1, BPF_PSEUDO_MAP_IDX_VALUE, 0, 0),
            EbpfInstruction::new(0, 0, 0, 0, 4),
            EbpfInstruction::new(BPF_LDX | BPF_MEM | BPF_W, 0, 1, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_CALL, 0, 0, 0, 9999),
            EbpfInstruction::new(BPF_LDDW, 2, 0, 0, 0x1234),
            EbpfInstruction::new(0, 0, 0, 0, 0x5678),
        ];
        let verified = verify_program(code, make_array_context(), &mut NullVerifierLogger)
            .expect("program with dead unknown helper should verify");
        assert_eq!(verified.code()[0].code(), BPF_LDDW);
        assert_eq!(verified.code()[1], EbpfInstruction::new(0, 0, 0, 0, 4));
        let dead_insn = EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, -1, 0);
        assert_eq!(verified.code()[4], dead_insn);
        assert_eq!(verified.code()[5], dead_insn);
        assert_eq!(verified.code()[6], dead_insn);
    }

    #[test]
    #[should_panic]
    fn test_signature_too_many_args_panics() {
        FunctionSignatureBuilder {
            args: vec![Type::ScalarValueParameter; usize::from(ARGUMENT_COUNT) + 1],
            return_value: Type::UNKNOWN_SCALAR,
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn test_signature_map_param_not_pointing_to_map_panics() {
        FunctionSignatureBuilder {
            args: vec![Type::ScalarValueParameter, Type::MapKeyParameter { map_ptr_index: 0 }],
            return_value: Type::UNKNOWN_SCALAR,
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn test_signature_mem_size_ref_not_pointing_to_scalar_panics() {
        FunctionSignatureBuilder {
            args: vec![
                Type::MemoryParameter {
                    size: MemoryParameterSize::Reference { index: 1 },
                    input: true,
                    output: false,
                },
                Type::AnyParameter,
            ],
            return_value: Type::UNKNOWN_SCALAR,
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn test_signature_nested_null_or_panics() {
        FunctionSignatureBuilder {
            args: vec![],
            return_value: Type::NullOrParameter(Box::new(Type::NullOrParameter(Box::new(
                Type::MemoryParameter {
                    size: MemoryParameterSize::Value(8),
                    input: true,
                    output: true,
                },
            )))),
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn test_signature_non_pointer_null_or_panics() {
        FunctionSignatureBuilder {
            args: vec![],
            return_value: Type::NullOrParameter(Box::new(Type::UNINITIALIZED)),
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic]
    fn test_signature_nested_releasable_panics() {
        FunctionSignatureBuilder {
            args: vec![],
            return_value: Type::ReleasableParameter {
                id: MemoryId::new(),
                inner: Box::new(Type::ReleasableParameter {
                    id: MemoryId::new(),
                    inner: Box::new(Type::MemoryParameter {
                        size: MemoryParameterSize::Value(8),
                        input: true,
                        output: true,
                    }),
                }),
            },
            invalidate_array_bounds: false,
        }
        .build();
    }

    #[test]
    fn test_worklist_lifo_and_slot_reuse() {
        let mut worklist = Worklist::new();
        assert!(worklist.pop().is_none());

        for pc in [1usize, 2, 3] {
            let mut ctx = ComputationContext::default();
            ctx.pc = pc;
            worklist.push(WorklistEntry { context: ctx, parent: Some(pc * 10) });
        }
        assert_eq!(worklist.entries.len(), 3);

        let e3 = worklist.pop().expect("entry 3");
        assert_eq!((e3.context.pc, e3.parent), (3, Some(30)));
        let e2 = worklist.pop().expect("entry 2");
        assert_eq!((e2.context.pc, e2.parent), (2, Some(20)));

        // Pushing two new entries must reuse the vacated slots without growing `entries`.
        for pc in [4usize, 5] {
            let mut ctx = ComputationContext::default();
            ctx.pc = pc;
            worklist.push(WorklistEntry { context: ctx, parent: None });
        }
        assert_eq!(worklist.entries.len(), 3);

        assert_eq!(worklist.pop().expect("entry 5").context.pc, 5);
        assert_eq!(worklist.pop().expect("entry 4").context.pc, 4);
        assert_eq!(worklist.pop().expect("entry 1").context.pc, 1);
        assert!(worklist.pop().is_none());
    }

    #[test]
    fn test_explorer_arena_slot_reuse_and_complete_child() {
        let mut arena = ExplorerArena::new();

        for round in 0..8usize {
            let mut root_ctx = ComputationContext::default();
            root_ctx.pc = round;
            let root_idx = arena.push(ExplorerNode {
                context: root_ctx,
                parent: None,
                pending_children: 2,
                dependencies: DataDependencies::default(),
            });

            let mut dep1 = DataDependencies::default();
            dep1.add_reg(1);
            assert!(arena.complete_child(root_idx, dep1).is_none());

            let mut dep2 = DataDependencies::default();
            dep2.add_reg(3);
            let completed = arena
                .complete_child(root_idx, dep2)
                .expect("second child completion must extract parent node");
            assert_eq!(completed.context.pc, round);
            assert!(completed.dependencies.has_reg(1));
            assert!(completed.dependencies.has_reg(3));
            assert!(!completed.dependencies.has_reg(2));
        }

        // Recycling vacated slots keeps the backing `Vec` bounded to 1 slot across all 8 rounds.
        assert_eq!(arena.nodes.len(), 1);
    }

    #[test]
    fn test_diamond_pruning_propagates_dependencies_to_ancestor() {
        use crate::api::{BPF_ADD, BPF_ALU64, BPF_JEQ, BPF_K, BPF_MOV, BPF_X};

        // Diamond CFG where `r1` (argument 1) is unknown scalar and `r3` is only read after the
        // diamond join (`pc = 4`). When `r3` is initialized before the diamond, verification
        // succeeds and prunes the second arm at `pc = 4`.
        let make_scalar_arg_ctx =
            || CallingContext { args: vec![Type::UNKNOWN_SCALAR], ..Default::default() };

        let valid_diamond = vec![
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 3, 0, 0, 7),
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 1, 0, 2, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 2, 0, 0, 1),
            EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, 0, 0),
            // Join point (`pc = 4`, prune point): reads `r3`!
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 0, 3, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert!(
            verify_program(valid_diamond, make_scalar_arg_ctx(), &mut NullVerifierLogger).is_ok()
        );

        // Nested diamond where `r3`'s liveness at the outer prune point (`pc = 4`) depends
        // exclusively on `ending_deps` propagated through `if let Some(ending_deps) = pruned_deps`:
        // 1. Outer fallthrough (`pc = 1..3`) sets `r3 = 7`, widens `r1 = UNKNOWN`, and enters the
        //    outer join `pc = 4`.
        // 2. Inner fallthrough (`pc = 5..7`, explored first by LIFO) overwrites `r3 = r1`
        //    (`UNKNOWN`), killing `r3` in its own upward dependencies while recording
        //    `terminating_contexts[8]` with `deps = {r3}`.
        // 3. Inner taken edge (`pc = 4 -> pc = 8`, explored second) is pruned against
        //    `terminating_contexts[8]`, returning `pruned_deps = Some({r3})`. Only that `pruned_deps`
        //    propagation adds `r3` to `ExplorerNode(pc = 4).dependencies` and `terminating_contexts[4]`.
        // 4. Outer taken edge (`pc = 0 -> pc = 4`, where `r3` is uninitialized) must therefore NOT
        //    be pruned at `pc = 4` and must fail verification at `pc = 8`.
        let make_two_scalar_args_ctx = || CallingContext {
            args: vec![Type::UNKNOWN_SCALAR, Type::UNKNOWN_SCALAR],
            ..Default::default()
        };
        let bug_nested_diamond = vec![
            // pc = 0: if r1 == 0 goto pc = 4 (outer join, leaving r3 uninitialized)
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 1, 0, 3, 0),
            // pc = 1..3: outer fallthrough initializes r3 = 7 and widens r1 = r2 (UNKNOWN)
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_K, 3, 0, 0, 7),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 1, 2, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, 0, 0),
            // pc = 4 (outer prune point): if r2 == 0 goto pc = 8 (inner join, keeping r3 = 7)
            EbpfInstruction::new(BPF_JMP | BPF_JEQ | BPF_K, 2, 0, 3, 0),
            // pc = 5..7: inner fallthrough overwrites r3 = r1 (killing r3 dependency on this arm)
            // and widens r2 = r1 before reaching pc = 8
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 3, 1, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 2, 1, 0, 0),
            EbpfInstruction::new(BPF_JMP | BPF_JA, 0, 0, 0, 0),
            // pc = 8 (inner prune point): reads r3 and exits
            EbpfInstruction::new(BPF_ALU64 | BPF_MOV | BPF_X, 0, 3, 0, 0),
            EbpfInstruction::new(BPF_ALU64 | BPF_ADD | BPF_K, 0, 0, 0, 1),
            EbpfInstruction::new(BPF_JMP | BPF_EXIT, 0, 0, 0, 0),
        ];
        assert!(
            verify_program(bug_nested_diamond, make_two_scalar_args_ctx(), &mut NullVerifierLogger)
                .is_err(),
            "nested diamond arm leaving r3 uninitialized must not be pruned at outer join"
        );
    }
}
