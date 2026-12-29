// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Parser and validator for BPF Type Format (BTF) payloads, matching Linux UAPI
//! `<linux/btf.h>` and `Documentation/bpf/btf.rst` (Linux 6.6).

use linux_uapi::{
    BTF_INT_BOOL, BTF_INT_CHAR, BTF_INT_SIGNED, BTF_KIND_ARRAY, BTF_KIND_CONST, BTF_KIND_DATASEC,
    BTF_KIND_DECL_TAG, BTF_KIND_ENUM, BTF_KIND_ENUM64, BTF_KIND_FLOAT, BTF_KIND_FUNC,
    BTF_KIND_FUNC_PROTO, BTF_KIND_FWD, BTF_KIND_INT, BTF_KIND_PTR, BTF_KIND_RESTRICT,
    BTF_KIND_STRUCT, BTF_KIND_TYPE_TAG, BTF_KIND_TYPEDEF, BTF_KIND_UNION, BTF_KIND_VAR,
    BTF_KIND_VOLATILE, BTF_MAGIC, BTF_MAX_NAME_OFFSET, BTF_MAX_TYPE, BTF_VAR_GLOBAL_ALLOCATED,
    BTF_VAR_STATIC, BTF_VERSION, bpf_spin_lock, btf_array, btf_decl_tag, btf_enum, btf_enum64,
    btf_func_linkage_BTF_FUNC_GLOBAL, btf_func_linkage_BTF_FUNC_STATIC, btf_header, btf_member,
    btf_param, btf_type, btf_var, btf_var_secinfo,
};
use std::fmt::Write as _;
use std::mem::{align_of, size_of};
use std::ops::Range;
use zerocopy::{FromBytes, Immutable, KnownLayout};

/// Maximum accepted BTF payload size in bytes (16 MiB).
pub const BTF_MAX_SIZE: usize = 16 * 1024 * 1024;

/// Maximum BTF string length in bytes (excluding the trailing NUL), matching Linux 6.6.
const MAX_NAME_LEN: usize = 512;

/// Maximum resolution depth across modifiers, arrays, composites, and pointer chains.
const MAX_RESOLVE_DEPTH: usize = 32;

/// Maximum diagnostic trace bytes retained during verbose (`BPF_LOG_LEVEL2`) parsing.
const MAX_VERBOSE_LOG_BYTES: usize = 1024 * 1024;

/// Pointer size in bytes on supported 64-bit Starnix targets.
const PTR_SIZE: u32 = 8;

/// Reserved bits in `btf_type.info` (bits 29..=30 and 16..=23 must be zero).
const BTF_INFO_RESERVED_MASK: u32 = 0x60ff_0000;

/// Reserved bits in the 32-bit `BTF_KIND_INT` encoding word.
const BTF_INT_RESERVED_MASK: u32 = 0xf000_ff00;

/// Allowed encoding flags in `BTF_INT_ENCODING`.
const BTF_INT_ENCODING_MASK: u32 = BTF_INT_SIGNED | BTF_INT_CHAR | BTF_INT_BOOL;

/// `FromBytes`-compatible view of `linux_uapi::btf_type` (whose generated anonymous union does not
/// derive `FromBytes`).
#[repr(C)]
#[derive(Clone, Copy, FromBytes, Immutable, KnownLayout)]
struct RawBtfType {
    name_off: u32,
    info: u32,
    size_or_type: u32,
}

const _: () = {
    assert!(size_of::<RawBtfType>() == size_of::<btf_type>());
    assert!(align_of::<RawBtfType>() == align_of::<btf_type>());
    assert!(size_of::<RawBtfType>() == 12);
    assert!(size_of::<btf_header>() == 24);
};

#[inline]
const fn btf_info_kind(info: u32) -> u32 {
    (info >> 24) & 0x1f
}

#[inline]
const fn btf_info_vlen(info: u32) -> u32 {
    info & 0xffff
}

#[inline]
const fn btf_info_kflag(info: u32) -> bool {
    (info >> 31) != 0
}

#[inline]
const fn btf_int_encoding(val: u32) -> u32 {
    (val & 0x0f00_0000) >> 24
}

#[inline]
const fn btf_int_offset(val: u32) -> u32 {
    (val & 0x00ff_0000) >> 16
}

#[inline]
const fn btf_int_bits(val: u32) -> u32 {
    val & 0x0000_00ff
}

#[inline]
const fn btf_member_bitfield_size(val: u32) -> u32 {
    val >> 24
}

#[inline]
const fn btf_member_bit_offset(val: u32) -> u32 {
    val & 0x00ff_ffff
}

/// Classification of BTF validation errors for syscall errno mapping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtfErrorKind {
    /// Malformed or unsupported BTF (`EINVAL`).
    Invalid,
    /// Size, count, or resolution-depth limit exceeded (`E2BIG`).
    TooBig,
    /// Reference cycle among BTF types (`EEXIST`).
    Cycle,
}

/// Error returned while parsing, validating, or inspecting a BTF payload.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BtfError {
    pub kind: BtfErrorKind,
    pub message: String,
}

impl BtfError {
    fn invalid(message: impl Into<String>) -> Self {
        Self { kind: BtfErrorKind::Invalid, message: message.into() }
    }

    fn too_big(message: impl Into<String>) -> Self {
        Self { kind: BtfErrorKind::TooBig, message: message.into() }
    }

    fn cycle(message: impl Into<String>) -> Self {
        Self { kind: BtfErrorKind::Cycle, message: message.into() }
    }
}

/// Byte offset and resolved metadata of a parsed type record within `BtfTypes::data`.
#[derive(Clone, Copy, Debug)]
struct TypeEntry {
    /// Byte offset of the `RawBtfType` header within `BtfTypes::data` (fits in `BTF_MAX_SIZE`).
    offset: u32,
    /// Resolved byte size (after stripping modifiers) for value types, or `None` for non-value
    /// kinds (`FWD`, `FUNC`, `FUNC_PROTO`, `VAR`, `DATASEC`, `DECL_TAG`, or modifiers targeting
    /// them / `void`).
    resolved_size: Option<u32>,
    /// Underlying non-modifier type ID (0 for `void`).
    resolved_id: u32,
}

const _: () = {
    assert!(BTF_MAX_SIZE <= u32::MAX as usize);
    assert!(size_of::<TypeEntry>() == 16);
};

/// A validated BPF Type Format (BTF) object retaining its original raw bytes.
#[derive(Clone, Debug)]
pub struct BtfTypes {
    data: Vec<u8>,
    str_range: Range<usize>,
    /// 0-indexed entries corresponding to 1-indexed BTF type IDs (`id = index + 1`).
    types: Vec<TypeEntry>,
}

fn read_prefix<T: FromBytes + KnownLayout + Immutable>(
    bytes: &[u8],
    cursor: &mut usize,
    what: &str,
) -> Result<T, BtfError> {
    let slice =
        bytes.get(*cursor..).ok_or_else(|| BtfError::invalid(format!("truncated {what}")))?;
    let (val, _) =
        T::read_from_prefix(slice).map_err(|_| BtfError::invalid(format!("truncated {what}")))?;
    *cursor += size_of::<T>();
    Ok(val)
}

fn get_string(str_section: &[u8], name_off: u32) -> Result<&[u8], BtfError> {
    if name_off > BTF_MAX_NAME_OFFSET {
        return Err(BtfError::invalid(format!("name_off {name_off} exceeds BTF_MAX_NAME_OFFSET")));
    }
    let start = name_off as usize;
    let tail = str_section
        .get(start..)
        .ok_or_else(|| BtfError::invalid(format!("name_off {name_off} out of bounds")))?;
    let window = &tail[..tail.len().min(MAX_NAME_LEN + 1)];
    let end = window.iter().position(|&b| b == 0).ok_or_else(|| {
        if tail.len() > MAX_NAME_LEN {
            BtfError::invalid(format!("BTF string exceeds maximum length {MAX_NAME_LEN}"))
        } else {
            BtfError::invalid("unterminated string in BTF string section")
        }
    })?;
    Ok(&window[..end])
}

fn is_valid_c_ident(bytes: &[u8]) -> bool {
    let Some((&first, rest)) = bytes.split_first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_' || first == b'.') {
        return false;
    }
    rest.iter().all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn is_printable_ascii(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(|&b| b.is_ascii_graphic() || b == b' ')
}

fn require_anonymous(name_off: u32, kind_name: &str) -> Result<(), BtfError> {
    if name_off != 0 {
        return Err(BtfError::invalid(format!("{kind_name} must be anonymous")));
    }
    Ok(())
}

fn require_c_ident(str_section: &[u8], name_off: u32, kind_name: &str) -> Result<(), BtfError> {
    if name_off == 0 {
        return Err(BtfError::invalid(format!("{kind_name} requires a name")));
    }
    let name = get_string(str_section, name_off)?;
    if !is_valid_c_ident(name) {
        return Err(BtfError::invalid(format!("{kind_name} has invalid identifier")));
    }
    Ok(())
}

fn optional_c_ident(str_section: &[u8], name_off: u32, kind_name: &str) -> Result<(), BtfError> {
    if name_off != 0 {
        let name = get_string(str_section, name_off)?;
        if !is_valid_c_ident(name) {
            return Err(BtfError::invalid(format!("{kind_name} has invalid identifier")));
        }
    }
    Ok(())
}

fn require_non_empty_string(
    str_section: &[u8],
    name_off: u32,
    kind_name: &str,
) -> Result<(), BtfError> {
    if name_off == 0 || get_string(str_section, name_off)?.is_empty() {
        return Err(BtfError::invalid(format!("{kind_name} requires a non-empty name")));
    }
    Ok(())
}

fn require_printable(str_section: &[u8], name_off: u32, kind_name: &str) -> Result<(), BtfError> {
    if name_off == 0 {
        return Err(BtfError::invalid(format!("{kind_name} requires a name")));
    }
    let name = get_string(str_section, name_off)?;
    if !is_printable_ascii(name) {
        return Err(BtfError::invalid(format!("{kind_name} has invalid name")));
    }
    Ok(())
}

const fn is_regular_int(size: u32, int_off: u32, int_bits: u32) -> bool {
    int_off == 0 && size.is_power_of_two() && int_bits == size * 8
}

const fn kind_name(kind: u32) -> &'static str {
    match kind {
        BTF_KIND_INT => "INT",
        BTF_KIND_PTR => "PTR",
        BTF_KIND_ARRAY => "ARRAY",
        BTF_KIND_STRUCT => "STRUCT",
        BTF_KIND_UNION => "UNION",
        BTF_KIND_ENUM => "ENUM",
        BTF_KIND_FWD => "FWD",
        BTF_KIND_TYPEDEF => "TYPEDEF",
        BTF_KIND_VOLATILE => "VOLATILE",
        BTF_KIND_CONST => "CONST",
        BTF_KIND_RESTRICT => "RESTRICT",
        BTF_KIND_FUNC => "FUNC",
        BTF_KIND_FUNC_PROTO => "FUNC_PROTO",
        BTF_KIND_VAR => "VAR",
        BTF_KIND_DATASEC => "DATASEC",
        BTF_KIND_FLOAT => "FLOAT",
        BTF_KIND_DECL_TAG => "DECL_TAG",
        BTF_KIND_TYPE_TAG => "TYPE_TAG",
        BTF_KIND_ENUM64 => "ENUM64",
        _ => "UNKN",
    }
}

fn read_raw_type_at(data: &[u8], offset: u32) -> RawBtfType {
    RawBtfType::read_from_prefix(&data[offset as usize..])
        .expect("validated BTF type offset must stay in bounds")
        .0
}

fn read_payload_at<T: FromBytes + KnownLayout + Immutable>(data: &[u8], offset: usize) -> T {
    T::read_from_prefix(&data[offset..])
        .expect("validated BTF payload offset must stay in bounds")
        .0
}

fn read_int_encoding(data: &[u8], entry: TypeEntry) -> u32 {
    read_payload_at::<u32>(data, entry.offset as usize + size_of::<RawBtfType>())
}

fn read_member(data: &[u8], entry: TypeEntry, index: u32) -> btf_member {
    let off = entry.offset as usize
        + size_of::<RawBtfType>()
        + (index as usize) * size_of::<btf_member>();
    read_payload_at::<btf_member>(data, off)
}

fn read_array(data: &[u8], entry: TypeEntry) -> btf_array {
    read_payload_at::<btf_array>(data, entry.offset as usize + size_of::<RawBtfType>())
}

fn read_param(data: &[u8], entry: TypeEntry, index: u32) -> btf_param {
    let off =
        entry.offset as usize + size_of::<RawBtfType>() + (index as usize) * size_of::<btf_param>();
    read_payload_at::<btf_param>(data, off)
}

fn read_var_secinfo(data: &[u8], entry: TypeEntry, index: u32) -> btf_var_secinfo {
    let off = entry.offset as usize
        + size_of::<RawBtfType>()
        + (index as usize) * size_of::<btf_var_secinfo>();
    read_payload_at::<btf_var_secinfo>(data, off)
}

fn read_decl_tag(data: &[u8], entry: TypeEntry) -> btf_decl_tag {
    read_payload_at::<btf_decl_tag>(data, entry.offset as usize + size_of::<RawBtfType>())
}

fn append_verbose_line(log: &mut Option<String>, type_id: usize, raw: RawBtfType, str_sec: &[u8]) {
    let Some(buf) = log.as_mut() else {
        return;
    };
    if buf.len() >= MAX_VERBOSE_LOG_BYTES {
        return;
    }
    let kind = kind_name(btf_info_kind(raw.info));
    if raw.name_off == 0 {
        let _ = writeln!(buf, "[{type_id}] {kind} (anon)");
    } else {
        let bytes = get_string(str_sec, raw.name_off).unwrap_or(b"");
        let _ = writeln!(buf, "[{type_id}] {kind} '{}'", String::from_utf8_lossy(bytes));
    }
}

impl BtfTypes {
    /// Parses and validates a raw BTF payload.
    pub fn parse(data: Vec<u8>) -> Result<Self, BtfError> {
        Self::parse_with_log(data, false).0
    }

    /// Parses and validates a raw BTF payload, returning an optional diagnostic log.
    ///
    /// When `verbose` is `true`, each parsed type header is recorded in the returned log (up to a
    /// fixed internal cap). On failure, the error message is always appended to the log.
    pub fn parse_with_log(data: Vec<u8>, verbose: bool) -> (Result<Self, BtfError>, String) {
        let mut log = verbose.then(String::new);
        let result = Self::parse_inner(data, &mut log);
        let mut out_log = log.unwrap_or_default();
        if let Err(ref err) = result {
            let _ = writeln!(out_log, "BTF error: {err}");
        }
        (result, out_log)
    }

    fn parse_inner(data: Vec<u8>, log: &mut Option<String>) -> Result<Self, BtfError> {
        let sections = parse_header_and_sections(&data)?;
        let str_section = &data[sections.str_range.clone()];
        let type_section = &data[sections.type_range.clone()];

        // Pass 1: parse all type records and validate per-kind syntax and string offsets.
        let mut types =
            parse_type_records(type_section, sections.type_range.start, str_section, log)?;

        // Pass 2: validate direct type references, compute resolved target IDs/sizes/depths
        // iteratively (no recursion) with 3-color cycle detection, and check resolved semantics.
        validate_direct_references(&data, &types)?;
        resolve_types_iteratively(&data, &mut types)?;
        validate_pointer_chains(&data, &types)?;
        validate_resolved_semantics(&data, &types)?;

        Ok(Self { data, str_range: sections.str_range, types })
    }

    /// Returns the original validated BTF bytes.
    pub fn raw_data(&self) -> &[u8] {
        &self.data
    }

    fn str_section(&self) -> &[u8] {
        &self.data[self.str_range.clone()]
    }

    fn entry(&self, type_id: u32) -> Result<TypeEntry, BtfError> {
        let idx = type_id
            .checked_sub(1)
            .ok_or_else(|| BtfError::invalid("BTF type ID 0 (void) is not valid here"))?
            as usize;
        self.types
            .get(idx)
            .copied()
            .ok_or_else(|| BtfError::invalid(format!("BTF type ID {type_id} out of range")))
    }

    fn resolve_sized_entry(&self, type_id: u32) -> Result<ResolvedSizedEntry, BtfError> {
        let entry = self.entry(type_id)?;
        if let Some(size) = entry.resolved_size {
            return Ok(ResolvedSizedEntry::Type { resolved: self.entry(entry.resolved_id)?, size });
        }
        // Modifiers cannot target `DATASEC` or `VAR`, so only the entry itself can match.
        let raw = read_raw_type_at(&self.data, entry.offset);
        match btf_info_kind(raw.info) {
            BTF_KIND_DATASEC => Ok(ResolvedSizedEntry::DataSec { entry, raw }),
            BTF_KIND_VAR => {
                let target = self.entry(raw.size_or_type)?;
                if let Some(size) = target.resolved_size {
                    return Ok(ResolvedSizedEntry::Type {
                        resolved: self.entry(target.resolved_id)?,
                        size,
                    });
                }
                Err(BtfError::invalid(format!("BTF type ID {type_id} has no concrete size")))
            }
            _ => Err(BtfError::invalid(format!("BTF type ID {type_id} has no concrete size"))),
        }
    }

    /// Strips modifiers/typedefs from `type_id` and returns its byte size, resolving
    /// `BTF_KIND_DATASEC` to its section size and `BTF_KIND_VAR` to its underlying type's size.
    ///
    /// Rejects `void` and unsized kinds (`FWD`, `FUNC`, `FUNC_PROTO`, `DECL_TAG`).
    pub fn resolve_type_size(&self, type_id: u32) -> Result<u32, BtfError> {
        match self.resolve_sized_entry(type_id)? {
            ResolvedSizedEntry::Type { size, .. } => Ok(size),
            ResolvedSizedEntry::DataSec { raw, .. } => Ok(raw.size_or_type),
        }
    }

    /// Returns `true` if `type_id` is a `BTF_KIND_DATASEC`.
    pub fn is_datasec(&self, type_id: u32) -> bool {
        let Ok(entry) = self.entry(type_id) else {
            return false;
        };
        btf_info_kind(read_raw_type_at(&self.data, entry.offset).info) == BTF_KIND_DATASEC
    }

    /// Returns `true` if `type_id` (after unwrapping `BTF_KIND_VAR`, modifiers, and typedefs) is a
    /// full 32-bit integer (`BTF_KIND_INT`, 4 bytes, 32 bits, offset 0).
    pub fn is_int32(&self, type_id: u32) -> bool {
        let Ok(ResolvedSizedEntry::Type { resolved, .. }) = self.resolve_sized_entry(type_id)
        else {
            return false;
        };
        let raw = read_raw_type_at(&self.data, resolved.offset);
        if btf_info_kind(raw.info) != BTF_KIND_INT || raw.size_or_type != 4 {
            return false;
        }
        let enc_word = read_int_encoding(&self.data, resolved);
        btf_int_offset(enc_word) == 0 && btf_int_bits(enc_word) == 32
    }

    fn named_bpf_spin_lock_type(&self, type_id: u32) -> Option<RawBtfType> {
        let entry = self.entry(type_id).ok()?;
        let raw = read_raw_type_at(&self.data, entry.offset);
        if raw.name_off == 0 {
            return None;
        }
        (get_string(self.str_section(), raw.name_off).ok() == Some(b"bpf_spin_lock")).then_some(raw)
    }

    fn is_valid_bpf_spin_lock_struct(raw: RawBtfType) -> bool {
        btf_info_kind(raw.info) == BTF_KIND_STRUCT
            && raw.size_or_type == size_of::<bpf_spin_lock>() as u32
    }

    fn record_spin_lock_field(byte_off: u32, value_size: u32) -> Option<u32> {
        let lock_size = size_of::<bpf_spin_lock>() as u32;
        let lock_align = align_of::<bpf_spin_lock>() as u32;
        debug_assert!(byte_off.checked_add(lock_size).is_some_and(|end| end <= value_size));
        (byte_off % lock_align == 0).then_some(byte_off)
    }

    fn find_datasec_spin_lock_offset(
        &self,
        entry: TypeEntry,
        raw: RawBtfType,
    ) -> Result<Option<u32>, BtfError> {
        let value_size = raw.size_or_type;
        let lock_size = size_of::<bpf_spin_lock>() as u32;
        let mut seen = false;
        let mut found = None;
        for idx in 0..btf_info_vlen(raw.info) {
            let vsi = read_var_secinfo(&self.data, entry, idx);
            let var_raw = read_raw_type_at(&self.data, self.entry(vsi.type_)?.offset);
            let Some(field_raw) = self.named_bpf_spin_lock_type(var_raw.size_or_type) else {
                continue;
            };
            if seen {
                return Err(BtfError::too_big("multiple bpf_spin_lock fields in map value"));
            }
            seen = true;
            if vsi.size != lock_size || !Self::is_valid_bpf_spin_lock_struct(field_raw) {
                continue;
            }
            found = Self::record_spin_lock_field(vsi.offset, value_size);
        }
        Ok(found)
    }

    /// Locates the unique top-level `struct bpf_spin_lock` field within a map value type,
    /// matching Linux 6.6 rules.
    ///
    /// Unwraps the outer map value type past `BTF_KIND_VAR`, modifiers, and typedefs (and scans
    /// top-level `VAR` entries of `BTF_KIND_DATASEC` using their section offsets). Top-level
    /// struct members and `DATASEC` variables are matched by direct type name `"bpf_spin_lock"`
    /// (without stripping field-level modifiers or differently-named typedefs); a second
    /// top-level `"bpf_spin_lock"` type returns `BtfErrorKind::TooBig` even if the first was
    /// misaligned, had a non-4-byte `DATASEC` entry size, or was not a 4-byte `BTF_KIND_STRUCT`.
    /// Single non-matching, misaligned, wrong-sized, or nested fields are ignored (`Ok(None)`).
    ///
    /// Returns `Ok(None)` if no valid 4-byte-aligned top-level `struct bpf_spin_lock` is present,
    /// `Ok(Some(offset))` for a single 4-byte-aligned top-level `struct bpf_spin_lock` field,
    /// `Err(BtfErrorKind::TooBig)` if more than one top-level `"bpf_spin_lock"` type is present,
    /// and `Err(BtfErrorKind::Invalid)` for void, out-of-range, or unsized types.
    pub fn find_spin_lock_offset(&self, value_type_id: u32) -> Result<Option<u32>, BtfError> {
        let (resolved_entry, value_size) = match self.resolve_sized_entry(value_type_id)? {
            ResolvedSizedEntry::DataSec { entry, raw } => {
                return self.find_datasec_spin_lock_offset(entry, raw);
            }
            ResolvedSizedEntry::Type { resolved, size } => (resolved, size),
        };
        let resolved_raw = read_raw_type_at(&self.data, resolved_entry.offset);
        if btf_info_kind(resolved_raw.info) != BTF_KIND_STRUCT {
            return Ok(None);
        }

        let kflag = btf_info_kflag(resolved_raw.info);
        let mut seen = false;
        let mut found = None;
        for idx in 0..btf_info_vlen(resolved_raw.info) {
            let member = read_member(&self.data, resolved_entry, idx);
            let Some(field_raw) = self.named_bpf_spin_lock_type(member.type_) else {
                continue;
            };
            if seen {
                return Err(BtfError::too_big("multiple bpf_spin_lock fields in map value"));
            }
            seen = true;
            if !Self::is_valid_bpf_spin_lock_struct(field_raw) {
                continue;
            }
            let (bit_off, bitfield_size) = if kflag {
                (btf_member_bit_offset(member.offset), btf_member_bitfield_size(member.offset))
            } else {
                (member.offset, 0)
            };
            debug_assert_eq!(bitfield_size, 0);
            debug_assert_eq!(bit_off % 8, 0);
            found = Self::record_spin_lock_field(bit_off / 8, value_size);
        }
        Ok(found)
    }
}

enum ResolvedSizedEntry {
    Type { resolved: TypeEntry, size: u32 },
    DataSec { entry: TypeEntry, raw: RawBtfType },
}

struct BtfSections {
    type_range: Range<usize>,
    str_range: Range<usize>,
}

fn parse_header_and_sections(data: &[u8]) -> Result<BtfSections, BtfError> {
    if data.len() > BTF_MAX_SIZE {
        return Err(BtfError::too_big("BTF size exceeds BTF_MAX_SIZE"));
    }
    let mut hdr_cursor = 0usize;
    let header: btf_header = read_prefix(data, &mut hdr_cursor, "btf_header")?;
    if u32::from(header.magic) != BTF_MAGIC {
        return Err(BtfError::invalid(format!("invalid BTF magic: {:#x}", header.magic)));
    }
    if u32::from(header.version) != BTF_VERSION {
        return Err(BtfError::invalid(format!("unsupported BTF version: {}", header.version)));
    }
    if header.flags != 0 {
        return Err(BtfError::invalid(format!("unsupported BTF flags: {:#x}", header.flags)));
    }

    let hdr_len = header.hdr_len as usize;
    if hdr_len < size_of::<btf_header>() || hdr_len > data.len() || hdr_len % 4 != 0 {
        return Err(BtfError::invalid(format!("invalid BTF hdr_len: {hdr_len}")));
    }
    if data[size_of::<btf_header>()..hdr_len].iter().any(|&b| b != 0) {
        return Err(BtfError::too_big("non-zero trailing bytes in BTF header"));
    }

    let meta_len = data.len() - hdr_len;
    let type_off = header.type_off as usize;
    let type_len = header.type_len as usize;
    let str_off = header.str_off as usize;
    let str_len = header.str_len as usize;

    if type_off % 4 != 0 {
        return Err(BtfError::invalid("BTF type_off is not 4-byte aligned"));
    }

    // Sort by `(offset, length)` so an empty section at offset 0 precedes a non-empty section,
    // and verify that both sections pack contiguously from `0` to `meta_len`.
    let mut sections = [(type_off, type_len), (str_off, str_len)];
    sections.sort_unstable();
    let mut cursor = 0usize;
    for (off, len) in sections {
        if off < cursor {
            return Err(BtfError::invalid("BTF type and string sections overlap"));
        }
        if off > cursor {
            return Err(BtfError::invalid("unexpected gap between BTF sections"));
        }
        cursor = off
            .checked_add(len)
            .filter(|&end| end <= meta_len)
            .ok_or_else(|| BtfError::invalid("BTF section out of bounds"))?;
    }
    if cursor != meta_len {
        return Err(BtfError::invalid("unexpected trailing bytes after BTF sections"));
    }
    if type_len == 0 {
        return Err(BtfError::invalid("BTF type section is empty"));
    }
    if str_len == 0 {
        return Err(BtfError::invalid("BTF string section is empty"));
    }
    if str_off + str_len != meta_len {
        return Err(BtfError::invalid("BTF string section must follow type section"));
    }

    let str_range = (hdr_len + str_off)..(hdr_len + str_off + str_len);
    let str_section = &data[str_range.clone()];
    if str_section[0] != 0 || str_section[str_len - 1] != 0 {
        return Err(BtfError::invalid("BTF string section must start and end with NUL"));
    }

    Ok(BtfSections { type_range: (hdr_len + type_off)..(hdr_len + type_off + type_len), str_range })
}

fn parse_type_records(
    type_section: &[u8],
    type_abs_start: usize,
    str_section: &[u8],
    log: &mut Option<String>,
) -> Result<Vec<TypeEntry>, BtfError> {
    let mut types = Vec::new();
    let mut cursor = 0usize;
    while cursor < type_section.len() {
        // Reserve ID 0 for implicit `void`, allowing at most `BTF_MAX_TYPE - 1` defined types.
        if types.len() + 1 >= BTF_MAX_TYPE as usize {
            return Err(BtfError::too_big("BTF type count exceeds BTF_MAX_TYPE"));
        }
        let record_rel_offset = cursor;
        let raw: RawBtfType = read_prefix(type_section, &mut cursor, "btf_type")?;
        let type_id = types.len() + 1;
        if (raw.info & BTF_INFO_RESERVED_MASK) != 0 {
            return Err(BtfError::invalid(format!(
                "type {type_id}: non-zero reserved bits in info ({:#x})",
                raw.info
            )));
        }
        validate_type_syntax(type_section, &mut cursor, raw, str_section)?;
        append_verbose_line(log, type_id, raw, str_section);
        types.push(TypeEntry {
            offset: u32::try_from(type_abs_start + record_rel_offset)
                .expect("validated BTF offset fits in u32"),
            resolved_size: None,
            resolved_id: 0,
        });
    }
    Ok(types)
}

fn validate_type_syntax(
    type_section: &[u8],
    cursor: &mut usize,
    raw: RawBtfType,
    str_section: &[u8],
) -> Result<(), BtfError> {
    let kind = btf_info_kind(raw.info);
    let vlen = btf_info_vlen(raw.info);
    let kflag = btf_info_kflag(raw.info);
    let kname = kind_name(kind);

    match kind {
        BTF_KIND_INT => validate_int_syntax(type_section, cursor, raw, str_section),
        BTF_KIND_PTR | BTF_KIND_VOLATILE | BTF_KIND_CONST | BTF_KIND_RESTRICT => {
            if kflag || vlen != 0 {
                return Err(BtfError::invalid(format!("{kname} must have kflag=0 and vlen=0")));
            }
            require_anonymous(raw.name_off, kname)
        }
        BTF_KIND_ARRAY => {
            if kflag || vlen != 0 || raw.size_or_type != 0 {
                return Err(BtfError::invalid("ARRAY must have kflag=0, vlen=0, size=0"));
            }
            require_anonymous(raw.name_off, kname)?;
            let _arr: btf_array = read_prefix(type_section, cursor, "btf_array")?;
            Ok(())
        }
        BTF_KIND_STRUCT | BTF_KIND_UNION => {
            optional_c_ident(str_section, raw.name_off, kname)?;
            for _ in 0..vlen {
                let member: btf_member = read_prefix(type_section, cursor, "btf_member")?;
                optional_c_ident(str_section, member.name_off, "member")?;
            }
            Ok(())
        }
        BTF_KIND_ENUM => {
            optional_c_ident(str_section, raw.name_off, kname)?;
            if !matches!(raw.size_or_type, 1 | 2 | 4 | 8) {
                return Err(BtfError::invalid(format!("invalid ENUM size: {}", raw.size_or_type)));
            }
            for _ in 0..vlen {
                let item: btf_enum = read_prefix(type_section, cursor, "btf_enum")?;
                require_c_ident(str_section, item.name_off, "enum value")?;
            }
            Ok(())
        }
        BTF_KIND_FWD => {
            if vlen != 0 || raw.size_or_type != 0 {
                return Err(BtfError::invalid("FWD must have vlen=0 and type=0"));
            }
            require_c_ident(str_section, raw.name_off, kname)
        }
        BTF_KIND_TYPEDEF => {
            if kflag || vlen != 0 {
                return Err(BtfError::invalid("TYPEDEF must have kflag=0 and vlen=0"));
            }
            require_c_ident(str_section, raw.name_off, kname)
        }
        BTF_KIND_FUNC => validate_func_syntax(raw, str_section),
        BTF_KIND_FUNC_PROTO => validate_func_proto_syntax(type_section, cursor, raw, str_section),
        BTF_KIND_VAR => validate_var_syntax(type_section, cursor, raw, str_section),
        BTF_KIND_DATASEC => {
            if kflag {
                return Err(BtfError::invalid("DATASEC must have kflag=0"));
            }
            require_printable(str_section, raw.name_off, kname)?;
            for _ in 0..vlen {
                let _vsi: btf_var_secinfo = read_prefix(type_section, cursor, "btf_var_secinfo")?;
            }
            Ok(())
        }
        BTF_KIND_FLOAT => {
            if kflag || vlen != 0 {
                return Err(BtfError::invalid("FLOAT must have kflag=0 and vlen=0"));
            }
            if raw.name_off != 0 {
                get_string(str_section, raw.name_off)?;
            }
            if !matches!(raw.size_or_type, 2 | 4 | 8 | 12 | 16) {
                return Err(BtfError::invalid(format!("invalid FLOAT size: {}", raw.size_or_type)));
            }
            Ok(())
        }
        BTF_KIND_DECL_TAG => {
            if kflag || vlen != 0 {
                return Err(BtfError::invalid("DECL_TAG must have kflag=0 and vlen=0"));
            }
            require_non_empty_string(str_section, raw.name_off, kname)?;
            let tag: btf_decl_tag = read_prefix(type_section, cursor, "btf_decl_tag")?;
            if tag.component_idx < -1 {
                return Err(BtfError::invalid(format!(
                    "invalid DECL_TAG component_idx: {}",
                    tag.component_idx
                )));
            }
            Ok(())
        }
        BTF_KIND_TYPE_TAG => {
            if kflag || vlen != 0 {
                return Err(BtfError::invalid("TYPE_TAG must have kflag=0 and vlen=0"));
            }
            require_non_empty_string(str_section, raw.name_off, kname)
        }
        BTF_KIND_ENUM64 => {
            optional_c_ident(str_section, raw.name_off, kname)?;
            if !matches!(raw.size_or_type, 1 | 2 | 4 | 8) {
                return Err(BtfError::invalid(format!(
                    "invalid ENUM64 size: {}",
                    raw.size_or_type
                )));
            }
            for _ in 0..vlen {
                let item: btf_enum64 = read_prefix(type_section, cursor, "btf_enum64")?;
                require_c_ident(str_section, item.name_off, "enum64 value")?;
            }
            Ok(())
        }
        _ => Err(BtfError::invalid(format!("unsupported BTF kind: {kind}"))),
    }
}

fn validate_int_syntax(
    type_section: &[u8],
    cursor: &mut usize,
    raw: RawBtfType,
    str_section: &[u8],
) -> Result<(), BtfError> {
    if btf_info_kflag(raw.info) || btf_info_vlen(raw.info) != 0 {
        return Err(BtfError::invalid("INT must have kflag=0 and vlen=0"));
    }
    if raw.name_off != 0 {
        get_string(str_section, raw.name_off)?;
    }
    let size = raw.size_or_type;
    if size == 0 || size > 16 {
        return Err(BtfError::invalid(format!("invalid INT size: {size}")));
    }
    let enc_word: u32 = read_prefix(type_section, cursor, "INT encoding")?;
    if (enc_word & BTF_INT_RESERVED_MASK) != 0 {
        return Err(BtfError::invalid("non-zero reserved bits in INT encoding"));
    }
    let encoding = btf_int_encoding(enc_word);
    let offset = btf_int_offset(enc_word);
    let bits = btf_int_bits(enc_word);
    if (encoding & !BTF_INT_ENCODING_MASK) != 0 || encoding.count_ones() > 1 {
        return Err(BtfError::invalid(format!("invalid INT encoding: {encoding}")));
    }
    if bits == 0 || bits > 128 || offset.saturating_add(bits) > size * 8 {
        return Err(BtfError::invalid(format!(
            "invalid INT bits={bits} offset={offset} for size={size}"
        )));
    }
    Ok(())
}

fn validate_func_syntax(raw: RawBtfType, str_section: &[u8]) -> Result<(), BtfError> {
    if btf_info_kflag(raw.info) {
        return Err(BtfError::invalid("FUNC must have kflag=0"));
    }
    let linkage = btf_info_vlen(raw.info);
    #[allow(non_upper_case_globals)]
    let valid_linkage =
        matches!(linkage, btf_func_linkage_BTF_FUNC_STATIC | btf_func_linkage_BTF_FUNC_GLOBAL);
    if !valid_linkage {
        return Err(BtfError::invalid(format!("invalid FUNC linkage: {linkage}")));
    }
    require_c_ident(str_section, raw.name_off, "FUNC")
}

fn validate_func_proto_syntax(
    type_section: &[u8],
    cursor: &mut usize,
    raw: RawBtfType,
    str_section: &[u8],
) -> Result<(), BtfError> {
    if btf_info_kflag(raw.info) {
        return Err(BtfError::invalid("FUNC_PROTO must have kflag=0"));
    }
    require_anonymous(raw.name_off, "FUNC_PROTO")?;
    let vlen = btf_info_vlen(raw.info);
    for idx in 0..vlen {
        let param: btf_param = read_prefix(type_section, cursor, "btf_param")?;
        let is_last = idx + 1 == vlen;
        if param.type_ == 0 {
            if !is_last || param.name_off != 0 {
                return Err(BtfError::invalid("invalid variadic FUNC_PROTO param"));
            }
        } else {
            optional_c_ident(str_section, param.name_off, "param")?;
        }
    }
    Ok(())
}

fn validate_var_syntax(
    type_section: &[u8],
    cursor: &mut usize,
    raw: RawBtfType,
    str_section: &[u8],
) -> Result<(), BtfError> {
    if btf_info_kflag(raw.info) || btf_info_vlen(raw.info) != 0 {
        return Err(BtfError::invalid("VAR must have kflag=0 and vlen=0"));
    }
    require_c_ident(str_section, raw.name_off, "VAR")?;
    let var: btf_var = read_prefix(type_section, cursor, "btf_var")?;
    if !matches!(var.linkage, BTF_VAR_STATIC | BTF_VAR_GLOBAL_ALLOCATED) {
        return Err(BtfError::invalid(format!("invalid VAR linkage: {}", var.linkage)));
    }
    Ok(())
}

fn check_type_id(num_types: u32, id: u32, allow_void: bool, context: &str) -> Result<(), BtfError> {
    if id == 0 && !allow_void {
        return Err(BtfError::invalid(format!("{context} cannot reference void (type 0)")));
    }
    if id > num_types {
        return Err(BtfError::invalid(format!("{context} references out-of-range type ID {id}")));
    }
    Ok(())
}

fn raw_kind_of(data: &[u8], types: &[TypeEntry], id: u32) -> u32 {
    btf_info_kind(read_raw_type_at(data, types[(id - 1) as usize].offset).info)
}

fn validate_direct_references(data: &[u8], types: &[TypeEntry]) -> Result<(), BtfError> {
    let num_types = types.len() as u32;
    // Tracks `FUNC_PROTO` indices whose non-variadic parameters are already verified as named, so
    // multiple `FUNC` records sharing a prototype do not rescan its parameter list.
    let mut verified_func_protos = vec![false; types.len()];
    for (idx, &entry) in types.iter().enumerate() {
        let type_id = idx + 1;
        let raw = read_raw_type_at(data, entry.offset);
        let kind = btf_info_kind(raw.info);
        let vlen = btf_info_vlen(raw.info);
        match kind {
            BTF_KIND_PTR | BTF_KIND_TYPEDEF | BTF_KIND_VOLATILE | BTF_KIND_CONST
            | BTF_KIND_RESTRICT | BTF_KIND_TYPE_TAG => {
                check_type_id(num_types, raw.size_or_type, true, kind_name(kind))?;
                if raw.size_or_type != 0 {
                    let target_kind = raw_kind_of(data, types, raw.size_or_type);
                    let invalid_type_tag_target = target_kind == BTF_KIND_TYPE_TAG
                        && !matches!(kind, BTF_KIND_PTR | BTF_KIND_TYPE_TAG);
                    if invalid_type_tag_target
                        || matches!(
                            target_kind,
                            BTF_KIND_FUNC | BTF_KIND_VAR | BTF_KIND_DATASEC | BTF_KIND_DECL_TAG
                        )
                    {
                        return Err(BtfError::invalid(format!(
                            "type {type_id}: {} targets invalid kind {}",
                            kind_name(kind),
                            kind_name(target_kind)
                        )));
                    }
                }
            }
            BTF_KIND_ARRAY => {
                let arr = read_array(data, entry);
                check_type_id(num_types, arr.type_, false, "ARRAY element")?;
                check_type_id(num_types, arr.index_type, false, "ARRAY index")?;
            }
            BTF_KIND_STRUCT | BTF_KIND_UNION => {
                for m in 0..vlen {
                    let member = read_member(data, entry, m);
                    check_type_id(num_types, member.type_, false, "struct/union member")?;
                }
            }
            BTF_KIND_FUNC => {
                check_type_id(num_types, raw.size_or_type, false, "FUNC")?;
                let proto_idx = (raw.size_or_type - 1) as usize;
                let proto_entry = types[proto_idx];
                let proto_raw = read_raw_type_at(data, proto_entry.offset);
                if btf_info_kind(proto_raw.info) != BTF_KIND_FUNC_PROTO {
                    return Err(BtfError::invalid(format!(
                        "type {type_id}: FUNC must reference FUNC_PROTO"
                    )));
                }
                if !verified_func_protos[proto_idx] {
                    for p in 0..btf_info_vlen(proto_raw.info) {
                        let param = read_param(data, proto_entry, p);
                        if param.type_ != 0 && param.name_off == 0 {
                            return Err(BtfError::invalid(format!(
                                "type {type_id}: FUNC parameter requires a name"
                            )));
                        }
                    }
                    verified_func_protos[proto_idx] = true;
                }
            }
            BTF_KIND_FUNC_PROTO => {
                check_type_id(num_types, raw.size_or_type, true, "FUNC_PROTO return")?;
                for p in 0..vlen {
                    let param = read_param(data, entry, p);
                    let allow_void = p + 1 == vlen && param.name_off == 0;
                    check_type_id(num_types, param.type_, allow_void, "FUNC_PROTO param")?;
                }
            }
            BTF_KIND_VAR => {
                check_type_id(num_types, raw.size_or_type, false, "VAR")?;
            }
            BTF_KIND_DATASEC => {
                for i in 0..vlen {
                    let vsi = read_var_secinfo(data, entry, i);
                    check_type_id(num_types, vsi.type_, false, "DATASEC entry")?;
                    if raw_kind_of(data, types, vsi.type_) != BTF_KIND_VAR {
                        return Err(BtfError::invalid(format!(
                            "type {type_id}: DATASEC entry must reference VAR"
                        )));
                    }
                }
            }
            BTF_KIND_DECL_TAG => validate_decl_tag_ref(data, types, type_id, entry, raw)?,
            _ => {}
        }
    }
    Ok(())
}

fn validate_decl_tag_ref(
    data: &[u8],
    types: &[TypeEntry],
    type_id: usize,
    entry: TypeEntry,
    raw: RawBtfType,
) -> Result<(), BtfError> {
    let num_types = types.len() as u32;
    check_type_id(num_types, raw.size_or_type, false, "DECL_TAG")?;
    let target_kind = raw_kind_of(data, types, raw.size_or_type);
    let tag = read_decl_tag(data, entry);
    match target_kind {
        BTF_KIND_STRUCT | BTF_KIND_UNION => {
            if tag.component_idx >= 0 {
                let target_raw =
                    read_raw_type_at(data, types[(raw.size_or_type - 1) as usize].offset);
                if (tag.component_idx as u32) >= btf_info_vlen(target_raw.info) {
                    return Err(BtfError::invalid("DECL_TAG component_idx out of range"));
                }
            }
        }
        BTF_KIND_FUNC => {
            if tag.component_idx >= 0 {
                let func_raw =
                    read_raw_type_at(data, types[(raw.size_or_type - 1) as usize].offset);
                if func_raw.size_or_type == 0 || func_raw.size_or_type > num_types {
                    return Err(BtfError::invalid(
                        "DECL_TAG references FUNC with invalid prototype",
                    ));
                }
                let proto_raw =
                    read_raw_type_at(data, types[(func_raw.size_or_type - 1) as usize].offset);
                if btf_info_kind(proto_raw.info) != BTF_KIND_FUNC_PROTO
                    || (tag.component_idx as u32) >= btf_info_vlen(proto_raw.info)
                {
                    return Err(BtfError::invalid("DECL_TAG component_idx out of range for FUNC"));
                }
            }
        }
        BTF_KIND_VAR | BTF_KIND_TYPEDEF => {
            if tag.component_idx != -1 {
                return Err(BtfError::invalid(
                    "DECL_TAG on VAR/TYPEDEF must have component_idx=-1",
                ));
            }
        }
        _ => {
            return Err(BtfError::invalid(format!(
                "type {type_id}: DECL_TAG targets invalid kind {}",
                kind_name(target_kind)
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitColor {
    Unvisited,
    Visiting,
    Visited,
}

#[derive(Clone, Copy)]
struct DfsFrame {
    type_id: u32,
    next_child: u32,
}

fn next_resolution_child(
    data: &[u8],
    entry: TypeEntry,
    raw: RawBtfType,
    kind: u32,
    next_child: &mut u32,
) -> Option<u32> {
    match kind {
        BTF_KIND_TYPEDEF | BTF_KIND_VOLATILE | BTF_KIND_CONST | BTF_KIND_RESTRICT
        | BTF_KIND_TYPE_TAG => {
            if *next_child == 0 && raw.size_or_type != 0 {
                *next_child = 1;
                Some(raw.size_or_type)
            } else {
                None
            }
        }
        BTF_KIND_ARRAY => {
            let arr = read_array(data, entry);
            match *next_child {
                0 => {
                    *next_child = 1;
                    Some(arr.type_)
                }
                1 => {
                    *next_child = 2;
                    Some(arr.index_type)
                }
                _ => None,
            }
        }
        BTF_KIND_STRUCT | BTF_KIND_UNION => {
            if *next_child < btf_info_vlen(raw.info) {
                let member = read_member(data, entry, *next_child);
                *next_child += 1;
                Some(member.type_)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn resolve_array_size_and_depth(
    data: &[u8],
    types: &[TypeEntry],
    depths: &[usize],
    cur_id: u32,
    cur_entry: TypeEntry,
) -> Result<(u32, usize), BtfError> {
    let arr = read_array(data, cur_entry);
    let elem_idx = (arr.type_ - 1) as usize;
    let elem = types[elem_idx];
    let elem_size = elem.resolved_size.ok_or_else(|| {
        BtfError::invalid(format!(
            "type {cur_id}: ARRAY element type {} has no concrete size",
            arr.type_
        ))
    })?;
    if elem.resolved_id != 0 {
        let elem_entry = types[(elem.resolved_id - 1) as usize];
        let elem_raw = read_raw_type_at(data, elem_entry.offset);
        if btf_info_kind(elem_raw.info) == BTF_KIND_INT {
            let elem_enc = read_int_encoding(data, elem_entry);
            if !is_regular_int(
                elem_raw.size_or_type,
                btf_int_offset(elem_enc),
                btf_int_bits(elem_enc),
            ) {
                return Err(BtfError::invalid("ARRAY element INT must be a regular integer type"));
            }
        }
    }
    let index_idx = (arr.index_type - 1) as usize;
    let index = types[index_idx];
    if index.resolved_id == 0 {
        return Err(BtfError::invalid("ARRAY index type cannot be void"));
    }
    let index_entry = types[(index.resolved_id - 1) as usize];
    let index_raw = read_raw_type_at(data, index_entry.offset);
    if btf_info_kind(index_raw.info) != BTF_KIND_INT {
        return Err(BtfError::invalid("ARRAY index type must be a regular integer type"));
    }
    let index_enc = read_int_encoding(data, index_entry);
    if !is_regular_int(index_raw.size_or_type, btf_int_offset(index_enc), btf_int_bits(index_enc)) {
        return Err(BtfError::invalid("ARRAY index type must be a regular integer type"));
    }
    let total_size = elem_size
        .checked_mul(arr.nelems)
        .ok_or_else(|| BtfError::invalid(format!("type {cur_id}: ARRAY size overflow")))?;
    let depth = depths[elem_idx].max(depths[index_idx]) + 1;
    Ok((total_size, depth))
}

#[derive(Clone, Copy)]
struct MemberLayout {
    cur_id: u32,
    kflag: bool,
    bit_off: u32,
    bitfield_size: u32,
    struct_bits: u64,
}

fn validate_int_member(
    data: &[u8],
    target_entry: TypeEntry,
    target_raw: RawBtfType,
    layout: MemberLayout,
) -> Result<(), BtfError> {
    let enc = read_int_encoding(data, target_entry);
    let int_off = btf_int_offset(enc);
    let int_bits = btf_int_bits(enc);
    if layout.kflag {
        if !is_regular_int(target_raw.size_or_type, int_off, int_bits) {
            return Err(BtfError::invalid(format!(
                "type {}: kflag INT member must use a regular integer type",
                layout.cur_id
            )));
        }
        let width = if layout.bitfield_size > 0 {
            if layout.bitfield_size > int_bits {
                return Err(BtfError::invalid("bitfield size exceeds underlying member type"));
            }
            layout.bitfield_size
        } else {
            if layout.bit_off % 8 != 0 {
                return Err(BtfError::invalid("non-bitfield member offset is not byte-aligned"));
            }
            int_bits
        };
        if u64::from(width) + u64::from(layout.bit_off % 8) > 128 {
            return Err(BtfError::invalid(format!(
                "type {}: INT member byte-aligned span exceeds 128 bits",
                layout.cur_id
            )));
        }
        if u64::from(layout.bit_off) + u64::from(width) > layout.struct_bits {
            return Err(BtfError::invalid(format!(
                "type {}: member extends past enclosing type",
                layout.cur_id
            )));
        }
    } else {
        // Legacy (kflag=false) INT members allow arbitrary bit offsets, including full-width
        // bitfields (for example an 8-bit `u8` bitfield at bit offset 4).
        let total_off = layout.bit_off.checked_add(int_off).ok_or_else(|| {
            BtfError::invalid(format!("type {}: INT member bit offset overflow", layout.cur_id))
        })?;
        if u64::from(int_bits) + u64::from(total_off % 8) > 128 {
            return Err(BtfError::invalid(format!(
                "type {}: INT member byte-aligned span exceeds 128 bits",
                layout.cur_id
            )));
        }
        let end_bit = u64::from(total_off) + u64::from(int_bits);
        if end_bit > layout.struct_bits {
            return Err(BtfError::invalid(format!(
                "type {}: member extends past enclosing type",
                layout.cur_id
            )));
        }
    }
    Ok(())
}

fn validate_composite_members(
    data: &[u8],
    types: &[TypeEntry],
    depths: &[usize],
    cur_id: u32,
    cur_entry: TypeEntry,
    raw: RawBtfType,
) -> Result<usize, BtfError> {
    let is_struct = btf_info_kind(raw.info) == BTF_KIND_STRUCT;
    let kflag = btf_info_kflag(raw.info);
    let vlen = btf_info_vlen(raw.info);
    let struct_bits = u64::from(raw.size_or_type) * 8;
    let mut prev_bit_off = 0u32;
    let mut max_child_depth = 0usize;

    for m in 0..vlen {
        let member = read_member(data, cur_entry, m);
        let member_idx = (member.type_ - 1) as usize;
        let member_entry = types[member_idx];
        let member_size = member_entry.resolved_size.ok_or_else(|| {
            BtfError::invalid(format!(
                "type {cur_id}: member type {} has no concrete size",
                member.type_
            ))
        })?;
        max_child_depth = max_child_depth.max(depths[member_idx]);

        let (bit_off, bitfield_size) = if kflag {
            (btf_member_bit_offset(member.offset), btf_member_bitfield_size(member.offset))
        } else {
            (member.offset, 0)
        };
        if is_struct {
            if bit_off < prev_bit_off {
                return Err(BtfError::invalid(format!(
                    "type {cur_id}: struct member offsets must be non-decreasing"
                )));
            }
            prev_bit_off = bit_off;
        } else if bit_off != 0 {
            return Err(BtfError::invalid(format!("type {cur_id}: union member offset must be 0")));
        }

        let target_entry = types[(member_entry.resolved_id - 1) as usize];
        let target_raw = read_raw_type_at(data, target_entry.offset);
        let target_kind = btf_info_kind(target_raw.info);
        let layout = MemberLayout { cur_id, kflag, bit_off, bitfield_size, struct_bits };

        if target_kind == BTF_KIND_INT {
            validate_int_member(data, target_entry, target_raw, layout)?;
        } else if bitfield_size > 0 {
            if !matches!(target_kind, BTF_KIND_ENUM | BTF_KIND_ENUM64) {
                return Err(BtfError::invalid("bitfield member must be an integer or enum"));
            }
            let member_bits = u64::from(member_size) * 8;
            if u64::from(bitfield_size) > member_bits {
                return Err(BtfError::invalid("bitfield size exceeds underlying member type"));
            }
            if u64::from(bit_off) + u64::from(bitfield_size) > struct_bits {
                return Err(BtfError::invalid(format!(
                    "type {cur_id}: bitfield member extends past enclosing type"
                )));
            }
        } else {
            if bit_off % 8 != 0 {
                return Err(BtfError::invalid("non-bitfield member offset is not byte-aligned"));
            }
            if target_kind == BTF_KIND_FLOAT {
                let align_bytes = PTR_SIZE.min(member_size);
                let byte_off = bit_off / 8;
                if byte_off % align_bytes != 0 {
                    return Err(BtfError::invalid(format!(
                        "type {cur_id}: FLOAT member offset {byte_off} is not \
                         {align_bytes}-byte aligned"
                    )));
                }
            }
            if u64::from(bit_off) + u64::from(member_size) * 8 > struct_bits {
                return Err(BtfError::invalid(format!(
                    "type {cur_id}: member extends past enclosing type"
                )));
            }
        }
    }

    Ok(if vlen == 0 { 0 } else { max_child_depth + 1 })
}

fn resolve_types_iteratively(data: &[u8], types: &mut [TypeEntry]) -> Result<(), BtfError> {
    let mut colors = vec![VisitColor::Unvisited; types.len()];
    let mut depths = vec![0usize; types.len()];
    let mut stack: Vec<DfsFrame> = Vec::new();

    for start_idx in 0..types.len() {
        if colors[start_idx] != VisitColor::Unvisited {
            continue;
        }
        let start_id = (start_idx + 1) as u32;
        colors[start_idx] = VisitColor::Visiting;
        stack.push(DfsFrame { type_id: start_id, next_child: 0 });

        while let Some(frame) = stack.last_mut() {
            let cur_id = frame.type_id;
            let cur_idx = (cur_id - 1) as usize;
            let cur_entry = types[cur_idx];
            let raw = read_raw_type_at(data, cur_entry.offset);
            let kind = btf_info_kind(raw.info);

            if let Some(child_id) =
                next_resolution_child(data, cur_entry, raw, kind, &mut frame.next_child)
            {
                let child_idx = (child_id - 1) as usize;
                match colors[child_idx] {
                    VisitColor::Unvisited => {
                        colors[child_idx] = VisitColor::Visiting;
                        stack.push(DfsFrame { type_id: child_id, next_child: 0 });
                    }
                    VisitColor::Visiting => {
                        return Err(BtfError::cycle(format!(
                            "cycle detected involving BTF type ID {child_id}"
                        )));
                    }
                    VisitColor::Visited => {}
                }
                continue;
            }

            // All children resolved; finalize `cur_id` and its post-order resolution depth.
            let (resolved_id, resolved_size, depth) = match kind {
                BTF_KIND_INT | BTF_KIND_ENUM | BTF_KIND_ENUM64 | BTF_KIND_FLOAT => {
                    (cur_id, Some(raw.size_or_type), 0)
                }
                BTF_KIND_PTR => (cur_id, Some(PTR_SIZE), 0),
                BTF_KIND_TYPEDEF | BTF_KIND_VOLATILE | BTF_KIND_CONST | BTF_KIND_RESTRICT
                | BTF_KIND_TYPE_TAG => {
                    if raw.size_or_type == 0 {
                        (0, None, 1)
                    } else {
                        let target_idx = (raw.size_or_type - 1) as usize;
                        let target = types[target_idx];
                        (target.resolved_id, target.resolved_size, depths[target_idx] + 1)
                    }
                }
                BTF_KIND_ARRAY => {
                    let (total_size, depth) =
                        resolve_array_size_and_depth(data, types, &depths, cur_id, cur_entry)?;
                    (cur_id, Some(total_size), depth)
                }
                BTF_KIND_STRUCT | BTF_KIND_UNION => {
                    let depth =
                        validate_composite_members(data, types, &depths, cur_id, cur_entry, raw)?;
                    (cur_id, Some(raw.size_or_type), depth)
                }
                BTF_KIND_FWD | BTF_KIND_FUNC | BTF_KIND_FUNC_PROTO | BTF_KIND_VAR
                | BTF_KIND_DATASEC | BTF_KIND_DECL_TAG => (cur_id, None, 0),
                _ => unreachable!("validated in pass 1"),
            };

            if depth > MAX_RESOLVE_DEPTH {
                return Err(BtfError::too_big(format!(
                    "type {cur_id}: type resolution depth exceeds maximum {MAX_RESOLVE_DEPTH}"
                )));
            }
            let slot = &mut types[cur_idx];
            slot.resolved_id = resolved_id;
            slot.resolved_size = resolved_size;
            depths[cur_idx] = depth;
            colors[cur_idx] = VisitColor::Visited;
            stack.pop();
        }
    }

    Ok(())
}

const fn is_ptr_or_modifier_kind(kind: u32) -> bool {
    matches!(
        kind,
        BTF_KIND_PTR
            | BTF_KIND_TYPEDEF
            | BTF_KIND_VOLATILE
            | BTF_KIND_CONST
            | BTF_KIND_RESTRICT
            | BTF_KIND_TYPE_TAG
    )
}

/// Checks pointer-and-modifier chains for cycles and `MAX_RESOLVE_DEPTH`, stopping at non-pointer,
/// non-modifier targets so self-referential composites through `PTR` remain valid.
fn validate_pointer_chains(data: &[u8], types: &[TypeEntry]) -> Result<(), BtfError> {
    let mut colors = vec![VisitColor::Unvisited; types.len()];
    let mut depths = vec![0usize; types.len()];
    let mut chain = Vec::new();

    for start_idx in 0..types.len() {
        if colors[start_idx] != VisitColor::Unvisited {
            continue;
        }
        let mut cur_idx = start_idx;
        let mut base_depth = 0usize;
        loop {
            let raw = read_raw_type_at(data, types[cur_idx].offset);
            if !is_ptr_or_modifier_kind(btf_info_kind(raw.info)) {
                colors[cur_idx] = VisitColor::Visited;
                break;
            }
            colors[cur_idx] = VisitColor::Visiting;
            chain.push(cur_idx);
            let target_id = raw.size_or_type;
            if target_id == 0 {
                break;
            }
            let next_idx = (target_id - 1) as usize;
            match colors[next_idx] {
                VisitColor::Unvisited => cur_idx = next_idx,
                VisitColor::Visiting => {
                    return Err(BtfError::cycle(format!(
                        "cycle detected involving BTF type ID {target_id}"
                    )));
                }
                VisitColor::Visited => {
                    base_depth = depths[next_idx];
                    break;
                }
            }
        }
        let mut depth = base_depth;
        while let Some(idx) = chain.pop() {
            depth += 1;
            if depth > MAX_RESOLVE_DEPTH {
                return Err(BtfError::too_big(format!(
                    "type {}: pointer resolution depth exceeds maximum {MAX_RESOLVE_DEPTH}",
                    idx + 1
                )));
            }
            depths[idx] = depth;
            colors[idx] = VisitColor::Visited;
        }
    }
    Ok(())
}

fn validate_datasec_semantics(
    data: &[u8],
    types: &[TypeEntry],
    entry: TypeEntry,
    raw: RawBtfType,
) -> Result<(), BtfError> {
    let datasec_size = raw.size_or_type;
    if datasec_size == 0 {
        return Err(BtfError::invalid("DATASEC must have non-zero size"));
    }
    let mut prev_end = 0u32;
    for i in 0..btf_info_vlen(raw.info) {
        let vsi = read_var_secinfo(data, entry, i);
        if vsi.size == 0 {
            return Err(BtfError::invalid("DATASEC var size must be non-zero"));
        }
        if vsi.offset < prev_end {
            return Err(BtfError::invalid("DATASEC entries overlap or are unsorted"));
        }
        let end = vsi
            .offset
            .checked_add(vsi.size)
            .ok_or_else(|| BtfError::invalid("DATASEC entry offset/size overflow"))?;
        if end > datasec_size {
            return Err(BtfError::invalid("DATASEC entry extends past section size"));
        }
        let var_raw = read_raw_type_at(data, types[(vsi.type_ - 1) as usize].offset);
        let var_target = types[(var_raw.size_or_type - 1) as usize];
        if let Some(var_size) = var_target.resolved_size {
            if vsi.size < var_size {
                return Err(BtfError::invalid(format!(
                    "DATASEC entry size {} is smaller than VAR type size {var_size}",
                    vsi.size
                )));
            }
        }
        prev_end = end;
    }
    Ok(())
}

fn validate_resolved_semantics(data: &[u8], types: &[TypeEntry]) -> Result<(), BtfError> {
    for (idx, &entry) in types.iter().enumerate() {
        let type_id = idx + 1;
        let raw = read_raw_type_at(data, entry.offset);
        let kind = btf_info_kind(raw.info);

        match kind {
            BTF_KIND_FUNC_PROTO => {
                if raw.size_or_type != 0
                    && types[(raw.size_or_type - 1) as usize].resolved_size.is_none()
                {
                    return Err(BtfError::invalid("FUNC_PROTO return type is not a value type"));
                }
                for p in 0..btf_info_vlen(raw.info) {
                    let param = read_param(data, entry, p);
                    if param.type_ != 0 && types[(param.type_ - 1) as usize].resolved_size.is_none()
                    {
                        return Err(BtfError::invalid(
                            "FUNC_PROTO parameter type is not a value type",
                        ));
                    }
                }
            }
            BTF_KIND_VAR => {
                let target = types[(raw.size_or_type - 1) as usize];
                if target.resolved_size.is_none() {
                    return Err(BtfError::invalid(format!(
                        "type {type_id}: VAR target has no concrete size"
                    )));
                }
            }
            BTF_KIND_DATASEC => validate_datasec_semantics(data, types, entry, raw)?,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use linux_uapi::{BTF_VAR_GLOBAL_EXTERN, btf_func_linkage_BTF_FUNC_EXTERN};
    use zerocopy::IntoBytes;

    #[derive(Default)]
    struct BtfBuilder {
        types: Vec<u8>,
        strings: Vec<u8>,
        next_id: u32,
    }

    impl BtfBuilder {
        fn new() -> Self {
            Self { types: Vec::new(), strings: vec![0], next_id: 1 }
        }

        fn add_str(&mut self, s: &str) -> u32 {
            let off = self.strings.len() as u32;
            self.strings.extend_from_slice(s.as_bytes());
            self.strings.push(0);
            off
        }

        fn push_raw_type(&mut self, name_off: u32, info: u32, size_or_type: u32) -> u32 {
            self.types.extend_from_slice(&name_off.to_ne_bytes());
            self.types.extend_from_slice(&info.to_ne_bytes());
            self.types.extend_from_slice(&size_or_type.to_ne_bytes());
            let id = self.next_id;
            self.next_id += 1;
            id
        }

        fn make_info(kind: u32, vlen: u32, kflag: bool) -> u32 {
            ((u32::from(kflag)) << 31) | ((kind & 0x1f) << 24) | (vlen & 0xffff)
        }

        fn add_int(&mut self, name: &str, size: u32, encoding: u32, offset: u32, bits: u32) -> u32 {
            let name_off = self.add_str(name);
            let id = self.push_raw_type(name_off, Self::make_info(BTF_KIND_INT, 0, false), size);
            let word = (encoding << 24) | (offset << 16) | bits;
            self.types.extend_from_slice(&word.to_ne_bytes());
            id
        }

        fn add_u32(&mut self) -> u32 {
            self.add_int("unsigned int", 4, 0, 0, 32)
        }

        fn add_ptr(&mut self, target: u32) -> u32 {
            self.push_raw_type(0, Self::make_info(BTF_KIND_PTR, 0, false), target)
        }

        fn add_array(&mut self, elem_type: u32, index_type: u32, nelems: u32) -> u32 {
            let id = self.push_raw_type(0, Self::make_info(BTF_KIND_ARRAY, 0, false), 0);
            let arr = btf_array { type_: elem_type, index_type, nelems };
            self.types.extend_from_slice(arr.as_bytes());
            id
        }

        fn add_composite(
            &mut self,
            kind: u32,
            name: Option<&str>,
            size: u32,
            kflag: bool,
            members: &[(Option<&str>, u32, u32)],
        ) -> u32 {
            let name_off = name.map(|n| self.add_str(n)).unwrap_or(0);
            let id = self.push_raw_type(
                name_off,
                Self::make_info(kind, members.len() as u32, kflag),
                size,
            );
            for &(mname, mtype, moff) in members {
                let mname_off = mname.map(|n| self.add_str(n)).unwrap_or(0);
                let member = btf_member { name_off: mname_off, type_: mtype, offset: moff };
                self.types.extend_from_slice(member.as_bytes());
            }
            id
        }

        fn add_struct(
            &mut self,
            name: Option<&str>,
            size: u32,
            members: &[(Option<&str>, u32, u32)],
        ) -> u32 {
            self.add_composite(BTF_KIND_STRUCT, name, size, false, members)
        }

        fn add_struct_kflag(
            &mut self,
            name: Option<&str>,
            size: u32,
            members: &[(Option<&str>, u32, u32)],
        ) -> u32 {
            self.add_composite(BTF_KIND_STRUCT, name, size, true, members)
        }

        fn add_union(
            &mut self,
            name: Option<&str>,
            size: u32,
            members: &[(Option<&str>, u32, u32)],
        ) -> u32 {
            self.add_composite(BTF_KIND_UNION, name, size, false, members)
        }

        fn add_typedef(&mut self, name: &str, target: u32) -> u32 {
            let name_off = self.add_str(name);
            self.push_raw_type(name_off, Self::make_info(BTF_KIND_TYPEDEF, 0, false), target)
        }

        fn add_modifier(&mut self, kind: u32, target: u32) -> u32 {
            self.push_raw_type(0, Self::make_info(kind, 0, false), target)
        }

        fn add_fwd(&mut self, name: &str) -> u32 {
            let name_off = self.add_str(name);
            self.push_raw_type(name_off, Self::make_info(BTF_KIND_FWD, 0, false), 0)
        }

        fn add_float(&mut self, name: &str, size: u32) -> u32 {
            let name_off = self.add_str(name);
            self.push_raw_type(name_off, Self::make_info(BTF_KIND_FLOAT, 0, false), size)
        }

        fn add_enum(
            &mut self,
            name: Option<&str>,
            size: u32,
            signed: bool,
            vals: &[(&str, i32)],
        ) -> u32 {
            let name_off = name.map(|n| self.add_str(n)).unwrap_or(0);
            let id = self.push_raw_type(
                name_off,
                Self::make_info(BTF_KIND_ENUM, vals.len() as u32, signed),
                size,
            );
            for &(vname, val) in vals {
                let voff = self.add_str(vname);
                self.types.extend_from_slice(btf_enum { name_off: voff, val }.as_bytes());
            }
            id
        }

        fn add_func_proto(&mut self, ret_type: u32, params: &[(Option<&str>, u32)]) -> u32 {
            let id = self.push_raw_type(
                0,
                Self::make_info(BTF_KIND_FUNC_PROTO, params.len() as u32, false),
                ret_type,
            );
            for &(pname, ptype) in params {
                let poff = pname.map(|n| self.add_str(n)).unwrap_or(0);
                self.types.extend_from_slice(btf_param { name_off: poff, type_: ptype }.as_bytes());
            }
            id
        }

        fn add_func(&mut self, name: &str, linkage: u32, proto_id: u32) -> u32 {
            let name_off = self.add_str(name);
            self.push_raw_type(name_off, Self::make_info(BTF_KIND_FUNC, linkage, false), proto_id)
        }

        fn add_var(&mut self, name: &str, linkage: u32, type_id: u32) -> u32 {
            let name_off = self.add_str(name);
            let id = self.push_raw_type(name_off, Self::make_info(BTF_KIND_VAR, 0, false), type_id);
            self.types.extend_from_slice(btf_var { linkage }.as_bytes());
            id
        }

        fn add_datasec(&mut self, name: &str, size: u32, entries: &[(u32, u32, u32)]) -> u32 {
            let name_off = self.add_str(name);
            let id = self.push_raw_type(
                name_off,
                Self::make_info(BTF_KIND_DATASEC, entries.len() as u32, false),
                size,
            );
            for &(type_, offset, entry_size) in entries {
                let vsi = btf_var_secinfo { type_, offset, size: entry_size };
                self.types.extend_from_slice(vsi.as_bytes());
            }
            id
        }

        fn add_decl_tag(&mut self, name: &str, target: u32, component_idx: i32) -> u32 {
            let name_off = self.add_str(name);
            let id =
                self.push_raw_type(name_off, Self::make_info(BTF_KIND_DECL_TAG, 0, false), target);
            self.types.extend_from_slice(btf_decl_tag { component_idx }.as_bytes());
            id
        }

        fn add_type_tag(&mut self, name: &str, target: u32) -> u32 {
            let name_off = self.add_str(name);
            self.push_raw_type(name_off, Self::make_info(BTF_KIND_TYPE_TAG, 0, false), target)
        }

        fn add_spin_lock(&mut self) -> u32 {
            let u32_id = self.add_u32();
            self.add_struct(Some("bpf_spin_lock"), 4, &[(Some("val"), u32_id, 0)])
        }

        fn build(self) -> Vec<u8> {
            let header = btf_header {
                magic: BTF_MAGIC as u16,
                version: BTF_VERSION as u8,
                flags: 0,
                hdr_len: size_of::<btf_header>() as u32,
                type_off: 0,
                type_len: self.types.len() as u32,
                str_off: self.types.len() as u32,
                str_len: self.strings.len() as u32,
            };
            let mut out =
                Vec::with_capacity(size_of::<btf_header>() + self.types.len() + self.strings.len());
            out.extend_from_slice(header.as_bytes());
            out.extend_from_slice(&self.types);
            out.extend_from_slice(&self.strings);
            out
        }
    }

    #[test]
    fn test_all_19_kinds_valid() {
        let mut b = BtfBuilder::new();
        // 1: INT
        let int_id = b.add_int("int", 4, BTF_INT_SIGNED, 0, 32);
        let u32_id = b.add_u32();
        // 2: PTR (including PTR to void = 0)
        let void_ptr_id = b.add_ptr(0);
        let int_ptr_id = b.add_ptr(int_id);
        // 3: ARRAY
        let arr_id = b.add_array(int_id, u32_id, 4);
        // 4: STRUCT (with kflag bitfield)
        let struct_id = b.add_struct_kflag(
            Some("node"),
            16,
            &[(Some("bits"), u32_id, (3u32 << 24) | 0), (Some("next"), void_ptr_id, 64)],
        );
        // 5: UNION
        let union_id = b.add_union(None, 8, &[(Some("a"), int_id, 0), (Some("p"), int_ptr_id, 0)]);
        // 6: ENUM
        let enum_name = b.add_str("color");
        let enum_id = b.push_raw_type(enum_name, BtfBuilder::make_info(BTF_KIND_ENUM, 1, true), 4);
        let red_off = b.add_str("RED");
        b.types.extend_from_slice(btf_enum { name_off: red_off, val: -1 }.as_bytes());
        // 7: FWD
        let fwd_name = b.add_str("opaque");
        let fwd_id = b.push_raw_type(fwd_name, BtfBuilder::make_info(BTF_KIND_FWD, 0, false), 0);
        // 8: TYPEDEF
        let td_id = b.add_typedef("my_int", int_id);
        // 9..11: VOLATILE, CONST, RESTRICT
        let vol_id = b.add_modifier(BTF_KIND_VOLATILE, td_id);
        let const_id = b.add_modifier(BTF_KIND_CONST, vol_id);
        let restrict_id = b.add_modifier(BTF_KIND_RESTRICT, int_ptr_id);
        // 13: FUNC_PROTO (with variadic tail param)
        let fp_id = b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_FUNC_PROTO, 2, false), 0);
        let p_name = b.add_str("x");
        b.types.extend_from_slice(btf_param { name_off: p_name, type_: int_id }.as_bytes());
        b.types.extend_from_slice(btf_param { name_off: 0, type_: 0 }.as_bytes());
        // 12: FUNC
        let fn_name = b.add_str("helper.isra.0");
        let fn_id = b.push_raw_type(
            fn_name,
            BtfBuilder::make_info(BTF_KIND_FUNC, btf_func_linkage_BTF_FUNC_GLOBAL, false),
            fp_id,
        );
        // 14: VAR
        let var_name = b.add_str("g_val");
        let var_id = b.push_raw_type(var_name, BtfBuilder::make_info(BTF_KIND_VAR, 0, false), 1);
        b.types.extend_from_slice(btf_var { linkage: BTF_VAR_GLOBAL_ALLOCATED }.as_bytes());
        // 15: DATASEC
        let ds_name = b.add_str(".data");
        let ds_id = b.push_raw_type(ds_name, BtfBuilder::make_info(BTF_KIND_DATASEC, 1, false), 8);
        b.types.extend_from_slice(btf_var_secinfo { type_: var_id, offset: 0, size: 4 }.as_bytes());
        // 16: FLOAT
        let flt_name = b.add_str("double");
        let flt_id = b.push_raw_type(flt_name, BtfBuilder::make_info(BTF_KIND_FLOAT, 0, false), 8);
        // 17: DECL_TAG
        let dt_name = b.add_str("tag_a");
        let dt_id =
            b.push_raw_type(dt_name, BtfBuilder::make_info(BTF_KIND_DECL_TAG, 0, false), fn_id);
        b.types.extend_from_slice(btf_decl_tag { component_idx: 0 }.as_bytes());
        // 18: TYPE_TAG
        let tt_name = b.add_str("rcu");
        let _tt_id =
            b.push_raw_type(tt_name, BtfBuilder::make_info(BTF_KIND_TYPE_TAG, 0, false), int_id);
        // 19: ENUM64
        let e64_name = b.add_str("big_enum");
        let e64_id = b.push_raw_type(e64_name, BtfBuilder::make_info(BTF_KIND_ENUM64, 1, false), 8);
        let big_off = b.add_str("BIG");
        b.types.extend_from_slice(
            btf_enum64 { name_off: big_off, val_lo32: 1, val_hi32: 2 }.as_bytes(),
        );

        let raw = b.build();
        let (parsed, log) = BtfTypes::parse_with_log(raw.clone(), true);
        let btf = parsed.expect("all 19 kinds should validate");
        assert_eq!(btf.raw_data(), raw.as_slice());
        assert!(log.contains("[1] INT 'int'"));
        assert!(log.contains("PTR (anon)"));
        assert_eq!(btf.resolve_type_size(int_id), Ok(4));
        assert_eq!(btf.resolve_type_size(void_ptr_id), Ok(8));
        assert_eq!(btf.resolve_type_size(arr_id), Ok(16));
        assert_eq!(btf.resolve_type_size(struct_id), Ok(16));
        assert_eq!(btf.resolve_type_size(union_id), Ok(8));
        assert_eq!(btf.resolve_type_size(enum_id), Ok(4));
        assert_eq!(btf.resolve_type_size(const_id), Ok(4));
        assert_eq!(btf.resolve_type_size(restrict_id), Ok(8));
        assert_eq!(btf.resolve_type_size(var_id), Ok(4));
        assert_eq!(btf.resolve_type_size(ds_id), Ok(8));
        assert_eq!(btf.resolve_type_size(flt_id), Ok(8));
        assert_eq!(btf.resolve_type_size(e64_id), Ok(8));
        assert_eq!(btf.resolve_type_size(0).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(fwd_id).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(fn_id).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(fp_id).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(dt_id).unwrap_err().kind, BtfErrorKind::Invalid);
    }

    #[test]
    fn test_self_referential_struct_via_ptr_allowed() {
        let mut b = BtfBuilder::new();
        // Type 1: struct list { struct list *next; };
        // Type 2: PTR -> 1
        let _s = b.add_struct(Some("list"), 8, &[(Some("next"), 2, 0)]);
        let _p = b.add_ptr(1);
        let btf = BtfTypes::parse(b.build()).expect("pointer cycle should be valid");
        assert_eq!(btf.resolve_type_size(1), Ok(8));
    }

    fn assert_parse_err(raw: Vec<u8>, expected_kind: BtfErrorKind, expected_substr: &str) {
        let err = BtfTypes::parse(raw).expect_err("expected BTF parse failure");
        assert_eq!(err.kind, expected_kind, "unexpected error kind: {err}");
        assert!(
            err.message.contains(expected_substr),
            "expected error containing {expected_substr:?}, got {err:?}"
        );
    }

    fn raw_with_header(header: btf_header, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(size_of::<btf_header>() + body.len());
        out.extend_from_slice(header.as_bytes());
        out.extend_from_slice(body);
        out
    }

    fn base_header(type_off: u32, type_len: u32, str_off: u32, str_len: u32) -> btf_header {
        btf_header {
            magic: BTF_MAGIC as u16,
            version: BTF_VERSION as u8,
            flags: 0,
            hdr_len: size_of::<btf_header>() as u32,
            type_off,
            type_len,
            str_off,
            str_len,
        }
    }

    #[test]
    fn test_header_and_section_errors() {
        assert_parse_err(vec![], BtfErrorKind::Invalid, "truncated btf_header");
        assert_parse_err(vec![0u8; 23], BtfErrorKind::Invalid, "truncated btf_header");

        let mut valid_builder = BtfBuilder::new();
        valid_builder.add_ptr(0);
        let valid = valid_builder.build();
        assert!(BtfTypes::parse(valid.clone()).is_ok());

        // Standalone BTF payload with an empty type section is rejected.
        assert_parse_err(BtfBuilder::new().build(), BtfErrorKind::Invalid, "type section is empty");

        // Bad magic, version, and flags.
        let mut bad = valid.clone();
        bad[0] ^= 0xff;
        assert_parse_err(bad, BtfErrorKind::Invalid, "invalid BTF magic");

        let mut bad = valid.clone();
        bad[2] = 2;
        assert_parse_err(bad, BtfErrorKind::Invalid, "unsupported BTF version");

        let mut bad = valid.clone();
        bad[3] = 1;
        assert_parse_err(bad, BtfErrorKind::Invalid, "unsupported BTF flags");

        // Invalid hdr_len (too small, unaligned, exceeds payload).
        for hdr_len in [20u32, 26u32, 32u32] {
            let mut hdr = base_header(0, 0, 0, 1);
            hdr.hdr_len = hdr_len;
            assert_parse_err(
                raw_with_header(hdr, &[0]),
                BtfErrorKind::Invalid,
                "invalid BTF hdr_len",
            );
        }

        // Zeroed extra header bytes accepted; non-zero extra header bytes return TooBig.
        let ptr_record: [u32; 3] = [0, BTF_KIND_PTR << 24, 0];
        let mut hdr = base_header(0, 12, 12, 1);
        hdr.hdr_len = 28;
        let mut ext_body = vec![0u8; 4];
        ext_body.extend_from_slice(ptr_record.as_bytes());
        ext_body.push(0);
        let mut ext = raw_with_header(hdr, &ext_body);
        assert!(BtfTypes::parse(ext.clone()).is_ok());
        ext[27] = 1;
        assert_parse_err(ext, BtfErrorKind::TooBig, "non-zero trailing bytes in BTF header");

        // Unaligned type_off.
        assert_parse_err(
            raw_with_header(base_header(2, 0, 0, 2), &[0u8; 2]),
            BtfErrorKind::Invalid,
            "type_off is not 4-byte aligned",
        );

        // String section before type section is rejected even when contiguous and aligned.
        let mut reversed_body = Vec::from(*b"\0ok\0");
        reversed_body.extend_from_slice(ptr_record.as_bytes());
        let reversed = raw_with_header(base_header(4, 12, 0, 4), &reversed_body);
        assert_parse_err(
            reversed,
            BtfErrorKind::Invalid,
            "string section must follow type section",
        );

        // Gap between sections (leading gap and middle gap).
        assert_parse_err(
            raw_with_header(base_header(0, 0, 2, 1), &[0u8; 3]),
            BtfErrorKind::Invalid,
            "gap between BTF sections",
        );
        let mut gap_body = Vec::from(ptr_record.as_bytes());
        gap_body.extend_from_slice(&[0u8; 5]);
        assert_parse_err(
            raw_with_header(base_header(0, 12, 16, 1), &gap_body),
            BtfErrorKind::Invalid,
            "gap between BTF sections",
        );

        // Trailing bytes after sections.
        assert_parse_err(
            raw_with_header(base_header(0, 0, 0, 1), &[0u8; 4]),
            BtfErrorKind::Invalid,
            "trailing bytes after BTF sections",
        );

        // Overlapping type and string sections.
        let mut buf = BtfBuilder::new();
        buf.add_ptr(0);
        let mut raw = buf.build();
        let mut hdr = btf_header::read_from_prefix(&raw).unwrap().0;
        hdr.str_off = 0;
        raw[..24].copy_from_slice(hdr.as_bytes());
        assert_parse_err(raw, BtfErrorKind::Invalid, "sections overlap");

        // Section extending past payload.
        assert_parse_err(
            raw_with_header(base_header(0, 0, 0, 4), &[0u8; 1]),
            BtfErrorKind::Invalid,
            "section out of bounds",
        );

        // Empty string section.
        assert_parse_err(
            raw_with_header(base_header(0, 12, 12, 0), ptr_record.as_bytes()),
            BtfErrorKind::Invalid,
            "string section is empty",
        );

        // String section not starting or ending with NUL.
        for s in [b"a\0".as_slice(), b"\0a".as_slice()] {
            let mut body = Vec::from(ptr_record.as_bytes());
            body.extend_from_slice(s);
            assert_parse_err(
                raw_with_header(base_header(0, 12, 12, s.len() as u32), &body),
                BtfErrorKind::Invalid,
                "start and end with NUL",
            );
        }

        // Truncated type section.
        assert_parse_err(
            raw_with_header(base_header(0, 4, 4, 1), &[0u8; 5]),
            BtfErrorKind::Invalid,
            "truncated btf_type",
        );
    }

    #[test]
    fn test_names_and_string_limits() {
        // Out-of-bounds name_off.
        let mut b = BtfBuilder::new();
        b.push_raw_type(999, BtfBuilder::make_info(BTF_KIND_STRUCT, 0, false), 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "out of bounds");

        // name_off exceeding BTF_MAX_NAME_OFFSET.
        let mut b = BtfBuilder::new();
        b.push_raw_type(
            BTF_MAX_NAME_OFFSET + 1,
            BtfBuilder::make_info(BTF_KIND_STRUCT, 0, false),
            0,
        );
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "BTF_MAX_NAME_OFFSET");

        // Maximum-length name (512 bytes) is accepted; 513 bytes is rejected.
        let max_name = "a".repeat(MAX_NAME_LEN);
        let mut b = BtfBuilder::new();
        b.add_struct(Some(&max_name), 0, &[]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let too_long = "a".repeat(MAX_NAME_LEN + 1);
        let mut b = BtfBuilder::new();
        b.add_struct(Some(&too_long), 0, &[]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "exceeds maximum length");

        // Leading and embedded dots are allowed in identifiers (e.g. `.L__const.*`, `.L.str`).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_var(".L__const.foo", BTF_VAR_STATIC, u32_id);
        b.add_var(".L.str", BTF_VAR_STATIC, u32_id);
        let fp = b.add_func_proto(0, &[]);
        b.add_func(".fn.part.0", btf_func_linkage_BTF_FUNC_STATIC, fp);
        b.add_typedef("a.b", u32_id);
        assert!(BtfTypes::parse(b.build()).is_ok());

        // Anonymous INT and FLOAT (name_off == 0) are accepted; out-of-bounds offsets fail.
        let mut b = BtfBuilder::new();
        let anon_int = b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_INT, 0, false), 4);
        b.types.extend_from_slice(&32u32.to_ne_bytes());
        let anon_flt = b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_FLOAT, 0, false), 4);
        let parsed = BtfTypes::parse(b.build()).expect("anonymous INT/FLOAT should validate");
        assert_eq!(parsed.resolve_type_size(anon_int), Ok(4));
        assert_eq!(parsed.resolve_type_size(anon_flt), Ok(4));

        let mut b = BtfBuilder::new();
        b.push_raw_type(999, BtfBuilder::make_info(BTF_KIND_INT, 0, false), 4);
        b.types.extend_from_slice(&32u32.to_ne_bytes());
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "out of bounds");

        let mut b = BtfBuilder::new();
        b.push_raw_type(999, BtfBuilder::make_info(BTF_KIND_FLOAT, 0, false), 4);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "out of bounds");

        // Invalid C identifier, missing required name, and non-anonymous PTR.
        let mut b = BtfBuilder::new();
        b.add_typedef("1bad", 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid identifier");

        let mut b = BtfBuilder::new();
        b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_TYPEDEF, 0, false), 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "requires a name");

        let mut b = BtfBuilder::new();
        let name = b.add_str("p");
        b.push_raw_type(name, BtfBuilder::make_info(BTF_KIND_PTR, 0, false), 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "must be anonymous");
    }

    #[test]
    fn test_kinds_and_record_limits() {
        // Reserved info bits.
        let mut b = BtfBuilder::new();
        b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_PTR, 0, false) | (1 << 29), 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "reserved bits");

        // Unknown kinds 0 and 20.
        for kind in [0u32, 20u32] {
            let mut b = BtfBuilder::new();
            b.push_raw_type(0, BtfBuilder::make_info(kind, 0, false), 0);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "unsupported BTF kind");
        }

        // INT with non-zero kflag/vlen, invalid sizes, reserved/bad encodings, or invalid bits.
        for (vlen, kflag) in [(1, false), (0, true)] {
            let mut b = BtfBuilder::new();
            b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_INT, vlen, kflag), 4);
            b.types.extend_from_slice(&32u32.to_ne_bytes());
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "INT must have kflag=0 and vlen=0");
        }
        for size in [0u32, 17] {
            let mut b = BtfBuilder::new();
            b.add_int("bad", size, 0, 0, 8);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid INT size");
        }
        for enc_word in [(1u32 << 8) | 32, (1u32 << 31) | 32] {
            let mut b = BtfBuilder::new();
            b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_INT, 0, false), 4);
            b.types.extend_from_slice(&enc_word.to_ne_bytes());
            assert_parse_err(
                b.build(),
                BtfErrorKind::Invalid,
                "non-zero reserved bits in INT encoding",
            );
        }
        for encoding in [0x8u32, BTF_INT_SIGNED | BTF_INT_BOOL] {
            let mut b = BtfBuilder::new();
            b.add_int("bad", 4, encoding, 0, 32);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid INT encoding");
        }
        for (size, off, bits) in [(4u32, 0u32, 0u32), (16, 0, 129), (4, 16, 24)] {
            let mut b = BtfBuilder::new();
            b.add_int("bad", size, 0, off, bits);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid INT bits");
        }

        // ENUM, ENUM64, and FLOAT with invalid sizes.
        for size in [0u32, 3, 16] {
            let mut b = BtfBuilder::new();
            b.add_enum(Some("bad"), size, false, &[]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid ENUM size");

            let mut b = BtfBuilder::new();
            b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_ENUM64, 0, false), size);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid ENUM64 size");
        }
        for size in [0u32, 1, 3, 32] {
            let mut b = BtfBuilder::new();
            b.add_float("bad", size);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid FLOAT size");
        }

        // Payload exceeding BTF_MAX_SIZE.
        let (res, log) = BtfTypes::parse_with_log(vec![0u8; BTF_MAX_SIZE + 1], false);
        assert_eq!(res.unwrap_err().kind, BtfErrorKind::TooBig);
        assert!(log.contains("BTF_MAX_SIZE"));

        // BTF_MAX_TYPE includes implicit void (ID 0), so BTF_MAX_TYPE - 1 defined types succeed
        // and BTF_MAX_TYPE defined types fail with TooBig (both fit within BTF_MAX_SIZE).
        let build_ptrs = |count: usize| {
            let ptr_record: [u32; 3] = [0, BTF_KIND_PTR << 24, 0];
            let ptr_bytes = ptr_record.as_bytes();
            let type_len = (count * ptr_bytes.len()) as u32;
            let mut raw = Vec::with_capacity(size_of::<btf_header>() + type_len as usize + 1);
            raw.extend_from_slice(base_header(0, type_len, type_len, 1).as_bytes());
            for _ in 0..count {
                raw.extend_from_slice(ptr_bytes);
            }
            raw.push(0);
            raw
        };
        assert!(BtfTypes::parse(build_ptrs(BTF_MAX_TYPE as usize - 1)).is_ok());
        assert_parse_err(build_ptrs(BTF_MAX_TYPE as usize), BtfErrorKind::TooBig, "BTF_MAX_TYPE");
    }

    #[test]
    fn test_cycles_and_resolve_depth() {
        // Direct typedef cycle: 1 -> 2 -> 1.
        let mut b = BtfBuilder::new();
        b.add_typedef("a", 2);
        b.add_typedef("b", 1);
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        // Direct struct cycle: struct s { struct s x; };
        let mut b = BtfBuilder::new();
        b.add_struct(Some("s"), 4, &[(Some("x"), 1, 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        // Multi-hop cycle through TYPEDEF -> STRUCT -> ARRAY -> TYPEDEF.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32(); // 1
        let td_id = b.add_typedef("t", 3); // 2 -> 3
        let _s_id = b.add_struct(Some("s"), 4, &[(Some("a"), 4, 0)]); // 3 -> 4
        let _arr_id = b.add_array(td_id, u32_id, 1); // 4 -> 2
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        // Multi-hop cycle through ARRAY -> STRUCT -> ARRAY.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32(); // 1
        let arr_id = b.add_array(3, u32_id, 2); // 2 -> 3
        let _s_id = b.add_struct(Some("s"), 8, &[(Some("a"), arr_id, 0)]); // 3 -> 2
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        // Modifier chain at MAX_RESOLVE_DEPTH is accepted; +1 returns TooBig.
        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..MAX_RESOLVE_DEPTH {
            cur = b.add_modifier(BTF_KIND_CONST, cur);
        }
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..=MAX_RESOLVE_DEPTH {
            cur = b.add_modifier(BTF_KIND_CONST, cur);
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "resolution depth");

        // Modifier chain targeting void exceeding MAX_RESOLVE_DEPTH returns TooBig.
        let mut b = BtfBuilder::new();
        let mut cur = 0;
        for _ in 0..=MAX_RESOLVE_DEPTH {
            cur = b.add_modifier(BTF_KIND_CONST, cur);
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "resolution depth");

        // Nested STRUCT exceeding MAX_RESOLVE_DEPTH returns TooBig.
        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..=MAX_RESOLVE_DEPTH {
            cur = b.add_struct(None, 4, &[(Some("x"), cur, 0)]);
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "resolution depth");

        // Nested ARRAY exceeding MAX_RESOLVE_DEPTH returns TooBig.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let mut cur = u32_id;
        for _ in 0..=MAX_RESOLVE_DEPTH {
            cur = b.add_array(cur, u32_id, 1);
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "resolution depth");

        // Direct PTR self-cycle, 2-node PTR cycle, and PTR -> TYPEDEF -> PTR cycle.
        let mut b = BtfBuilder::new();
        b.add_ptr(1);
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        let mut b = BtfBuilder::new();
        b.add_ptr(2);
        b.add_ptr(1);
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        let mut b = BtfBuilder::new();
        b.add_ptr(2);
        b.add_typedef("p", 1);
        assert_parse_err(b.build(), BtfErrorKind::Cycle, "cycle detected");

        // Pointer chain at MAX_RESOLVE_DEPTH passes; +1 (including mixed PTR/modifier) is TooBig.
        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..MAX_RESOLVE_DEPTH {
            cur = b.add_ptr(cur);
        }
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..=MAX_RESOLVE_DEPTH {
            cur = b.add_ptr(cur);
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "pointer resolution depth");

        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for i in 0..=MAX_RESOLVE_DEPTH {
            cur = if i % 2 == 0 { b.add_ptr(cur) } else { b.add_modifier(BTF_KIND_CONST, cur) };
        }
        assert_parse_err(b.build(), BtfErrorKind::TooBig, "pointer resolution depth");

        // Pointers reset depth to 0 across composites, so alternating PTR/STRUCT chains stay valid.
        let mut b = BtfBuilder::new();
        let mut cur = b.add_u32();
        for _ in 0..(MAX_RESOLVE_DEPTH * 2) {
            cur = b.add_ptr(cur);
            cur = b.add_struct(None, PTR_SIZE, &[(Some("p"), cur, 0)]);
        }
        assert!(BtfTypes::parse(b.build()).is_ok());
    }

    #[test]
    fn test_composite_and_bitfield_validation() {
        // Struct member out of bounds.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_struct(Some("small"), 4, &[(Some("a"), u32_id, 32)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "extends past enclosing type");

        // Struct member non-monotonic offset.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_struct(Some("bad_order"), 8, &[(Some("b"), u32_id, 32), (Some("a"), u32_id, 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "non-decreasing");

        // Union member with non-zero offset.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_union(Some("bad_union"), 8, &[(Some("a"), u32_id, 8)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "union member offset must be 0");

        // Unsized member rejected.
        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        b.add_struct(Some("bad"), 8, &[(Some("f"), fwd, 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

        // kflag=true: valid regular int bitfield, non-bitfield, and enum bitfield.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let enum_id = b.add_enum(Some("e"), 4, false, &[("A", 0)]);
        b.add_struct_kflag(
            Some("ok"),
            8,
            &[
                (Some("a"), u32_id, (5 << 24) | 0),
                (Some("b"), enum_id, (3 << 24) | 5),
                (Some("c"), u32_id, 32),
            ],
        );
        assert!(BtfTypes::parse(b.build()).is_ok());

        // kflag=true: non-regular INT base (non-zero offset, partial width, non-power-of-2 size).
        for (size, off, bits, member_off) in
            [(4, 4, 8, (4 << 24) | 0), (4, 0, 16, (8 << 24) | 0), (4, 0, 16, 4), (3, 0, 24, 0)]
        {
            let mut b = BtfBuilder::new();
            let bad_int = b.add_int("bad_int", size, 0, off, bits);
            b.add_struct_kflag(Some("s"), 8, &[(Some("x"), bad_int, member_off)]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "regular integer type");
        }

        // kflag=true: bitfield_size > int_bits.
        let mut b = BtfBuilder::new();
        let u8_id = b.add_int("u8", 1, 0, 0, 8);
        b.add_struct_kflag(Some("s"), 4, &[(Some("x"), u8_id, (9 << 24) | 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "bitfield size exceeds");

        // kflag=true: bitfield_size == 0 must be byte-aligned.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_struct_kflag(Some("s"), 8, &[(Some("x"), u32_id, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "not byte-aligned");

        // kflag=true: bitfield on non-integer/enum member (PTR) rejected.
        let mut b = BtfBuilder::new();
        let ptr_id = b.add_ptr(0);
        b.add_struct_kflag(Some("s"), 8, &[(Some("p"), ptr_id, (1 << 24) | 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "must be an integer or enum");

        // kflag=true: enum bitfield exceeding enum width rejected.
        let mut b = BtfBuilder::new();
        let enum_id = b.add_enum(Some("e"), 1, false, &[("A", 0)]);
        b.add_struct_kflag(Some("s"), 4, &[(Some("e"), enum_id, (9 << 24) | 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "bitfield size exceeds");

        // kflag=false: legacy 8-bit u8 bitfield at bit offset 4 is allowed without byte alignment.
        let mut b = BtfBuilder::new();
        let u8_id = b.add_int("u8", 1, 0, 0, 8);
        let narrow_id = b.add_int("u32_4", 4, 0, 0, 4);
        b.add_struct(Some("legacy"), 2, &[(Some("lo"), narrow_id, 0), (Some("mid"), u8_id, 4)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        // kflag=false: legacy INT member extending past struct size is rejected.
        let mut b = BtfBuilder::new();
        let u8_id = b.add_int("u8", 1, 0, 0, 8);
        b.add_struct(Some("legacy_oob"), 1, &[(Some("mid"), u8_id, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "extends past enclosing type");

        // kflag=false: non-INT member must still be byte-aligned.
        let mut b = BtfBuilder::new();
        let ptr_id = b.add_ptr(0);
        b.add_struct(Some("bad_ptr"), 16, &[(Some("p"), ptr_id, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "not byte-aligned");

        // INT members whose byte-aligned copy span exceeds 128 bits are rejected.
        let mut b = BtfBuilder::new();
        let u128_id = b.add_int("u128", 16, 0, 0, 128);
        b.add_struct_kflag(Some("ok_124"), 16, &[(Some("x"), u128_id, (124 << 24) | 4)]);
        b.add_struct_kflag(Some("ok_128"), 16, &[(Some("x"), u128_id, (128 << 24) | 0)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let u128_id = b.add_int("u128", 16, 0, 0, 128);
        b.add_struct_kflag(Some("bad_128"), 20, &[(Some("x"), u128_id, (128 << 24) | 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "exceeds 128 bits");

        let mut b = BtfBuilder::new();
        let u128_id = b.add_int("u128", 16, 0, 0, 128);
        b.add_struct(Some("bad_legacy_128"), 20, &[(Some("x"), u128_id, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "exceeds 128 bits");

        let mut b = BtfBuilder::new();
        let u128_125 = b.add_int("u128_125", 16, 0, 3, 125);
        b.add_struct(Some("ok_legacy_128"), 16, &[(Some("x"), u128_125, 0)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let u128_125 = b.add_int("u128_125", 16, 0, 3, 125);
        b.add_struct(Some("bad_legacy_129"), 20, &[(Some("x"), u128_125, 1)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "exceeds 128 bits");

        // Legacy INT member combined bit offset overflowing u32 is rejected even in >= 512 MiB
        // structs, while exact u32::MAX passes.
        let large_size = 0x2000_0000 + 4;
        let mut b = BtfBuilder::new();
        let shifted = b.add_int("shifted", 4, 0, 8, 8);
        b.add_struct(Some("ok_max_off"), large_size, &[(Some("x"), shifted, u32::MAX - 8)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let shifted = b.add_int("shifted", 4, 0, 8, 8);
        b.add_struct(Some("ovf_off"), large_size, &[(Some("x"), shifted, u32::MAX - 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "bit offset overflow");

        // FLOAT members require min(PTR_SIZE, member_size)-byte alignment.
        for (size, bad_byte_off, ok_byte_off, struct_size) in
            [(2, 1, 2, 4), (4, 2, 4, 8), (8, 4, 8, 16), (12, 4, 8, 24), (16, 4, 8, 24)]
        {
            let mut b = BtfBuilder::new();
            let flt = b.add_float("f", size);
            b.add_struct(Some("bad_flt"), struct_size, &[(Some("f"), flt, bad_byte_off * 8)]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "FLOAT member offset");

            let mut b = BtfBuilder::new();
            let flt = b.add_float("f", size);
            b.add_struct(Some("ok_flt"), struct_size, &[(Some("f"), flt, ok_byte_off * 8)]);
            assert!(BtfTypes::parse(b.build()).is_ok());
        }
    }

    #[test]
    fn test_array_validation() {
        // Array size overflow.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_array(u32_id, u32_id, u32::MAX);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "ARRAY size overflow");

        // Unsized element type.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let fwd = b.add_fwd("opaque");
        b.add_array(fwd, u32_id, 1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

        // Non-regular INT element types (including via typedef) are rejected.
        for (size, off, bits) in [(4, 4, 8), (4, 0, 16), (3, 0, 24)] {
            let mut b = BtfBuilder::new();
            let u32_id = b.add_u32();
            let bad_elem = b.add_int("bad_elem", size, 0, off, bits);
            let td = b.add_typedef("t", bad_elem);
            b.add_array(td, u32_id, 2);
            assert_parse_err(
                b.build(),
                BtfErrorKind::Invalid,
                "ARRAY element INT must be a regular integer type",
            );
        }

        // ENUM and ENUM64 index types are rejected.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let enum_id = b.add_enum(Some("idx"), 4, false, &[("A", 0)]);
        b.add_array(u32_id, enum_id, 2);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "regular integer type");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let e64 = b.push_raw_type(0, BtfBuilder::make_info(BTF_KIND_ENUM64, 0, false), 8);
        b.add_array(u32_id, e64, 2);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "regular integer type");

        // Void, typedef-to-void, non-regular INT, and non-INT index types rejected.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_array(u32_id, 0, 1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "cannot reference void");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let void_td = b.add_typedef("v", 0);
        b.add_array(u32_id, void_td, 1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "index type cannot be void");

        for (size, off, bits) in [(4, 4, 8), (4, 0, 3), (3, 0, 24)] {
            let mut b = BtfBuilder::new();
            let u32_id = b.add_u32();
            let bad_idx = b.add_int("bad_idx", size, 0, off, bits);
            b.add_array(u32_id, bad_idx, 1);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "regular integer type");
        }

        for build_bad_idx in [
            |b: &mut BtfBuilder| b.add_ptr(0),
            |b: &mut BtfBuilder| b.add_struct(Some("s"), 4, &[]),
            |b: &mut BtfBuilder| b.add_float("float", 4),
        ] {
            let mut b = BtfBuilder::new();
            let u32_id = b.add_u32();
            let idx = build_bad_idx(&mut b);
            b.add_array(u32_id, idx, 1);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "regular integer type");
        }
    }

    #[test]
    fn test_modifiers_and_resolve_type_size() {
        // Dangling type ID.
        let mut b = BtfBuilder::new();
        b.add_ptr(42);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "out-of-range type ID");

        // PTR and CONST reject non-targetable kinds (FUNC, VAR, DATASEC, DECL_TAG).
        for wrapper in [BTF_KIND_PTR, BTF_KIND_CONST] {
            let mut b = BtfBuilder::new();
            let u32_id = b.add_u32();
            let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
            b.add_modifier(wrapper, var_id);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "targets invalid kind");
        }

        // TYPE_TAG may be targeted by PTR or TYPE_TAG, not by TYPEDEF/VOLATILE/CONST/RESTRICT.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let const_u32 = b.add_modifier(BTF_KIND_CONST, u32_id);
        let tag1 = b.add_type_tag("user", const_u32);
        b.add_ptr(tag1);
        let tag2 = b.add_type_tag("rcu", u32_id);
        b.add_type_tag("noderef", tag2);
        assert!(BtfTypes::parse(b.build()).is_ok());

        for kind in [BTF_KIND_CONST, BTF_KIND_VOLATILE, BTF_KIND_RESTRICT] {
            let mut b = BtfBuilder::new();
            let target = b.add_ptr(0);
            let tag = b.add_type_tag("user", target);
            b.add_modifier(kind, tag);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "targets invalid kind TYPE_TAG");
        }
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let tag = b.add_type_tag("user", u32_id);
        b.add_typedef("tagged_t", tag);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "targets invalid kind TYPE_TAG");

        // TYPE_TAG allows arbitrary non-empty UTF-8/whitespace strings and rejects empty strings.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_type_tag("tag_π", u32_id);
        b.add_type_tag("a b\tc", u32_id);
        assert!(BtfTypes::parse(b.build()).is_ok());

        for name_off in [0u32, 1u32] {
            let mut b = BtfBuilder::new();
            let u32_id = if name_off == 1 {
                let empty_off = b.add_str("");
                assert_eq!(empty_off, 1);
                b.add_u32()
            } else {
                b.add_u32()
            };
            b.push_raw_type(name_off, BtfBuilder::make_info(BTF_KIND_TYPE_TAG, 0, false), u32_id);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "non-empty name");
        }

        // RESTRICT follows the same modifier rules as CONST/VOLATILE (non-PTR and void allowed).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let arr_id = b.add_array(u32_id, u32_id, 4);
        let r_int = b.add_modifier(BTF_KIND_RESTRICT, u32_id);
        let r_arr = b.add_modifier(BTF_KIND_RESTRICT, arr_id);
        let r_void = b.add_modifier(BTF_KIND_RESTRICT, 0);
        let btf = BtfTypes::parse(b.build()).expect("RESTRICT on non-PTR and void should validate");
        assert_eq!(btf.resolve_type_size(r_int), Ok(4));
        assert_eq!(btf.resolve_type_size(r_arr), Ok(16));
        assert_eq!(btf.resolve_type_size(r_void).unwrap_err().kind, BtfErrorKind::Invalid);

        // Void, out-of-range, and unsized types are rejected by resolve_type_size.
        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        let const_void = b.add_modifier(BTF_KIND_CONST, 0);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.resolve_type_size(0).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(999).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(fwd).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.resolve_type_size(const_void).unwrap_err().kind, BtfErrorKind::Invalid);
    }

    #[test]
    fn test_func_and_func_proto_validation() {
        // Invalid and EXTERN FUNC linkage.
        for linkage in [99, btf_func_linkage_BTF_FUNC_EXTERN] {
            let mut b = BtfBuilder::new();
            let fp = b.add_func_proto(0, &[]);
            b.add_func("f", linkage, fp);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid FUNC linkage");
        }

        // Standalone FUNC_PROTO allows unnamed parameters; FUNC requires named non-variadic params.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_func_proto(0, &[(None, u32_id)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let fp = b.add_func_proto(0, &[(None, u32_id)]);
        b.add_func("f", btf_func_linkage_BTF_FUNC_STATIC, fp);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "FUNC parameter requires a name");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let fp = b.add_func_proto(0, &[(Some("x"), u32_id), (None, 0)]);
        b.add_func("f1", btf_func_linkage_BTF_FUNC_STATIC, fp);
        b.add_func("f2", btf_func_linkage_BTF_FUNC_GLOBAL, fp);
        assert!(BtfTypes::parse(b.build()).is_ok());

        // Forward-referenced FUNC_PROTO with unnamed parameter is rejected.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32(); // 1
        b.add_func("f", btf_func_linkage_BTF_FUNC_STATIC, 3); // 2 -> 3
        b.add_func_proto(0, &[(Some("x"), u32_id), (None, u32_id)]); // 3
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "FUNC parameter requires a name");

        // FUNC with non-FUNC_PROTO target.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_func("f", btf_func_linkage_BTF_FUNC_STATIC, u32_id);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "FUNC must reference FUNC_PROTO");

        // Variadic param not last, or with a non-empty name.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_func_proto(0, &[(None, 0), (Some("x"), u32_id)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid variadic FUNC_PROTO param");

        let mut b = BtfBuilder::new();
        b.add_func_proto(0, &[(Some("dots"), 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid variadic FUNC_PROTO param");

        // Non-value return type and parameter type (including typedef-to-void param).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
        b.add_func_proto(var_id, &[]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "return type is not a value type");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
        b.add_func_proto(0, &[(Some("p"), var_id)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "parameter type is not a value type");

        let mut b = BtfBuilder::new();
        let void_td = b.add_typedef("v", 0);
        b.add_func_proto(0, &[(Some("p"), void_td)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "parameter type is not a value type");

        // Typedef-to-void return and incomplete FWD return/parameter by value are rejected;
        // pointer to FWD is allowed.
        let mut b = BtfBuilder::new();
        let void_td = b.add_typedef("v", 0);
        b.add_func_proto(void_td, &[]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "return type is not a value type");

        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        b.add_func_proto(fwd, &[]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "return type is not a value type");

        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        b.add_func_proto(0, &[(Some("p"), fwd)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "parameter type is not a value type");

        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        let fwd_ptr = b.add_ptr(fwd);
        b.add_func_proto(fwd_ptr, &[(Some("p"), fwd_ptr)]);
        assert!(BtfTypes::parse(b.build()).is_ok());
    }

    #[test]
    fn test_decl_tag_validation() {
        // DECL_TAG allows arbitrary non-empty UTF-8/whitespace strings and rejects empty strings.
        let mut b = BtfBuilder::new();
        let td = b.add_typedef("t", 0);
        b.add_decl_tag("tag_π", td, -1);
        b.add_decl_tag("a b\tc", td, -1);
        assert!(BtfTypes::parse(b.build()).is_ok());

        for name_off in [0u32, 1u32] {
            let mut b = BtfBuilder::new();
            let td = if name_off == 1 {
                let empty_off = b.add_str("");
                assert_eq!(empty_off, 1);
                b.add_typedef("t", 0)
            } else {
                b.add_typedef("t", 0)
            };
            b.push_raw_type(name_off, BtfBuilder::make_info(BTF_KIND_DECL_TAG, 0, false), td);
            b.types.extend_from_slice(btf_decl_tag { component_idx: -1 }.as_bytes());
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "non-empty name");
        }

        // component_idx < -1.
        let mut b = BtfBuilder::new();
        let td = b.add_typedef("t", 0);
        b.add_decl_tag("tag", td, -2);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid DECL_TAG component_idx");

        // Invalid target kind (INT).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_decl_tag("tag", u32_id, -1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "DECL_TAG targets invalid kind");

        // VAR and TYPEDEF require component_idx == -1.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
        b.add_decl_tag("tag", var_id, 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "component_idx=-1");

        let mut b = BtfBuilder::new();
        let td = b.add_typedef("t", 0);
        b.add_decl_tag("tag", td, 0);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "component_idx=-1");

        // STRUCT component_idx out of range.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let s = b.add_struct(Some("s"), 4, &[(Some("x"), u32_id, 0)]);
        b.add_decl_tag("tag", s, 1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "component_idx out of range");

        // FUNC component_idx out of range, and FUNC referencing out-of-range prototype.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let fp = b.add_func_proto(0, &[(Some("x"), u32_id)]);
        let f = b.add_func("f", btf_func_linkage_BTF_FUNC_STATIC, fp);
        b.add_decl_tag("tag", f, 1);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "component_idx out of range for FUNC");

        let mut b = BtfBuilder::new();
        b.add_decl_tag("tag", 2, 0); // 1 -> FUNC at 2
        b.add_func("f", btf_func_linkage_BTF_FUNC_STATIC, 99); // 2 -> invalid proto
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid prototype");
    }

    #[test]
    fn test_datasec_and_var_validation() {
        // Invalid/EXTERN VAR linkage and unsized VAR target.
        for linkage in [99, BTF_VAR_GLOBAL_EXTERN] {
            let mut b = BtfBuilder::new();
            let u32_id = b.add_u32();
            b.add_var("g", linkage, u32_id);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "invalid VAR linkage");
        }

        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        b.add_var("g", BTF_VAR_STATIC, fwd);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

        // DATASEC with size == 0 is rejected even when vlen == 0; non-zero empty is accepted.
        let mut b = BtfBuilder::new();
        b.add_datasec(".empty", 0, &[]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "non-zero size");

        let mut b = BtfBuilder::new();
        b.add_datasec(".empty", 4, &[]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        // vsi.size > var_size is allowed; vsi.size < var_size and vsi.size == 0 are rejected.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let v = b.add_var("v", BTF_VAR_STATIC, u32_id);
        b.add_datasec(".data", 8, &[(v, 0, 8)]);
        assert!(BtfTypes::parse(b.build()).is_ok());

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let v = b.add_var("v", BTF_VAR_STATIC, u32_id);
        b.add_datasec(".data", 8, &[(v, 0, 2)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "smaller than VAR type size");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let v = b.add_var("v", BTF_VAR_STATIC, u32_id);
        b.add_datasec(".data", 8, &[(v, 0, 0)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "DATASEC var size must be non-zero");

        // Overlapping entries, entry extending past section size, and non-VAR entry.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let v = b.add_var("v", BTF_VAR_STATIC, u32_id);
        b.add_datasec(".bss", 8, &[(v, 0, 4), (v, 2, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "overlap or are unsorted");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let v = b.add_var("v", BTF_VAR_STATIC, u32_id);
        b.add_datasec(".bss", 4, &[(v, 2, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "extends past section size");

        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        b.add_datasec(".bss", 4, &[(u32_id, 0, 4)]);
        assert_parse_err(b.build(), BtfErrorKind::Invalid, "DATASEC entry must reference VAR");

        // `resolve_type_size` resolves VAR (including through modifiers/typedefs and forward refs)
        // to its underlying value type's size and DATASEC to its section size.
        let mut b = BtfBuilder::new();
        let fwd_var = b.add_var("fwd_v", BTF_VAR_STATIC, 4); // 1 -> const_td at 4
        let u32_id = b.add_u32(); // 2
        let td_id = b.add_typedef("my_u32", u32_id); // 3
        let const_td = b.add_modifier(BTF_KIND_CONST, td_id); // 4
        let arr_id = b.add_array(const_td, u32_id, 4); // 5
        let arr_var = b.add_var("arr_v", BTF_VAR_GLOBAL_ALLOCATED, arr_id); // 6
        let empty_struct = b.add_struct(Some("empty"), 0, &[]); // 7
        let empty_var = b.add_var("empty_v", BTF_VAR_STATIC, empty_struct); // 8
        let ds_id = b.add_datasec(".rodata", 24, &[(fwd_var, 0, 4), (arr_var, 4, 16)]);
        let empty_ds_id = b.add_datasec(".bss", 12, &[]);
        let btf = BtfTypes::parse(b.build()).expect("VAR and DATASEC size test should validate");
        assert_eq!(btf.resolve_type_size(fwd_var), Ok(4));
        assert_eq!(btf.resolve_type_size(arr_var), Ok(16));
        assert_eq!(btf.resolve_type_size(empty_var), Ok(0));
        assert_eq!(btf.resolve_type_size(ds_id), Ok(24));
        assert_eq!(btf.resolve_type_size(empty_ds_id), Ok(12));

        // VAR and DATASEC remain rejected as embedded value types or function-prototype types.
        for use_datasec in [false, true] {
            let make_non_value = |b: &mut BtfBuilder| -> (u32, u32) {
                let u32_id = b.add_u32();
                let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
                let id =
                    if use_datasec { b.add_datasec(".data", 4, &[(var_id, 0, 4)]) } else { var_id };
                (u32_id, id)
            };

            let mut b = BtfBuilder::new();
            let (_, non_val) = make_non_value(&mut b);
            b.add_struct(Some("s"), 4, &[(Some("f"), non_val, 0)]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

            let mut b = BtfBuilder::new();
            let (_, non_val) = make_non_value(&mut b);
            b.add_union(Some("u"), 4, &[(Some("f"), non_val, 0)]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

            let mut b = BtfBuilder::new();
            let (u32_id, non_val) = make_non_value(&mut b);
            b.add_array(non_val, u32_id, 1);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "no concrete size");

            let mut b = BtfBuilder::new();
            let (_, non_val) = make_non_value(&mut b);
            b.add_var("outer", BTF_VAR_STATIC, non_val);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "VAR target has no concrete size");

            let mut b = BtfBuilder::new();
            let (_, non_val) = make_non_value(&mut b);
            b.add_func_proto(non_val, &[]);
            assert_parse_err(b.build(), BtfErrorKind::Invalid, "return type is not a value type");

            let mut b = BtfBuilder::new();
            let (_, non_val) = make_non_value(&mut b);
            b.add_func_proto(0, &[(Some("p"), non_val)]);
            assert_parse_err(
                b.build(),
                BtfErrorKind::Invalid,
                "parameter type is not a value type",
            );
        }
    }

    #[test]
    fn test_find_spin_lock_offset_structs() {
        // No spin lock (int and plain struct).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let plain = b.add_struct(Some("plain"), 8, &[(Some("a"), u32_id, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(u32_id), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(plain), Ok(None));

        // Valid spin lock at offset 0 and offset 4 (unwrapping outer modifiers/typedefs).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let lock_id = b.add_spin_lock();
        let lock_td = b.add_typedef("my_lock_t", lock_id);
        let lock_const = b.add_modifier(BTF_KIND_CONST, lock_id);
        let at0 =
            b.add_struct(Some("at0"), 8, &[(Some("lock"), lock_id, 0), (Some("cnt"), u32_id, 32)]);
        let at4 =
            b.add_struct(Some("at4"), 8, &[(Some("cnt"), u32_id, 0), (Some("lock"), lock_id, 32)]);
        let at4_const = b.add_modifier(BTF_KIND_CONST, at4);
        // Field-level typedefs and modifiers on `struct bpf_spin_lock` are ignored on Linux 6.6.
        let with_td_lock =
            b.add_struct(Some("td_lock"), 8, &[(Some("cnt"), u32_id, 0), (Some("l"), lock_td, 32)]);
        let with_const_lock = b.add_struct(
            Some("const_lock"),
            8,
            &[(Some("cnt"), u32_id, 0), (Some("l"), lock_const, 32)],
        );
        // `kflag = true` outer struct with a bitfield sibling alongside a valid `bpf_spin_lock`.
        let kflag_outer = b.add_struct_kflag(
            Some("kflag_outer"),
            8,
            &[(Some("flags"), u32_id, (16 << 24) | 0), (Some("lock"), lock_id, 32)],
        );
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(at0), Ok(Some(0)));
        assert_eq!(btf.find_spin_lock_offset(at4_const), Ok(Some(4)));
        assert_eq!(btf.find_spin_lock_offset(with_td_lock), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(with_const_lock), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(kflag_outer), Ok(Some(4)));

        // Misaligned spin lock (offset 2 bytes = 16 bits) is ignored on Linux 6.6.
        let mut b = BtfBuilder::new();
        let u16_id = b.add_int("u16", 2, 0, 0, 16);
        let lock_id = b.add_spin_lock();
        let mis =
            b.add_struct(Some("mis"), 8, &[(Some("pad"), u16_id, 0), (Some("lock"), lock_id, 16)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(mis), Ok(None));

        // 4-byte non-`STRUCT` types named `bpf_spin_lock` (`UNION`, `ENUM`) are ignored.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let union_lock = b.add_union(Some("bpf_spin_lock"), 4, &[(Some("val"), u32_id, 0)]);
        let enum_lock = b.add_enum(Some("bpf_spin_lock"), 4, false, &[("UNLOCKED", 0)]);
        let wrap_union_lock =
            b.add_struct(Some("wrap_union_lock"), 4, &[(Some("l"), union_lock, 0)]);
        let wrap_enum_lock = b.add_struct(Some("wrap_enum_lock"), 4, &[(Some("l"), enum_lock, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(wrap_union_lock), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(wrap_enum_lock), Ok(None));

        // A `struct bpf_spin_lock` whose size is not 4 bytes is ignored as non-matching; a 4-byte
        // `struct bpf_spin_lock` matches regardless of its member layout (matching Linux 6.6).
        let mut b = BtfBuilder::new();
        let u64_id = b.add_int("u64", 8, 0, 0, 64);
        let bad_sz_lock = b.add_struct(Some("bpf_spin_lock"), 8, &[(Some("val"), u64_id, 0)]);
        let wrap_sz = b.add_struct(Some("wrap_sz"), 8, &[(Some("l"), bad_sz_lock, 0)]);
        let zero_sz_lock = b.add_struct(Some("bpf_spin_lock"), 0, &[]);
        let wrap_zero_sz = b.add_struct(Some("wrap_zero_sz"), 4, &[(Some("l"), zero_sz_lock, 0)]);
        let u16_id = b.add_int("u16", 2, 0, 0, 16);
        let two_field_lock = b.add_struct(
            Some("bpf_spin_lock"),
            4,
            &[(Some("a"), u16_id, 0), (Some("b"), u16_id, 16)],
        );
        let wrap_two_field =
            b.add_struct(Some("wrap_two_field"), 4, &[(Some("l"), two_field_lock, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(wrap_sz), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(wrap_zero_sz), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(wrap_two_field), Ok(Some(0)));

        // Nested struct, union, and array containing bpf_spin_lock are ignored (Linux 6.6 scans
        // top-level fields only).
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let lock_id = b.add_spin_lock();
        let inner = b.add_struct(Some("inner"), 4, &[(Some("l"), lock_id, 0)]);
        let outer = b.add_struct(Some("outer"), 8, &[(Some("i"), inner, 0)]);
        let u = b.add_union(Some("u"), 4, &[(Some("l"), lock_id, 0), (Some("x"), u32_id, 0)]);
        let wrap_u = b.add_struct(Some("wrap_u"), 4, &[(Some("u"), u, 0)]);
        let arr = b.add_array(lock_id, u32_id, 1);
        let wrap_arr = b.add_struct(Some("wrap_arr"), 4, &[(Some("a"), arr, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(outer), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(u), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(wrap_u), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(arr), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(wrap_arr), Ok(None));

        // `struct bpf_spin_lock` itself has no nested `bpf_spin_lock` member.
        assert_eq!(btf.find_spin_lock_offset(lock_id), Ok(None));

        // Void, out-of-range, and unsized types are rejected.
        assert_eq!(btf.find_spin_lock_offset(0).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.find_spin_lock_offset(999).unwrap_err().kind, BtfErrorKind::Invalid);

        let mut b = BtfBuilder::new();
        let fwd = b.add_fwd("opaque");
        let const_void = b.add_modifier(BTF_KIND_CONST, 0);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(fwd).unwrap_err().kind, BtfErrorKind::Invalid);
        assert_eq!(btf.find_spin_lock_offset(const_void).unwrap_err().kind, BtfErrorKind::Invalid);

        // Bitfield member referencing `struct bpf_spin_lock` is rejected during BTF parsing.
        let mut b = BtfBuilder::new();
        let lock_id = b.add_spin_lock();
        b.add_struct_kflag(Some("bf_wrap"), 4, &[(Some("l"), lock_id, 32 << 24)]);
        assert!(BtfTypes::parse(b.build()).is_err());

        // 4-byte `struct bpf_spin_lock` whose internal field is a bitfield or partial-width INT
        // still matches by kind, name, and size on Linux 6.6.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let bf_lock =
            b.add_struct_kflag(Some("bpf_spin_lock"), 4, &[(Some("val"), u32_id, 32 << 24)]);
        let wrap_bf = b.add_struct(Some("wrap_bf"), 4, &[(Some("l"), bf_lock, 0)]);
        let narrow_int = b.add_int("u32_16", 4, 0, 0, 16);
        let narrow_lock = b.add_struct(Some("bpf_spin_lock"), 4, &[(Some("val"), narrow_int, 0)]);
        let wrap_narrow = b.add_struct(Some("wrap_narrow"), 4, &[(Some("l"), narrow_lock, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();
        assert_eq!(btf.find_spin_lock_offset(wrap_bf), Ok(Some(0)));
        assert_eq!(btf.find_spin_lock_offset(wrap_narrow), Ok(Some(0)));
    }

    #[test]
    fn test_find_spin_lock_offset_datasec() {
        // `VAR` unwraps to its underlying type; `DATASEC` scans top-level `VAR` entries.
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let lock_id = b.add_spin_lock();
        let with_lock = b.add_struct(
            Some("with_lock"),
            8,
            &[(Some("cnt"), u32_id, 0), (Some("lock"), lock_id, 32)],
        );
        let const_with_lock = b.add_modifier(BTF_KIND_CONST, with_lock);
        let empty_s = b.add_struct(Some("empty_s"), 0, &[]);
        let lock_td = b.add_typedef("lock_td", lock_id);
        let lock_const = b.add_modifier(BTF_KIND_CONST, lock_id);
        let var_u32 = b.add_var("v_u32", BTF_VAR_STATIC, u32_id);
        let var_lock = b.add_var("v_lock", BTF_VAR_STATIC, lock_id);
        let var_lock_td = b.add_var("v_lock_td", BTF_VAR_STATIC, lock_td);
        let var_lock_const = b.add_var("v_lock_const", BTF_VAR_STATIC, lock_const);
        let var_with_lock = b.add_var("v_wrap", BTF_VAR_STATIC, const_with_lock);
        let var_empty = b.add_var("v_empty", BTF_VAR_STATIC, empty_s);
        let ds_empty = b.add_datasec(".empty", 4, &[]);
        let ds_plain = b.add_datasec(".rodata", 8, &[(var_u32, 0, 4)]);
        let ds_lock = b.add_datasec(".bss.a", 8, &[(var_u32, 0, 4), (var_lock, 4, 4)]);
        let ds_unaligned = b.add_datasec(".bss.bad", 8, &[(var_lock, 2, 4)]);
        let ds_oversize = b.add_datasec(".bss.big", 8, &[(var_lock, 0, 8)]);
        let ds_td = b.add_datasec(".bss.td", 8, &[(var_lock_td, 0, 4)]);
        let ds_const = b.add_datasec(".bss.const", 8, &[(var_lock_const, 0, 4)]);
        let ds_nested = b.add_datasec(".bss.nest", 8, &[(var_with_lock, 0, 8)]);
        let btf = BtfTypes::parse(b.build()).expect("parse VAR/DATASEC spin-lock BTF");
        assert_eq!(btf.find_spin_lock_offset(var_u32), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(var_empty), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(var_with_lock), Ok(Some(4)));
        assert_eq!(btf.find_spin_lock_offset(ds_empty), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_plain), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_lock), Ok(Some(4)));
        assert_eq!(btf.find_spin_lock_offset(ds_unaligned), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_oversize), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_td), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_const), Ok(None));
        assert_eq!(btf.find_spin_lock_offset(ds_nested), Ok(None));
    }

    #[test]
    fn test_find_spin_lock_offset_duplicates() {
        // Linux 6.6 `seen_mask` parity: a second top-level type named `"bpf_spin_lock"` returns
        // `TooBig` even if the first was misaligned, oversized in `DATASEC`, wrong-sized,
        // non-`STRUCT`, or a bitfield integer; unnamed modifiers / differently-named typedefs do
        // not consume `seen`.
        let mut b = BtfBuilder::new();
        let u16_id = b.add_int("u16", 2, 0, 0, 16);
        let u32_id = b.add_u32();
        let u64_id = b.add_int("u64", 8, 0, 0, 64);
        let lock_id = b.add_spin_lock();
        let wide_lock = b.add_struct(Some("bpf_spin_lock"), 8, &[(Some("v"), u64_id, 0)]);
        let union_lock = b.add_union(Some("bpf_spin_lock"), 4, &[(Some("v"), u32_id, 0)]);
        let int_lock = b.add_int("bpf_spin_lock", 4, 0, 0, 32);
        let named_td_lock = b.add_typedef("bpf_spin_lock", lock_id);
        let other_td_lock = b.add_typedef("my_lock_t", lock_id);
        let const_lock = b.add_modifier(BTF_KIND_CONST, lock_id);

        let dup =
            b.add_struct(Some("dup"), 8, &[(Some("l1"), lock_id, 0), (Some("l2"), lock_id, 32)]);
        let mis_then_valid = b.add_struct(
            Some("mis_then_valid"),
            12,
            &[(Some("p"), u16_id, 0), (Some("l1"), lock_id, 16), (Some("l2"), lock_id, 64)],
        );
        let wide_then_valid = b.add_struct(
            Some("wide_then_valid"),
            12,
            &[(Some("w"), wide_lock, 0), (Some("l"), lock_id, 64)],
        );
        let union_then_valid = b.add_struct(
            Some("union_then_valid"),
            8,
            &[(Some("u"), union_lock, 0), (Some("l"), lock_id, 32)],
        );
        let td_then_valid = b.add_struct(
            Some("td_then_valid"),
            8,
            &[(Some("t"), named_td_lock, 0), (Some("l"), lock_id, 32)],
        );
        let bf_int_only =
            b.add_struct_kflag(Some("bf_int_only"), 4, &[(Some("f"), int_lock, (1 << 24) | 1)]);
        let bf_int_then_valid = b.add_struct_kflag(
            Some("bf_int_then_valid"),
            8,
            &[(Some("f"), int_lock, (1 << 24) | 1), (Some("l"), lock_id, 32)],
        );
        let other_td_then_valid = b.add_struct(
            Some("other_td_then_valid"),
            8,
            &[(Some("t"), other_td_lock, 0), (Some("l"), lock_id, 32)],
        );
        let const_then_valid = b.add_struct(
            Some("const_then_valid"),
            8,
            &[(Some("c"), const_lock, 0), (Some("l"), lock_id, 32)],
        );

        let var_lock = b.add_var("v_lock", BTF_VAR_STATIC, lock_id);
        let var_union_lock = b.add_var("v_union", BTF_VAR_STATIC, union_lock);
        let ds_dup = b.add_datasec(".bss.dup", 8, &[(var_lock, 0, 4), (var_lock, 4, 4)]);
        let ds_mis_then_valid =
            b.add_datasec(".bss.mis2", 12, &[(var_lock, 2, 4), (var_lock, 8, 4)]);
        let ds_oversize_then_valid =
            b.add_datasec(".bss.big2", 12, &[(var_lock, 0, 8), (var_lock, 8, 4)]);
        let ds_union_then_valid =
            b.add_datasec(".bss.u2", 8, &[(var_union_lock, 0, 4), (var_lock, 4, 4)]);

        let btf = BtfTypes::parse(b.build()).expect("parse seen_mask BTF");
        assert_eq!(btf.find_spin_lock_offset(dup).unwrap_err().kind, BtfErrorKind::TooBig);
        assert_eq!(
            btf.find_spin_lock_offset(mis_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(
            btf.find_spin_lock_offset(wide_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(
            btf.find_spin_lock_offset(union_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(
            btf.find_spin_lock_offset(td_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(btf.find_spin_lock_offset(bf_int_only), Ok(None));
        assert_eq!(
            btf.find_spin_lock_offset(bf_int_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(btf.find_spin_lock_offset(other_td_then_valid), Ok(Some(4)));
        assert_eq!(btf.find_spin_lock_offset(const_then_valid), Ok(Some(4)));
        assert_eq!(btf.find_spin_lock_offset(ds_dup).unwrap_err().kind, BtfErrorKind::TooBig);
        assert_eq!(
            btf.find_spin_lock_offset(ds_mis_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(
            btf.find_spin_lock_offset(ds_oversize_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
        assert_eq!(
            btf.find_spin_lock_offset(ds_union_then_valid).unwrap_err().kind,
            BtfErrorKind::TooBig
        );
    }

    #[test]
    fn test_is_int32() {
        let mut b = BtfBuilder::new();
        let i32_id = b.add_int("int", 4, BTF_INT_SIGNED, 0, 32);
        let u32_id = b.add_u32();
        let u64_id = b.add_int("u64", 8, 0, 0, 64);
        let u64_bits32_id = b.add_int("u64_32", 8, 0, 0, 32);
        let narrow_id = b.add_int("u32_16", 4, 0, 0, 16);
        let td_i32 = b.add_typedef("fd_t", i32_id);
        let const_u32 = b.add_modifier(BTF_KIND_CONST, u32_id);
        let var_u32 = b.add_var("v_u32", BTF_VAR_STATIC, u32_id);
        let var_const_u32 = b.add_var("v_const_u32", BTF_VAR_STATIC, const_u32);
        let var_u64 = b.add_var("v_u64", BTF_VAR_STATIC, u64_id);
        let ds_u32 = b.add_datasec(".bss", 4, &[(var_u32, 0, 4)]);
        let wrap = b.add_struct(Some("wrap"), 4, &[(Some("v"), i32_id, 0)]);
        let btf = BtfTypes::parse(b.build()).unwrap();

        assert!(btf.is_int32(i32_id));
        assert!(btf.is_int32(u32_id));
        assert!(btf.is_int32(td_i32));
        assert!(btf.is_int32(const_u32));
        assert!(btf.is_int32(var_u32));
        assert!(btf.is_int32(var_const_u32));
        assert!(!btf.is_int32(u64_id));
        assert!(!btf.is_int32(u64_bits32_id));
        assert!(!btf.is_int32(narrow_id));
        assert!(!btf.is_int32(var_u64));
        assert!(!btf.is_int32(ds_u32));
        assert!(!btf.is_int32(wrap));
        assert!(!btf.is_int32(0));
        assert!(!btf.is_int32(999));
    }

    #[test]
    fn test_is_datasec() {
        let mut b = BtfBuilder::new();
        let u32_id = b.add_u32();
        let var_id = b.add_var("g", BTF_VAR_STATIC, u32_id);
        let ds_id = b.add_datasec(".bss", 4, &[(var_id, 0, 4)]);
        let btf = BtfTypes::parse(b.build()).unwrap();

        assert!(btf.is_datasec(ds_id));
        assert!(!btf.is_datasec(var_id));
        assert!(!btf.is_datasec(u32_id));
        assert!(!btf.is_datasec(0));
        assert!(!btf.is_datasec(999));
    }
}
