// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Layer-0 `#![no_std]` Zircon ABI types crate (`//sdk/vx/vx_types`).
//!
//! Re-exports all declarations generated from `//zircon/vdso:zx`
//! (`vx_types_gen`) and layers on the small set of C-header ABI constants and
//! compatibility structs (`ZxPortPacket`, `zx_channel_call_args_t`) not yet
//! represented directly in the Zircon FIDL IR.
//!
//! Page size is intentionally NOT hard-coded here; query the runtime kernel page
//! size via `vx_zx::system_get_page_size()` (`zx_system_get_page_size`).
#![no_std]

pub use vx_types_gen::*;

// ============================================================================
// Fundamental ABI sentinels (`zircon/types.h`)
// ============================================================================

/// Sentinel invalid Zircon handle value (`ZX_HANDLE_INVALID`).
pub const ZX_HANDLE_INVALID: ZxHandle = 0;

/// Infinite deadline sentinel (`ZX_TIME_INFINITE`).
pub const ZX_TIME_INFINITE: ZxTime = i64::MAX;

/// Empty handle-rights bitmask (`ZX_RIGHT_NONE`, `<zircon/rights.h>`).
pub const ZX_RIGHT_NONE: ZxRights = 0;

// ============================================================================
// Object signals (`zircon/types.h`)
// ============================================================================

pub const ZX_SIGNAL_NONE: ZxSignals = 0;
pub const ZX_CHANNEL_READABLE: ZxSignals = 1 << 0;
pub const ZX_CHANNEL_WRITABLE: ZxSignals = 1 << 1;
pub const ZX_CHANNEL_PEER_CLOSED: ZxSignals = 1 << 2;
pub const ZX_EVENTPAIR_PEER_CLOSED: ZxSignals = 1 << 2;
pub const ZX_EVENTPAIR_SIGNALED: ZxSignals = 1 << 3;
pub const ZX_EVENT_SIGNALED: ZxSignals = 1 << 3;
pub const ZX_SIGNAL_HANDLE_CLOSED: ZxSignals = 1 << 23;
pub const ZX_USER_SIGNAL_0: ZxSignals = 1 << 24;
pub const ZX_USER_SIGNAL_1: ZxSignals = 1 << 25;
pub const ZX_USER_SIGNAL_2: ZxSignals = 1 << 26;
pub const ZX_USER_SIGNAL_3: ZxSignals = 1 << 27;
pub const ZX_USER_SIGNAL_4: ZxSignals = 1 << 28;
pub const ZX_USER_SIGNAL_5: ZxSignals = 1 << 29;
pub const ZX_USER_SIGNAL_6: ZxSignals = 1 << 30;
pub const ZX_USER_SIGNAL_7: ZxSignals = 1 << 31;
pub const ZX_USER_SIGNAL_ALL: ZxSignals = 0xff00_0000;

// ============================================================================
// Port & async wait constants (`zircon/syscalls/port.h`)
// ============================================================================

pub const ZX_WAIT_ASYNC_ONCE: u32 = 0;
pub const ZX_WAIT_ASYNC_TIMESTAMP: u32 = 1;
pub const ZX_WAIT_ASYNC_EDGE: u32 = 2;
pub const ZX_WAIT_ASYNC_BOOT_TIMESTAMP: u32 = 4;

pub const ZX_PORT_BIND_TO_INTERRUPT: u32 = 1 << 0;

pub const ZX_PKT_TYPE_USER: u32 = 0;
pub const ZX_PKT_TYPE_SIGNAL_ONE: u32 = 1;
pub const ZX_PKT_TYPE_GUEST_BELL: u32 = 3;
pub const ZX_PKT_TYPE_GUEST_MEM: u32 = 4;
pub const ZX_PKT_TYPE_GUEST_IO: u32 = 5;
pub const ZX_PKT_TYPE_GUEST_VCPU: u32 = 6;
pub const ZX_PKT_TYPE_INTERRUPT: u32 = 7;
pub const ZX_PKT_TYPE_PAGE_REQUEST: u32 = 9;

// ============================================================================
// Handle disposition operations (`zircon/types.h`)
// ============================================================================

pub const ZX_HANDLE_OP_MOVE: zx_handle_op_t = 0;
pub const ZX_HANDLE_OP_DUPLICATE: zx_handle_op_t = 1;

// ============================================================================
// VMAR mapping & allocation options (`zircon/types.h`)
// ============================================================================

pub const ZX_VM_PERM_READ: zx_vm_option_t = 1 << 0;
pub const ZX_VM_PERM_WRITE: zx_vm_option_t = 1 << 1;
pub const ZX_VM_PERM_EXECUTE: zx_vm_option_t = 1 << 2;
pub const ZX_VM_COMPACT: zx_vm_option_t = 1 << 3;
pub const ZX_VM_SPECIFIC: zx_vm_option_t = 1 << 4;
pub const ZX_VM_SPECIFIC_OVERWRITE: zx_vm_option_t = 1 << 5;
pub const ZX_VM_CAN_MAP_SPECIFIC: zx_vm_option_t = 1 << 6;
pub const ZX_VM_CAN_MAP_READ: zx_vm_option_t = 1 << 7;
pub const ZX_VM_CAN_MAP_WRITE: zx_vm_option_t = 1 << 8;
pub const ZX_VM_CAN_MAP_EXECUTE: zx_vm_option_t = 1 << 9;
pub const ZX_VM_MAP_RANGE: zx_vm_option_t = 1 << 10;
pub const ZX_VM_REQUIRE_NON_RESIZABLE: zx_vm_option_t = 1 << 11;
pub const ZX_VM_ALLOW_FAULTS: zx_vm_option_t = 1 << 12;
pub const ZX_VM_OFFSET_IS_UPPER_LIMIT: zx_vm_option_t = 1 << 13;
pub const ZX_VM_PERM_READ_IF_XOM_UNSUPPORTED: zx_vm_option_t = 1 << 14;
pub const ZX_VM_FAULT_BEYOND_STREAM_SIZE: zx_vm_option_t = 1 << 15;

pub const ZX_VM_ALIGN_BASE: u32 = 24;
pub const ZX_VM_ALIGN_1KB: zx_vm_option_t = 10 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_2KB: zx_vm_option_t = 11 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_4KB: zx_vm_option_t = 12 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_8KB: zx_vm_option_t = 13 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_16KB: zx_vm_option_t = 14 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_32KB: zx_vm_option_t = 15 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_64KB: zx_vm_option_t = 16 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_128KB: zx_vm_option_t = 17 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_256KB: zx_vm_option_t = 18 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_512KB: zx_vm_option_t = 19 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_1MB: zx_vm_option_t = 20 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_2MB: zx_vm_option_t = 21 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_4MB: zx_vm_option_t = 22 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_8MB: zx_vm_option_t = 23 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_16MB: zx_vm_option_t = 24 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_32MB: zx_vm_option_t = 25 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_64MB: zx_vm_option_t = 26 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_128MB: zx_vm_option_t = 27 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_256MB: zx_vm_option_t = 28 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_512MB: zx_vm_option_t = 29 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_1GB: zx_vm_option_t = 30 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_2GB: zx_vm_option_t = 31 << ZX_VM_ALIGN_BASE;
pub const ZX_VM_ALIGN_4GB: zx_vm_option_t = 32 << ZX_VM_ALIGN_BASE;

/// Encode a power-of-2 alignment exponent (`10..=32`, or `0` for default) into
/// `zx_vm_option_t` bits `[31:24]`.
#[inline(always)]
pub const fn zx_vm_align(pow2: u32) -> zx_vm_option_t {
    (pow2 & 0xff) << ZX_VM_ALIGN_BASE
}

// ============================================================================
// Process & VMO child creation options (`zircon/types.h`)
// ============================================================================

pub const ZX_PROCESS_SHARED: u32 = 1 << 0;

pub const ZX_VMO_CHILD_SNAPSHOT: u32 = 1 << 0;
pub const ZX_VMO_CHILD_RESIZABLE: u32 = 1 << 2;
pub const ZX_VMO_CHILD_SLICE: u32 = 1 << 3;
pub const ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE: u32 = 1 << 4;
pub const ZX_VMO_CHILD_NO_WRITE: u32 = 1 << 5;
pub const ZX_VMO_CHILD_REFERENCE: u32 = 1 << 6;
pub const ZX_VMO_CHILD_SNAPSHOT_MODIFIED: u32 = 1 << 7;

// ============================================================================
// Object property identifiers (`zircon/syscalls/object.h`)
// ============================================================================

pub const ZX_PROP_NAME: u32 = 3;
pub const ZX_PROP_PROCESS_DEBUG_ADDR: u32 = 5;
pub const ZX_PROP_PROCESS_VDSO_BASE_ADDRESS: u32 = 6;
pub const ZX_PROP_PROCESS_BREAK_ON_LOAD: u32 = 7;
pub const ZX_PROP_JOB_KILL_ON_OOM: u32 = 15;
pub const ZX_PROP_VMO_CONTENT_SIZE: u32 = 17;
pub const ZX_PROP_STREAM_MODE_APPEND: u32 = 19;

// ============================================================================
// Resource kinds, flags & system bases (`zircon/syscalls/resource.h`)
// ============================================================================

#[allow(non_camel_case_types)]
pub type zx_rsrc_kind_t = u32;
#[allow(non_camel_case_types)]
pub type zx_rsrc_flags_t = u32;
#[allow(non_camel_case_types)]
pub type zx_rsrc_system_base_t = u64;

pub const ZX_RSRC_KIND_MMIO: zx_rsrc_kind_t = 0;
pub const ZX_RSRC_KIND_IRQ: zx_rsrc_kind_t = 1;
pub const ZX_RSRC_KIND_IOPORT: zx_rsrc_kind_t = 2;
pub const ZX_RSRC_KIND_SMC: zx_rsrc_kind_t = 4;
pub const ZX_RSRC_KIND_SYSTEM: zx_rsrc_kind_t = 5;
pub const ZX_RSRC_KIND_COUNT: zx_rsrc_kind_t = 6;

pub const ZX_RSRC_FLAG_EXCLUSIVE: zx_rsrc_flags_t = 0x0001_0000;
pub const ZX_RSRC_FLAGS_MASK: zx_rsrc_flags_t = ZX_RSRC_FLAG_EXCLUSIVE;

pub const ZX_RSRC_SYSTEM_HYPERVISOR_BASE: zx_rsrc_system_base_t = 0;
pub const ZX_RSRC_SYSTEM_VMEX_BASE: zx_rsrc_system_base_t = 1;
pub const ZX_RSRC_SYSTEM_DEBUG_BASE: zx_rsrc_system_base_t = 2;
pub const ZX_RSRC_SYSTEM_INFO_BASE: zx_rsrc_system_base_t = 3;
pub const ZX_RSRC_SYSTEM_CPU_BASE: zx_rsrc_system_base_t = 4;
pub const ZX_RSRC_SYSTEM_POWER_BASE: zx_rsrc_system_base_t = 5;
pub const ZX_RSRC_SYSTEM_ENERGY_INFO_BASE: zx_rsrc_system_base_t = 7;
pub const ZX_RSRC_SYSTEM_IOMMU_BASE: zx_rsrc_system_base_t = 8;
pub const ZX_RSRC_SYSTEM_PROFILE_BASE: zx_rsrc_system_base_t = 10;
pub const ZX_RSRC_SYSTEM_MSI_BASE: zx_rsrc_system_base_t = 11;
pub const ZX_RSRC_SYSTEM_DEBUGLOG_BASE: zx_rsrc_system_base_t = 12;
pub const ZX_RSRC_SYSTEM_STALL_BASE: zx_rsrc_system_base_t = 13;
pub const ZX_RSRC_SYSTEM_TRACING_BASE: zx_rsrc_system_base_t = 14;
pub const ZX_RSRC_SYSTEM_SAMPLING_BASE: zx_rsrc_system_base_t = 15;
pub const ZX_RSRC_SYSTEM_COUNT: zx_rsrc_system_base_t = 16;

// ============================================================================
// Default object rights (`zircon/rights.h`)
// ============================================================================

pub const ZX_DEFAULT_RESOURCE_RIGHTS: zx_rights_t =
    (ZX_RIGHTS_BASIC & !ZX_RIGHT_WAIT) | ZX_RIGHT_WRITE | ZX_RIGHT_GET_PROPERTY;

pub const ZX_DEFAULT_EVENTPAIR_RIGHTS: zx_rights_t = ZX_RIGHT_DUPLICATE
    | ZX_RIGHT_TRANSFER
    | ZX_RIGHT_WAIT
    | ZX_RIGHT_INSPECT
    | ZX_RIGHT_SIGNAL
    | ZX_RIGHT_SIGNAL_PEER;

pub const ZX_DEFAULT_PORT_RIGHTS: zx_rights_t =
    ZX_RIGHT_DUPLICATE | ZX_RIGHT_TRANSFER | ZX_RIGHT_READ | ZX_RIGHT_WRITE | ZX_RIGHT_INSPECT;

pub const ZX_DEFAULT_VMO_RIGHTS: zx_rights_t = ZX_RIGHT_DUPLICATE
    | ZX_RIGHT_TRANSFER
    | ZX_RIGHT_READ
    | ZX_RIGHT_WRITE
    | ZX_RIGHT_MAP
    | ZX_RIGHT_GET_PROPERTY
    | ZX_RIGHT_SET_PROPERTY
    | ZX_RIGHT_INSPECT
    | ZX_RIGHT_SIGNAL
    | ZX_RIGHT_WAIT;

pub const ZX_DEFAULT_VMAR_RIGHTS: zx_rights_t =
    (ZX_RIGHTS_BASIC & !ZX_RIGHT_WAIT) | ZX_RIGHT_OP_CHILDREN;

const _: () = assert!(ZX_DEFAULT_VMAR_RIGHTS == 0x0020_8003);

pub const ZX_DEFAULT_SYSTEM_EVENT_LOW_MEMORY_RIGHTS: zx_rights_t =
    ZX_RIGHT_WAIT | ZX_RIGHT_DUPLICATE | ZX_RIGHT_TRANSFER;

pub const ZX_DEFAULT_STREAM_RIGHTS: zx_rights_t =
    ZX_RIGHTS_BASIC | ZX_RIGHTS_PROPERTY | ZX_RIGHT_SIGNAL;

pub const ZX_DEFAULT_PROFILE_RIGHTS: zx_rights_t =
    (ZX_RIGHTS_BASIC & !ZX_RIGHT_WAIT) | ZX_RIGHT_APPLY_PROFILE;

pub const ZX_DEFAULT_IOB_RIGHTS: zx_rights_t = ZX_RIGHTS_BASIC
    | ZX_RIGHT_WAIT
    | ZX_RIGHTS_IO
    | ZX_RIGHTS_PROPERTY
    | ZX_RIGHT_MAP
    | ZX_RIGHT_SIGNAL
    | ZX_RIGHT_SIGNAL_PEER;

// ============================================================================
// Stream, System Event & Profile constants (`zircon/types.h`, `syscalls/profile.h`)
// ============================================================================

pub const ZX_STREAM_MODE_READ: u32 = 1 << 0;
pub const ZX_STREAM_MODE_WRITE: u32 = 1 << 1;
pub const ZX_STREAM_MODE_APPEND: u32 = 1 << 2;
pub const ZX_STREAM_CREATE_MASK: u32 =
    ZX_STREAM_MODE_READ | ZX_STREAM_MODE_WRITE | ZX_STREAM_MODE_APPEND;
pub const ZX_STREAM_APPEND: u32 = 1 << 0;

#[allow(non_camel_case_types)]
pub type zx_system_event_type_t = u32;
pub const ZX_SYSTEM_EVENT_OUT_OF_MEMORY: zx_system_event_type_t = 1;
pub const ZX_SYSTEM_EVENT_MEMORY_PRESSURE_CRITICAL: zx_system_event_type_t = 2;
pub const ZX_SYSTEM_EVENT_MEMORY_PRESSURE_WARNING: zx_system_event_type_t = 3;
pub const ZX_SYSTEM_EVENT_MEMORY_PRESSURE_NORMAL: zx_system_event_type_t = 4;
pub const ZX_SYSTEM_EVENT_IMMINENT_OUT_OF_MEMORY: zx_system_event_type_t = 5;

pub const ZX_PROFILE_INFO_FLAG_PRIORITY: u32 = 1 << 0;
pub const ZX_PROFILE_INFO_FLAG_CPU_MASK: u32 = 1 << 1;
pub const ZX_PROFILE_INFO_FLAG_DEADLINE: u32 = 1 << 2;
pub const ZX_PROFILE_INFO_FLAG_NO_INHERIT: u32 = 1 << 3;
pub const ZX_PROFILE_INFO_FLAG_MEMORY_PRIORITY: u32 = 1 << 4;
pub const ZX_PROFILE_INFO_FLAG_CRITICAL: u32 = 1 << 5;

pub const ZX_CPU_SET_MAX_CPUS: usize = 512;
pub const ZX_CPU_SET_BITS_PER_WORD: usize = 64;

// ============================================================================
// C-header compatibility structs (`zircon/syscalls/port.h`, `zircon/types.h`)
// ============================================================================

/// 32-byte `zx_packet_user_t` payload (`ZX_PKT_TYPE_USER`; `zircon/syscalls/port.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub union ZxPacketUser {
    pub u64: [u64; 4],
    pub u32: [u32; 8],
    pub u16: [u16; 16],
    pub c8: [u8; 32],
}

#[allow(non_camel_case_types)]
pub type zx_packet_user_t = ZxPacketUser;

const _: () = assert!(core::mem::size_of::<ZxPacketUser>() == 32);
const _: () = assert!(core::mem::align_of::<ZxPacketUser>() == 8);

/// 32-byte union payload of `zx_port_packet_t` (`zircon/syscalls/port.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub union ZxPortPacketUnion {
    pub user: ZxPacketUser,
    pub signal: ZxPacketSignal,
    pub guest_bell: ZxPacketGuestBell,
    pub interrupt: ZxPacketInterrupt,
    pub page_request: ZxPacketPageRequest,
    pub raw: [u64; 4],
}

const _: () = assert!(core::mem::size_of::<ZxPortPacketUnion>() == 32);
const _: () = assert!(core::mem::align_of::<ZxPortPacketUnion>() == 8);

/// 48-byte `zx_port_packet_t` (`zircon/syscalls/port.h`).
///
/// The 32-byte payload at offset 16 (`signal: ZxPacketSignal`) has zero padding
/// bytes and all-bit-valid integer fields, so it is bit-for-bit layout-identical
/// to the C `zx_port_packet_t` union (`ZxPortPacketUnion`) while preserving
/// `#![forbid(unsafe_code)]`-compatible access for `ZX_PKT_TYPE_SIGNAL_ONE`
/// callers. Use [`Self::from_user_u64`], [`Self::from_user_bytes`],
/// [`Self::user_u64`], [`Self::user_bytes`], [`Self::signal_payload`], or
/// [`Self::as_union`] to work with `ZX_PKT_TYPE_USER` and union views safely.
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxPortPacket {
    pub key: u64,
    pub pkt_type: u32,
    pub status: ZxStatus,
    pub signal: ZxPacketSignal,
}

#[allow(non_camel_case_types)]
pub type zx_port_packet_t = ZxPortPacket;

const _: () = assert!(core::mem::size_of::<ZxPortPacket>() == 48);
const _: () = assert!(core::mem::align_of::<ZxPortPacket>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxPortPacket, key) == 0);
const _: () = assert!(core::mem::offset_of!(ZxPortPacket, pkt_type) == 8);
const _: () = assert!(core::mem::offset_of!(ZxPortPacket, status) == 12);
const _: () = assert!(core::mem::offset_of!(ZxPortPacket, signal) == 16);

impl ZxPortPacket {
    /// Construct a `ZX_PKT_TYPE_SIGNAL_ONE` port packet.
    #[inline(always)]
    pub const fn from_signal(key: u64, status: ZxStatus, signal: ZxPacketSignal) -> Self {
        Self { key, pkt_type: ZX_PKT_TYPE_SIGNAL_ONE, status, signal }
    }

    /// Construct a `ZX_PKT_TYPE_USER` port packet from four little-endian `u64` words.
    #[inline(always)]
    pub const fn from_user_u64(key: u64, status: ZxStatus, words: [u64; 4]) -> Self {
        let signal = ZxPacketSignal {
            trigger: words[0] as u32,
            observed: (words[0] >> 32) as u32,
            count: words[1],
            timestamp: words[2] as ZxTime,
            reserved1: words[3],
        };
        Self { key, pkt_type: ZX_PKT_TYPE_USER, status, signal }
    }

    /// Construct a `ZX_PKT_TYPE_USER` port packet from 32 raw bytes.
    #[inline(always)]
    pub const fn from_user_bytes(key: u64, status: ZxStatus, bytes: [u8; 32]) -> Self {
        let w0 = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        let w1 = u64::from_le_bytes([
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
        ]);
        let w2 = u64::from_le_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19], bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        let w3 = u64::from_le_bytes([
            bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30], bytes[31],
        ]);
        Self::from_user_u64(key, status, [w0, w1, w2, w3])
    }

    /// Return the [`ZxPacketSignal`] payload iff `self.pkt_type == ZX_PKT_TYPE_SIGNAL_ONE`.
    #[inline(always)]
    pub const fn signal_payload(&self) -> Option<ZxPacketSignal> {
        if self.pkt_type == ZX_PKT_TYPE_SIGNAL_ONE { Some(self.signal) } else { None }
    }

    /// Reinterpret the 32-byte packet payload as four little-endian `u64` words
    /// (`zx_packet_user_t::u64`).
    #[inline(always)]
    pub const fn user_u64(&self) -> [u64; 4] {
        let w0 = (self.signal.trigger as u64) | ((self.signal.observed as u64) << 32);
        [w0, self.signal.count, self.signal.timestamp as u64, self.signal.reserved1]
    }

    /// Reinterpret the 32-byte packet payload as 32 raw bytes (`zx_packet_user_t::c8`).
    #[inline(always)]
    pub const fn user_bytes(&self) -> [u8; 32] {
        let words = self.user_u64();
        let b0 = words[0].to_le_bytes();
        let b1 = words[1].to_le_bytes();
        let b2 = words[2].to_le_bytes();
        let b3 = words[3].to_le_bytes();
        [
            b0[0], b0[1], b0[2], b0[3], b0[4], b0[5], b0[6], b0[7], b1[0], b1[1], b1[2], b1[3],
            b1[4], b1[5], b1[6], b1[7], b2[0], b2[1], b2[2], b2[3], b2[4], b2[5], b2[6], b2[7],
            b3[0], b3[1], b3[2], b3[3], b3[4], b3[5], b3[6], b3[7],
        ]
    }

    /// Return the 32-byte payload as a C-ABI [`ZxPortPacketUnion`].
    #[inline(always)]
    pub const fn as_union(&self) -> ZxPortPacketUnion {
        ZxPortPacketUnion { signal: self.signal }
    }
}

/// 48-byte `zx_channel_call_args_t` (`zircon/types.h`; `zx.fidl.json` declares
/// `ChannelCallArgs` as an opaque empty struct).
#[curry::stable]
#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Copy, Clone)]
pub struct zx_channel_call_args_t {
    pub wr_bytes: *const u8,
    pub wr_handles: *const ZxHandle,
    pub rd_bytes: *mut u8,
    pub rd_handles: *mut ZxHandle,
    pub wr_num_bytes: u32,
    pub wr_num_handles: u32,
    pub rd_num_bytes: u32,
    pub rd_num_handles: u32,
}

pub type ZxChannelCallArgs = zx_channel_call_args_t;

const _: () = assert!(core::mem::size_of::<zx_channel_call_args_t>() == 48);
const _: () = assert!(core::mem::align_of::<zx_channel_call_args_t>() == 8);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, wr_bytes) == 0);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, wr_handles) == 8);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, rd_bytes) == 16);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, rd_handles) == 24);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, wr_num_bytes) == 32);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, wr_num_handles) == 36);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, rd_num_bytes) == 40);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_args_t, rd_num_handles) == 44);

/// 48-byte `zx_channel_call_etc_args_t` (`zircon/types.h`; `zx.fidl.json` declares
/// `ChannelCallEtcArgs` as an opaque empty struct).
#[curry::stable]
#[repr(C)]
#[allow(non_camel_case_types)]
#[derive(Copy, Clone)]
pub struct zx_channel_call_etc_args_t {
    pub wr_bytes: *const u8,
    pub wr_handles: *mut ZxHandleDisposition,
    pub rd_bytes: *mut u8,
    pub rd_handles: *mut ZxHandleInfo,
    pub wr_num_bytes: u32,
    pub wr_num_handles: u32,
    pub rd_num_bytes: u32,
    pub rd_num_handles: u32,
}

pub type ZxChannelCallEtcArgs = zx_channel_call_etc_args_t;

const _: () = assert!(core::mem::size_of::<zx_channel_call_etc_args_t>() == 48);
const _: () = assert!(core::mem::align_of::<zx_channel_call_etc_args_t>() == 8);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, wr_bytes) == 0);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, wr_handles) == 8);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, rd_bytes) == 16);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, rd_handles) == 24);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, wr_num_bytes) == 32);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, wr_num_handles) == 36);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, rd_num_bytes) == 40);
const _: () = assert!(core::mem::offset_of!(zx_channel_call_etc_args_t, rd_num_handles) == 44);

/// 24-byte `zx_sched_deadline_params_t` (`zircon/syscalls/scheduler.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxSchedDeadlineParams {
    pub capacity: ZxDurationMono,
    pub relative_deadline: ZxDurationMono,
    pub period: ZxDurationMono,
}

#[allow(non_camel_case_types)]
pub type zx_sched_deadline_params_t = ZxSchedDeadlineParams;

const _: () = assert!(core::mem::size_of::<ZxSchedDeadlineParams>() == 24);
const _: () = assert!(core::mem::align_of::<ZxSchedDeadlineParams>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxSchedDeadlineParams, capacity) == 0);
const _: () = assert!(core::mem::offset_of!(ZxSchedDeadlineParams, relative_deadline) == 8);
const _: () = assert!(core::mem::offset_of!(ZxSchedDeadlineParams, period) == 16);

/// 64-byte `zx_cpu_set_t` (`zircon/types.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxCpuSet {
    pub mask: [u64; ZX_CPU_SET_MAX_CPUS / ZX_CPU_SET_BITS_PER_WORD],
}

#[allow(non_camel_case_types)]
pub type zx_cpu_set_t = ZxCpuSet;

const _: () = assert!(core::mem::size_of::<ZxCpuSet>() == 64);
const _: () = assert!(core::mem::align_of::<ZxCpuSet>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxCpuSet, mask) == 0);

/// Priority payload arm of `zx_profile_info_t`'s union (`zircon/syscalls/profile.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxProfilePriorityParams {
    pub priority: i32,
    pub padding2: [u8; 20],
}

/// 24-byte union payload of `zx_profile_info_t` (`zircon/syscalls/profile.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub union ZxProfileInfoUnion {
    pub priority_params: ZxProfilePriorityParams,
    pub deadline_params: ZxSchedDeadlineParams,
}

/// 96-byte `zx_profile_info_t` (`zircon/syscalls/profile.h`).
#[curry::stable]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxProfileInfo {
    pub flags: u32,
    pub padding1: [u8; 4],
    pub union_data: ZxProfileInfoUnion,
    pub cpu_affinity_mask: ZxCpuSet,
}

#[allow(non_camel_case_types)]
pub type zx_profile_info_t = ZxProfileInfo;

const _: () = assert!(core::mem::size_of::<ZxProfileInfo>() == 96);
const _: () = assert!(core::mem::align_of::<ZxProfileInfo>() == 8);
const _: () = assert!(core::mem::offset_of!(ZxProfileInfo, flags) == 0);
const _: () = assert!(core::mem::offset_of!(ZxProfileInfo, padding1) == 4);
const _: () = assert!(core::mem::offset_of!(ZxProfileInfo, union_data) == 8);
const _: () = assert!(core::mem::offset_of!(ZxProfileInfo, cpu_affinity_mask) == 32);
