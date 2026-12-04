// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{HeapRegs, RegisterStorage, RegisterStorageEnum};
use starnix_uapi::errors::Errno;
use starnix_uapi::{error, uapi, user_regs_struct};

/// The size of the syscall instruction in bytes.
const SYSCALL_INSTRUCTION_SIZE_BYTES: u64 = 4;

/// The state of the task's registers when the thread of execution entered the kernel.
/// This is a thin wrapper around [`zx::sys::zx_restricted_state_t`].
///
/// Implements [`std::ops::Deref`] and [`std::ops::DerefMut`] as a way to get at the underlying
/// [`zx::sys::zx_restricted_state_t`] that this type wraps.
#[derive(Default, Clone, Eq, PartialEq)]
pub struct RegisterState<T: RegisterStorage> {
    pub real_registers: T,

    /// A copy of the aarch64 `x0` register at the time of the `syscall` instruction. This is
    /// important to store, as the return value of a syscall overwrites `x0`, making it impossible
    /// to recover the original `x0` value in the case of syscall restart and strace output.
    pub orig_x0: u64,
}

impl<T: RegisterStorage> RegisterState<T> {
    pub fn to_user_regs_struct(&self) -> user_regs_struct {
        user_regs_struct {
            regs: std::array::from_fn(|i| self.r[i]),
            sp: self.sp,
            pc: self.pc,
            pstate: self.cpsr as u64,
        }
    }

    pub fn from_user_regs_struct(&mut self, regs: &user_regs_struct) {
        for i in 0..31 {
            self.r[i] = regs.regs[i];
        }
        self.sp = regs.sp;
        self.pc = regs.pc;
        self.cpsr = (regs.pstate as u32) & !(zx::sys::ZX_REG_CPSR_ARCH_32_MASK as u32);
    }

    /// Saves any register state required to restart the syscall.
    ///
    /// Must be called at syscall entry, before `set_return_register` clobbers `x0`.
    pub fn save_registers_for_restart(&mut self) {
        // The x0 register may be clobbered during syscall handling (for the return value), but is
        // needed when restarting a syscall.
        self.orig_x0 = self.r[0];
    }

    /// Custom restart, invoke restart_syscall instead of the original syscall.
    pub fn prepare_for_custom_restart(&mut self) {
        self.r[8] = uapi::__NR_restart_syscall as u64;
    }

    /// Restores x0 to match its value before restarting. This needs to be done when restarting
    /// syscalls because x0 may have been overwritten in the syscall dispatch loop.
    pub fn restore_original_return_register(&mut self) {
        self.r[0] = self.orig_x0;
    }

    /// Returns the register that indicates the single-machine-word return value from a
    /// function call.
    pub fn instruction_pointer_register(&self) -> u64 {
        self.pc
    }

    /// Sets the register that indicates the single-machine-word return value from a
    /// function call.
    pub fn set_instruction_pointer_register(&mut self, new_ip: u64) {
        self.pc = new_ip;
    }

    /// Rewind the the register that indicates the instruction pointer by one syscall instruction.
    pub fn rewind_syscall_instruction(&mut self) {
        self.pc -= SYSCALL_INSTRUCTION_SIZE_BYTES;
    }

    /// Returns the register that indicates the single-machine-word return value from a
    /// function call.
    pub fn return_register(&self) -> u64 {
        self.r[0]
    }

    /// Sets the register that indicates the single-machine-word return value from a
    /// function call.
    pub fn set_return_register(&mut self, return_value: u64) {
        self.r[0] = return_value;
    }

    /// Gets the register that indicates the current stack pointer.
    pub fn stack_pointer_register(&self) -> u64 {
        self.sp
    }

    /// Sets the register that indicates the current stack pointer.
    pub fn set_stack_pointer_register(&mut self, sp: u64) {
        self.sp = sp;
    }

    /// Sets the register that indicates the TLS.
    pub fn set_thread_pointer_register(&mut self, tp: u64) {
        self.tpidr_el0 = tp;
    }

    /// Sets the register that indicates the first argument to a function.
    pub fn set_arg0_register(&mut self, x0: u64) {
        self.r[0] = x0;
    }

    /// Sets the register that indicates the second argument to a function.
    pub fn set_arg1_register(&mut self, x1: u64) {
        self.r[1] = x1;
    }

    /// Sets the register that indicates the third argument to a function.
    pub fn set_arg2_register(&mut self, x2: u64) {
        self.r[2] = x2;
    }

    /// Returns the register that contains the syscall number.
    pub fn syscall_register(&self) -> u64 {
        self.r[8]
    }

    /// Resets the register that contains the application status flags.
    pub fn reset_flags(&mut self) {
        self.cpsr = 0;
    }

    /// Executes the given predicate on the register.
    pub fn apply_user_register(
        &mut self,
        offset: usize,
        f: &mut dyn FnMut(&mut u64),
    ) -> Result<(), Errno> {
        let reg_offset = |index: usize| -> usize {
            memoffset::offset_of!(user_regs_struct, regs) + index * std::mem::size_of::<u64>()
        };

        if offset >= std::mem::size_of::<user_regs_struct>() {
            return error!(EINVAL);
        }
        if offset == memoffset::offset_of!(user_regs_struct, sp) {
            f(&mut self.sp);
        } else if offset == memoffset::offset_of!(user_regs_struct, pc) {
            f(&mut self.pc);
        } else if offset == memoffset::offset_of!(user_regs_struct, pstate) {
            let mut cpsr = self.cpsr as u64;
            f(&mut cpsr);
            self.cpsr = (cpsr as u32) & !(zx::sys::ZX_REG_CPSR_ARCH_32_MASK as u32);
        } else if offset == reg_offset(30) {
            // The 30th register is stored as lr in self.real_registers
            f(&mut self.r[30]);
        } else if offset % std::mem::align_of::<u64>() == 0 {
            let index = offset / std::mem::size_of::<u64>();
            f(&mut self.r[index])
        } else {
            return error!(EINVAL);
        };
        Ok(())
    }

    pub fn load(&mut self, regs: zx::sys::zx_restricted_state_t) {
        *self.real_registers = regs;
    }

    /// Copies the restricted state and the orig_x0 bookkeeping register.
    pub fn copy_from<O: RegisterStorage>(&mut self, other: &RegisterState<O>) {
        self.load(*other.real_registers);
        self.orig_x0 = other.orig_x0;
    }
}

impl<T: RegisterStorage> std::fmt::Debug for RegisterState<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterState")
            .field("real_registers", &self.real_registers)
            .field("orig_x0", &format_args!("{:#x}", &self.orig_x0))
            .finish()
    }
}

impl<T: RegisterStorage> std::ops::Deref for RegisterState<T> {
    type Target = zx::sys::zx_restricted_state_t;

    fn deref(&self) -> &Self::Target {
        &*self.real_registers
    }
}

impl<T: RegisterStorage> std::ops::DerefMut for RegisterState<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut *self.real_registers
    }
}

impl From<RegisterState<HeapRegs>> for RegisterState<RegisterStorageEnum> {
    fn from(regs: RegisterState<HeapRegs>) -> Self {
        Self { real_registers: regs.real_registers.into(), orig_x0: regs.orig_x0 }
    }
}

impl From<RegisterState<RegisterStorageEnum>> for RegisterState<HeapRegs> {
    fn from(regs: RegisterState<RegisterStorageEnum>) -> Self {
        Self { real_registers: regs.real_registers.into(), orig_x0: regs.orig_x0 }
    }
}
