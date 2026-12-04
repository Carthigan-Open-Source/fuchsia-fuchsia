// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::CurrentTask;
use extended_pstate::{ExtendedPstatePointer, ExtendedPstateState};
use starnix_registers::{HeapRegs, RegisterState, RegisterStorage, RegisterStorageEnum};
use starnix_syscalls::SyscallResult;
use starnix_uapi::errors::{Errno, ErrnoCode};

/// Storage for the restricted-mode extended processor state.
#[derive(Clone)]
pub struct ArchExtendedPstateStorage(pub Box<ExtendedPstateState>);

impl ArchExtendedPstateStorage {
    /// Returns a type-erased pointer to the underlying storage.
    pub fn as_ptr(&mut self) -> ExtendedPstatePointer {
        ExtendedPstatePointer { extended_pstate: self.0.as_mut() as *mut _ }
    }

    pub fn reset(&mut self) {
        self.0.reset()
    }

    #[cfg(target_arch = "aarch64")]
    pub fn has_sve(&self) -> bool {
        self.0.has_arm64_sve()
    }

    /// Whether the SVE vector length is inherited across `execve` (`PR_SVE_VL_INHERIT`).
    #[cfg(target_arch = "aarch64")]
    pub fn sve_vl_inherit(&self) -> bool {
        self.0.get_arm64_sve_vl_inherit()
    }

    #[cfg(target_arch = "aarch64")]
    pub fn set_sve_vl_inherit(&mut self, inherit: bool) {
        self.0.set_arm64_sve_vl_inherit(inherit);
    }
}

impl Default for ArchExtendedPstateStorage {
    fn default() -> Self {
        ArchExtendedPstateStorage(Box::new(ExtendedPstateState::default()))
    }
}

/// The thread related information of a `CurrentTask`. The information should never be used outside
/// of the thread owning the `CurrentTask`.
pub struct ThreadState<T: RegisterStorage> {
    /// A copy of the registers associated with the Zircon thread. Up-to-date values can be read
    /// from `self.handle.read_state_general_regs()`. To write these values back to the thread, call
    /// `self.handle.write_state_general_regs(self.thread_state.registers.into())`.
    pub registers: RegisterState<T>,

    /// Copy of the current extended processor state including floating point and vector registers.
    pub extended_pstate: ArchExtendedPstateStorage,

    /// The errno code (if any) that indicated this task should restart a syscall.
    pub restart_code: Option<ErrnoCode>,

    /// A custom function to resume a syscall that has been interrupted by SIGSTOP.
    /// To use, call set_syscall_restart_func and return ERESTART_RESTARTBLOCK. sys_restart_syscall
    /// will eventually call it.
    pub syscall_restart_func: Option<Box<SyscallRestartFunc>>,
}

impl<T: RegisterStorage + Default> Default for ThreadState<T> {
    // TODO(https://fxbug.dev/407084069): Implementing default doesn't make much
    // sense - we should only initialize thread state when we know the target
    // architecture and we should initialize for that target specifically.
    fn default() -> Self {
        let registers = RegisterState::<T>::default();
        let extended_pstate = ArchExtendedPstateStorage::default();

        Self { registers, extended_pstate, restart_code: None, syscall_restart_func: None }
    }
}

impl<T: RegisterStorage> ThreadState<T> {
    /// Returns a new `ThreadState` with the same `registers` as this one.
    pub fn snapshot<R: RegisterStorage>(&self) -> ThreadState<R>
    where
        RegisterState<R>: From<RegisterState<T>>,
    {
        ThreadState::<R> {
            registers: self.registers.clone().into(),
            extended_pstate: self.extended_pstate.clone(),
            restart_code: self.restart_code,
            syscall_restart_func: None,
        }
    }

    pub fn extended_snapshot<R: RegisterStorage>(&self) -> ThreadState<R>
    where
        RegisterState<R>: From<RegisterState<T>>,
    {
        ThreadState::<R> {
            registers: self.registers.clone().into(),
            extended_pstate: self.extended_pstate.clone(),
            restart_code: self.restart_code,
            syscall_restart_func: None,
        }
    }

    pub fn replace_registers<O: RegisterStorage>(&mut self, other: &ThreadState<O>) {
        self.registers.copy_from(&other.registers);
        self.extended_pstate = other.extended_pstate.clone();
    }

    pub fn get_user_register(&mut self, offset: usize) -> Result<usize, Errno> {
        let mut result: usize = 0;
        self.registers.apply_user_register(offset, &mut |register| result = *register as usize)?;
        Ok(result)
    }

    pub fn set_user_register(&mut self, offset: usize, value: usize) -> Result<(), Errno> {
        self.registers.apply_user_register(offset, &mut |register| *register = value as u64)
    }
}

impl From<ThreadState<HeapRegs>> for ThreadState<RegisterStorageEnum> {
    fn from(value: ThreadState<HeapRegs>) -> Self {
        ThreadState {
            registers: value.registers.into(),
            extended_pstate: value.extended_pstate,
            restart_code: value.restart_code,
            syscall_restart_func: value.syscall_restart_func,
        }
    }
}

pub type SyscallRestartFunc =
    dyn FnOnce(&mut CurrentTask) -> Result<SyscallResult, Errno> + Send + Sync;

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;

    #[::fuchsia::test]
    fn test_arch_extended_pstate_storage_sve() {
        let mut pstate = ExtendedPstateState::with_sve(true);
        let qregs = [0x112233445566778899aabbccddeeff00u128; 32];
        let pregs = [0x5a5au16; 16];
        pstate.set_arm64_state(&qregs, 0x10, 0x20);
        pstate.set_arm64_sve_state(&pregs, 0x00ff);

        let mut storage = ArchExtendedPstateStorage(Box::new(pstate));
        assert!(storage.has_sve());

        // `PR_SVE_VL_INHERIT` defaults to off and can be toggled without touching registers.
        assert!(!storage.sve_vl_inherit());
        storage.set_sve_vl_inherit(true);
        assert!(storage.sve_vl_inherit());
        let ArchExtendedPstateStorage(state) = &storage;
        assert_eq!(state.get_arm64_qregs(), &qregs);
        assert_eq!(state.get_arm64_p_regs(), &pregs);
        assert_eq!(state.get_arm64_ffr(), 0x00ff);

        // `reset` (used on execve) zeroes all vector and SVE register state while preserving
        // `has_sve` and the `PR_SVE_VL_INHERIT` setting, like Linux's `fpsimd_flush_thread`.
        storage.reset();
        assert!(storage.has_sve());
        assert!(storage.sve_vl_inherit());
        let ArchExtendedPstateStorage(state) = &storage;
        assert_eq!(state.get_arm64_qregs(), &[0u128; 32]);
        assert_eq!(state.get_arm64_fpsr(), 0);
        assert_eq!(state.get_arm64_fpcr(), 0);
        assert_eq!(state.get_arm64_p_regs(), &[0u16; 16]);
        assert_eq!(state.get_arm64_ffr(), 0);

        storage.set_sve_vl_inherit(false);
        storage.reset();
        assert!(storage.has_sve());
        assert!(!storage.sve_vl_inherit());
    }

    /// Returns the address of the boxed 64-bit state, to verify that copies are deep copies.
    fn state64_ptr(storage: &ArchExtendedPstateStorage) -> *const ExtendedPstateState {
        let ArchExtendedPstateStorage(state) = storage;
        std::ptr::from_ref(state.as_ref())
    }

    fn assert_state64_regs(
        storage: &ArchExtendedPstateStorage,
        qregs: &[u128; 32],
        fpsr: u32,
        fpcr: u32,
        pregs: &[u16; 16],
        ffr: u16,
        context: &str,
    ) {
        let ArchExtendedPstateStorage(state) = storage;
        assert_eq!(state.get_arm64_qregs(), qregs, "{context}");
        assert_eq!(state.get_arm64_fpsr(), fpsr, "{context}");
        assert_eq!(state.get_arm64_fpcr(), fpcr, "{context}");
        assert_eq!(state.get_arm64_p_regs(), pregs, "{context}");
        assert_eq!(state.get_arm64_ffr(), ffr, "{context}");
    }

    #[::fuchsia::test]
    fn test_arch_extended_pstate_storage_clone_and_reset_preserve_sve_flags() {
        let qregs = [0x00112233445566778899aabbccddeeffu128; 32];
        let pregs = [0x0f0fu16; 16];
        // Regardless of whether the host CPU supports SVE, `Clone` (fork/clone) and `reset`
        // (execve) must preserve `has_sve` and `sve_vl_inherit` exactly as set, for every
        // combination of the two flags.
        for has_sve in [false, true] {
            for inherit in [false, true] {
                let context = format!("has_sve={has_sve} inherit={inherit}");
                let mut pstate = ExtendedPstateState::with_sve(has_sve);
                pstate.set_arm64_state(&qregs, 0x10, 0x20);
                pstate.set_arm64_sve_state(&pregs, 0x00ff);
                let mut storage = ArchExtendedPstateStorage(Box::new(pstate));
                storage.set_sve_vl_inherit(inherit);
                assert_eq!(storage.has_sve(), has_sve, "{context}");
                assert_eq!(storage.sve_vl_inherit(), inherit, "{context}");

                // `Clone` deep-copies the flags and every register into a separate allocation.
                let mut cloned = storage.clone();
                assert_eq!(cloned.has_sve(), has_sve, "{context}");
                assert_eq!(cloned.sve_vl_inherit(), inherit, "{context}");
                assert_ne!(state64_ptr(&cloned), state64_ptr(&storage), "{context}");
                assert_state64_regs(&cloned, &qregs, 0x10, 0x20, &pregs, 0x00ff, &context);

                // Mutating the clone leaves the original untouched, and vice versa.
                cloned.set_sve_vl_inherit(!inherit);
                cloned.reset();
                assert_eq!(cloned.has_sve(), has_sve, "{context}");
                assert_eq!(cloned.sve_vl_inherit(), !inherit, "{context}");
                assert_state64_regs(&cloned, &[0u128; 32], 0, 0, &[0u16; 16], 0, &context);
                assert_eq!(storage.has_sve(), has_sve, "{context}");
                assert_eq!(storage.sve_vl_inherit(), inherit, "{context}");
                assert_state64_regs(&storage, &qregs, 0x10, 0x20, &pregs, 0x00ff, &context);

                // `reset` (the `finish_exec` path) zeroes the registers in place and keeps both
                // flags.
                let ptr_before_reset = state64_ptr(&storage);
                storage.reset();
                assert_eq!(storage.has_sve(), has_sve, "{context}");
                assert_eq!(storage.sve_vl_inherit(), inherit, "{context}");
                assert_eq!(state64_ptr(&storage), ptr_before_reset, "{context}");
                assert_state64_regs(&storage, &[0u128; 32], 0, 0, &[0u16; 16], 0, &context);
            }
        }
    }

    #[::fuchsia::test]
    fn test_thread_state_snapshot_preserves_sve_state() {
        // `ThreadState::snapshot` is how `clone_task` copies the parent's thread state into the
        // child on fork/clone: the child must inherit `has_sve`, `PR_SVE_VL_INHERIT`, and the live
        // Q0-Q31/FPSR/FPCR/P0-P15/FFR registers, in its own storage.
        let qregs = [0x0123456789abcdef0123456789abcdefu128; 32];
        let pregs = [0x8001u16; 16];
        for has_sve in [false, true] {
            for inherit in [false, true] {
                let context = format!("has_sve={has_sve} inherit={inherit}");
                let mut parent = ThreadState::<HeapRegs>::default();
                let mut pstate = ExtendedPstateState::with_sve(has_sve);
                pstate.set_arm64_state(&qregs, 0x10, 0x20);
                pstate.set_arm64_sve_state(&pregs, 0x0007);
                parent.extended_pstate = ArchExtendedPstateStorage(Box::new(pstate));
                parent.extended_pstate.set_sve_vl_inherit(inherit);

                for mut child in
                    [parent.snapshot::<HeapRegs>(), parent.extended_snapshot::<HeapRegs>()]
                {
                    assert_eq!(child.extended_pstate.has_sve(), has_sve, "{context}");
                    assert_eq!(child.extended_pstate.sve_vl_inherit(), inherit, "{context}");
                    assert_ne!(
                        state64_ptr(&child.extended_pstate),
                        state64_ptr(&parent.extended_pstate),
                        "{context}"
                    );
                    assert_state64_regs(
                        &child.extended_pstate,
                        &qregs,
                        0x10,
                        0x20,
                        &pregs,
                        0x0007,
                        &context,
                    );

                    // The child's `PR_SVE_SET_VL` and `execve` do not affect the parent.
                    child.extended_pstate.set_sve_vl_inherit(!inherit);
                    child.extended_pstate.reset();
                    assert_eq!(child.extended_pstate.has_sve(), has_sve, "{context}");
                    assert_eq!(child.extended_pstate.sve_vl_inherit(), !inherit, "{context}");
                    assert_state64_regs(
                        &child.extended_pstate,
                        &[0u128; 32],
                        0,
                        0,
                        &[0u16; 16],
                        0,
                        &context,
                    );
                    assert_eq!(parent.extended_pstate.has_sve(), has_sve, "{context}");
                    assert_eq!(parent.extended_pstate.sve_vl_inherit(), inherit, "{context}");
                    assert_state64_regs(
                        &parent.extended_pstate,
                        &qregs,
                        0x10,
                        0x20,
                        &pregs,
                        0x0007,
                        &context,
                    );
                }

                // Nor does the parent's `execve` affect an existing child.
                let child = parent.snapshot::<HeapRegs>();
                parent.extended_pstate.reset();
                assert_state64_regs(
                    &child.extended_pstate,
                    &qregs,
                    0x10,
                    0x20,
                    &pregs,
                    0x0007,
                    &context,
                );
                assert_eq!(child.extended_pstate.sve_vl_inherit(), inherit, "{context}");
            }
        }
    }

    #[::fuchsia::test]
    fn test_thread_state_finish_exec_sve_inheritance() {
        // Mirrors the exact sequence in `CurrentTask::finish_exec`:
        //   self.thread_state.registers.load(regs);
        //   self.thread_state.extended_pstate.reset();
        fn simulate_finish_exec(
            thread_state: &mut ThreadState<HeapRegs>,
            regs: zx::sys::zx_restricted_state_t,
        ) {
            thread_state.registers.load(regs);
            thread_state.extended_pstate.reset();
        }

        let qregs = [0x112233445566778899aabbccddeeff00u128; 32];
        let pregs = [0x5a5au16; 16];

        let mut thread_state = ThreadState::<HeapRegs>::default();

        let mut pstate = ExtendedPstateState::with_sve(true);
        pstate.set_arm64_state(&qregs, 0x10, 0x20);
        pstate.set_arm64_sve_state(&pregs, 0x00ff);
        thread_state.extended_pstate = ArchExtendedPstateStorage(Box::new(pstate));

        // 1. `PR_SVE_SET_VL_ONEXEC` without `PR_SVE_VL_INHERIT`:
        // Updating `sve_vl_inherit` before `execve` leaves live Q/FPSR/FPCR and SVE P/FFR state
        // intact until `finish_exec` runs `reset()`.
        thread_state.extended_pstate.set_sve_vl_inherit(false);
        let state64_box_ptr = {
            let ArchExtendedPstateStorage(state) = &thread_state.extended_pstate;
            assert_eq!(state.get_arm64_qregs(), &qregs);
            assert_eq!(state.get_arm64_p_regs(), &pregs);
            assert_eq!(state.get_arm64_ffr(), 0x00ff);
            std::ptr::from_ref(state.as_ref())
        };

        let regs64 = zx::sys::zx_restricted_state_t::default();
        simulate_finish_exec(&mut thread_state, regs64);
        assert!(thread_state.extended_pstate.has_sve());
        assert!(!thread_state.extended_pstate.sve_vl_inherit());
        // SAFETY: `thread_state.extended_pstate` is `State64`.
        let raw_ptr64 =
            unsafe { thread_state.extended_pstate.as_ptr().extended_pstate.cast_const() };
        assert_eq!(raw_ptr64, state64_box_ptr);
        let ArchExtendedPstateStorage(state) = &mut thread_state.extended_pstate;
        assert_eq!(state.get_arm64_qregs(), &[0u128; 32]);
        assert_eq!(state.get_arm64_fpsr(), 0);
        assert_eq!(state.get_arm64_fpcr(), 0);
        assert_eq!(state.get_arm64_p_regs(), &[0u16; 16]);
        assert_eq!(state.get_arm64_ffr(), 0);

        // 2. `PR_SVE_VL_INHERIT` across `Arch64 -> Arch64` `execve`:
        // Register state is zeroed on `finish_exec`, while `has_sve` and `sve_vl_inherit` persist.
        state.set_arm64_state(&qregs, 0x33, 0x44);
        state.set_arm64_sve_state(&pregs, 0x00ff);
        thread_state.extended_pstate.set_sve_vl_inherit(true);
        simulate_finish_exec(&mut thread_state, regs64);
        assert!(thread_state.extended_pstate.has_sve());
        assert!(thread_state.extended_pstate.sve_vl_inherit());
        let ArchExtendedPstateStorage(state) = &mut thread_state.extended_pstate;
        assert_eq!(state.get_arm64_qregs(), &[0u128; 32]);
        assert_eq!(state.get_arm64_fpsr(), 0);
        assert_eq!(state.get_arm64_fpcr(), 0);
        assert_eq!(state.get_arm64_p_regs(), &[0u16; 16]);
        assert_eq!(state.get_arm64_ffr(), 0);
    }
}
