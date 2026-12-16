// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitfield::bitfield;
use starnix_core::mm::MemoryAccessorExt;
use starnix_core::task::CurrentTask;
use starnix_syscalls::{SUCCESS, SyscallResult};
use starnix_uapi::errors::Errno;
use starnix_uapi::uapi::{self, uaddr};
use starnix_uapi::user_address::{UserAddress, UserRef};

/// Writes a value to a user address supplied by a kgsl ioctl.
pub trait TaskWritable {
    fn write(self, task: &CurrentTask, addr: uaddr) -> Result<SyscallResult, Errno>;
}

macro_rules! impl_task_writable {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl TaskWritable for $ty {
                fn write(self, task: &CurrentTask, addr: uaddr) -> Result<SyscallResult, Errno> {
                    let result_ref = UserRef::<$ty>::from(UserAddress::from(addr));
                    task.write_object(result_ref, &self).map(|_| SUCCESS)
                }
            }
        )+
    };
}

impl_task_writable!(
    u32,
    u64,
    // keep-sorted start
    uapi::kgsl_device_getproperty,
    uapi::kgsl_devinfo,
    uapi::kgsl_drawctxt_create,
    uapi::kgsl_drawctxt_destroy,
    uapi::kgsl_gpu_command,
    uapi::kgsl_gpuobj_alloc,
    uapi::kgsl_gpuobj_free,
    uapi::kgsl_gpuobj_info,
    uapi::kgsl_qdss_stm_prop,
    uapi::kgsl_qtimer_prop,
    uapi::kgsl_shadowprop,
    uapi::kgsl_syncsource_create,
    uapi::kgsl_syncsource_destroy,
    uapi::kgsl_ucode_version,
    // keep-sorted end
);

macro_rules! kgsl_bitfield {
    (
        pub struct $name:ident($type:ty);
        $(
            pub $field_name:ident,
            $(bit($bit:path))?
            $(range($mask:path, $shift:path))?
            ;
        )*
    ) => {
        bitfield! {
            pub struct $name($type);
            impl Debug;
            $($(
                pub $field_name, _: $bit.trailing_zeros().try_into().unwrap();
            )?)*
            $($(
                pub $field_name, _: ($shift + $mask.count_ones() - 1) as usize, $shift as usize;
            )?)*
        }

        impl $name {
            pub const DEFINED_BITS_MASK: $type = 0
                $($( | ($bit as $type) )?)*
                $($( | ($mask as $type) )?)*
            ;
        }

        /// Returns the bitfield if all bits are defined, otherwise returns the undefined bits.
        impl TryFrom<$type> for $name {
            type Error = $type;
            fn try_from(value: $type) -> Result<Self, $type> {
                let undefined_bits = value & !Self::DEFINED_BITS_MASK;
                if undefined_bits != 0 {
                    return Err(undefined_bits);
                }
                Ok(Self(value))
            }
        }
    }
}

kgsl_bitfield! {
    // KGSL_CONTEXT flags
    pub struct KgslContextFlags(u32);
    pub save_gmem, bit(uapi::KGSL_CONTEXT_SAVE_GMEM);
    pub no_gmem_alloc, bit(uapi::KGSL_CONTEXT_NO_GMEM_ALLOC);
    pub submit_ib_list, bit(uapi::KGSL_CONTEXT_SUBMIT_IB_LIST);
    pub ctx_switch, bit(uapi::KGSL_CONTEXT_CTX_SWITCH);
    pub preamble, bit(uapi::KGSL_CONTEXT_PREAMBLE);
    pub trash_state, bit(uapi::KGSL_CONTEXT_TRASH_STATE);
    pub per_context_ts, bit(uapi::KGSL_CONTEXT_PER_CONTEXT_TS);
    pub user_generated_ts, bit(uapi::KGSL_CONTEXT_USER_GENERATED_TS);
    pub end_of_frame, bit(uapi::KGSL_CONTEXT_END_OF_FRAME);
    pub no_fault_tolerance, bit(uapi::KGSL_CONTEXT_NO_FAULT_TOLERANCE);
    pub sync, bit(uapi::KGSL_CONTEXT_SYNC);
    pub pwr_constraint, bit(uapi::KGSL_CONTEXT_PWR_CONSTRAINT);
    pub priority, range(uapi::KGSL_CONTEXT_PRIORITY_MASK, uapi::KGSL_CONTEXT_PRIORITY_SHIFT);
    pub ifh_nop, bit(uapi::KGSL_CONTEXT_IFH_NOP);
    pub secure, bit(uapi::KGSL_CONTEXT_SECURE);
    pub no_snapshot, bit(uapi::KGSL_CONTEXT_NO_SNAPSHOT);
    pub sparse, bit(uapi::KGSL_CONTEXT_SPARSE);
    pub preempt_style, range(uapi::KGSL_CONTEXT_PREEMPT_STYLE_MASK, uapi::KGSL_CONTEXT_PREEMPT_STYLE_SHIFT);
    pub type_, range(uapi::KGSL_CONTEXT_TYPE_MASK, uapi::KGSL_CONTEXT_TYPE_SHIFT);
}

kgsl_bitfield! {
    // KGSL_CMDBATCH flags
    pub struct KgslCmdBatchFlags(u64);
    pub memlist, bit(uapi::KGSL_CMDBATCH_MEMLIST);
    pub marker, bit(uapi::KGSL_CMDBATCH_MARKER);
    pub submit_ib_list, bit(uapi::KGSL_CMDBATCH_SUBMIT_IB_LIST);
    pub ctx_switch, bit(uapi::KGSL_CMDBATCH_CTX_SWITCH);
    pub profiling, bit(uapi::KGSL_CMDBATCH_PROFILING);
    pub profiling_ktime, bit(uapi::KGSL_CMDBATCH_PROFILING_KTIME);
    pub end_of_frame, bit(uapi::KGSL_CMDBATCH_END_OF_FRAME);
    pub sync, bit(uapi::KGSL_CMDBATCH_SYNC);
    pub pwr_constraint, bit(uapi::KGSL_CMDBATCH_PWR_CONSTRAINT);
    pub sparse, bit(uapi::KGSL_CMDBATCH_SPARSE);
}

kgsl_bitfield! {
    // KGSL_MEMFLAGS flags
    pub struct KgslMemFlags(u64);
    pub secure, bit(uapi::KGSL_MEMFLAGS_SECURE);
    pub gpu_read_only, bit(uapi::KGSL_MEMFLAGS_GPUREADONLY);
    pub gpu_write_only, bit(uapi::KGSL_MEMFLAGS_GPUWRITEONLY);
    pub force_32bit, bit(uapi::KGSL_MEMFLAGS_FORCE_32BIT);
    pub use_cpu_map, bit(uapi::KGSL_MEMFLAGS_USE_CPU_MAP);
    pub sparse_phys, bit(uapi::KGSL_MEMFLAGS_SPARSE_PHYS);
    pub sparse_virt, bit(uapi::KGSL_MEMFLAGS_SPARSE_VIRT);
    pub incoherent, bit(uapi::KGSL_MEMFLAGS_IOCOHERENT);
    pub type_, range(uapi::KGSL_MEMTYPE_MASK, uapi::KGSL_MEMTYPE_SHIFT);
    pub align_bits, range(uapi::KGSL_MEMALIGN_MASK, uapi::KGSL_MEMALIGN_SHIFT);
    // Caution! Unlike other range-based values, the USERMEM values are pre-shifted.
    pub usermem, range(uapi::KGSL_MEMFLAGS_USERMEM_MASK, uapi::KGSL_MEMFLAGS_USERMEM_SHIFT);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bitfields() {
        let raw_flags = uapi::KGSL_CONTEXT_SAVE_GMEM
            | uapi::KGSL_CONTEXT_PREAMBLE
            | (9 << uapi::KGSL_CONTEXT_PRIORITY_SHIFT)
            | (uapi::KGSL_CONTEXT_TYPE_VK << uapi::KGSL_CONTEXT_TYPE_SHIFT);
        let flags = KgslContextFlags(raw_flags);
        assert!(flags.save_gmem());
        assert!(flags.preamble());
        assert_eq!(flags.priority(), 9);
        assert_eq!(flags.type_(), uapi::KGSL_CONTEXT_TYPE_VK);
        let invalid_flags = 0xCC000000;
        let result = KgslCmdBatchFlags::try_from(invalid_flags | uapi::KGSL_CMDBATCH_MARKER as u64);
        assert!(result.is_err());
        assert_eq!(result.err().unwrap(), invalid_flags);
    }

    #[test]
    fn test_mem_flags_align_bits() {
        const MAX_ALIGN_BITS: u64 = (uapi::KGSL_MEMALIGN_MASK >> uapi::KGSL_MEMALIGN_SHIFT) as u64;
        assert_eq!(MAX_ALIGN_BITS, 255);

        for align_bits in 0..=MAX_ALIGN_BITS {
            let raw_flags = align_bits << uapi::KGSL_MEMALIGN_SHIFT;
            assert_eq!(raw_flags & !(uapi::KGSL_MEMALIGN_MASK as u64), 0);
            assert_eq!(
                KgslMemFlags::try_from(raw_flags).map(|flags| flags.align_bits()),
                Ok(align_bits)
            );
        }
    }
}
