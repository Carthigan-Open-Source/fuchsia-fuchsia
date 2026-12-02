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
pub const ZX_PKT_TYPE_USER: u32 = 0;
pub const ZX_PKT_TYPE_SIGNAL_ONE: u32 = 1;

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
pub const ZX_VM_OFFSET_IS_UPPER_LIMIT: zx_vm_option_t = 1 << 13;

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

pub const ZX_DEFAULT_VMAR_RIGHTS: zx_rights_t = ZX_RIGHT_DUPLICATE
    | ZX_RIGHT_TRANSFER
    | ZX_RIGHT_READ
    | ZX_RIGHT_WRITE
    | ZX_RIGHT_MAP
    | ZX_RIGHT_INSPECT;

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

/// 48-byte `zx_port_packet_t` (`ZX_PKT_TYPE_SIGNAL_ONE` view; `zircon/syscalls/port.h`).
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

/// 48-byte `zx_channel_call_args_t` (`zircon/types.h`; `zx.fidl.json` declares
/// `ChannelCallArgs` as an opaque empty struct).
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

/// 24-byte `zx_sched_deadline_params_t` (`zircon/syscalls/scheduler.h`).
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
#[repr(C)]
#[derive(Copy, Clone)]
pub struct ZxProfilePriorityParams {
    pub priority: i32,
    pub padding2: [u8; 20],
}

/// 24-byte union payload of `zx_profile_info_t` (`zircon/syscalls/profile.h`).
#[repr(C)]
#[derive(Copy, Clone)]
pub union ZxProfileInfoUnion {
    pub priority_params: ZxProfilePriorityParams,
    pub deadline_params: ZxSchedDeadlineParams,
}

/// 96-byte `zx_profile_info_t` (`zircon/syscalls/profile.h`).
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
