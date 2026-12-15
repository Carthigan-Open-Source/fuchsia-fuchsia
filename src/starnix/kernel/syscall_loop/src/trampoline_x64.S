// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <starnix_asm_utils/asm.h>

// LINT.IfChange(trampoline_x64_offsets)
#define FXSAVE_FCW_OFFSET 0
#define FXSAVE_FTW_OFFSET 4
#define XSAVE_HEADER_OFFSET 512
#define STRATEGY_OFFSET 832
#define STRATEGY_FXSAVE 2
// LINT.ThenChange(//src/starnix/lib/extended_pstate/src/x86_64.rs:trampoline_x64_offsets)

//       fn restricted_enter_loop(
// %rdi    options: u32,
// %rsi    restricted_exit_callback_context: *mut RestrictedEnterContext<'_>,
// %rdx    restricted_state: *mut zx::sys::zx_restricted_exception_t,
// %rcx    extended_pstate_ptr: *mut ExtendedPstatePointer,
// %rax  ) -> zx::sys::zx_status_t;
FUNCTION(restricted_enter_loop)
  // Save callee saved registers on the stack.
  push  %rbx
  push  %rbp
  push  %r12
  push  %r13
  push  %r14
  push  %r15
  push  %rsp

  sub $(8*6), %rsp // Space for 4 temporaries, saved MXCSR/FCW, and scratch (16-byte aligned)

  // Save original options
  mov %rdi, 24(%rsp)

  // Save address of callback function context
  mov %rsi, 16(%rsp)

  // Save address of restricted state mapping
  mov %rdx, 8(%rsp)

  // Save address of the extended processor state object
  mov %rcx, (%rsp)

  // Save caller's SysV AMD64 callee-saved FP control state (MXCSR and x87 FCW).
  stmxcsr 32(%rsp)
  fnstcw 36(%rsp)

  // Restore the extended processor state.
  mov %rcx, %rdi
  call restore_extended_pstate

.restricted_enter_loop_top:
  //      fn zx_restricted_enter(
  // %rdi   uint32_t options,
  // %rsi   uintptr_t vector_table_ptr,
  // %rdx   uintptr_t context
  // %rax ) -> zx_status_t

  // Restore zx_restricted_enter parameters from stack
  mov 24(%rsp), %rdi

  // Move address of restricted_return_loop into rsi
  leaq restricted_return_loop(%rip), %rsi

  // Save pointer to stack as context pointer in the syscall
  mov %rsp,%rdx

  // Call restricted enter syscall
  call zx_restricted_enter

  // If zx_restricted_enter returned then we never entered restricted mode. Unwind and
  // return the error to our caller.

.restricted_enter_loop_ret:
  // Reinitialize the x87 FPU (clearing FSW and FTW / exiting MMX mode without trapping on pending
  // unmasked exceptions) and restore caller's FCW and MXCSR without modifying %rax.
  fninit
  fldcw 36(%rsp)
  ldmxcsr 32(%rsp)

  // Pop temporaries
  add $(8*6), %rsp
  // Pop callee saved registers
  pop  %rsp
  pop  %r15
  pop  %r14
  pop  %r13
  pop  %r12
  pop  %rbp
  pop  %rbx

  // Return value is already in %rax
  ret
END_FUNCTION(restricted_enter_loop)

// The restricted return entry point is not really a function but we treat it like one. It has the following
// parameters:
// fn restricted_return(
//   %rdi   context: usize,
//   %rsi   reason_code: u64
// )
FUNCTION(restricted_return_loop)
  // Back from restricted mode, rdi holds our context (stack pointer, before call)
  mov %rdi, %rsp

  // Save the reason code in a callee-saved register
  mov %rsi, %rbx

  // Save the extended processor state.
  mov 0(%rsp), %rdi
  call save_extended_pstate

  // Reset MXCSR to the SysV AMD64 default (0x1f80: all exceptions masked, round-to-nearest)
  // before calling into normal-mode Rust code.
  stmxcsr 40(%rsp)
  cmpl $0x1f80, 40(%rsp)
  je .Lskip_mxcsr_reset
  movl $0x1f80, 40(%rsp)
  ldmxcsr 40(%rsp)
.Lskip_mxcsr_reset:

  // Reinitialize x87 FPU state (FCW=0x037f, FSW=0, FTW=0xffff / empty stack, exiting any MMX
  // mode without trapping on pending x87 exceptions) only when the saved state indicates x87 was
  // in use or non-default, avoiding the ~20-30 ns per-syscall cost of unconditional `fninit`.
  mov 0(%rsp), %rax
  mov (%rax), %rax
  cmpl $STRATEGY_FXSAVE, STRATEGY_OFFSET(%rax)
  je .Lcheck_fxsave_x87
  // For XSAVEOPT/XSAVE, XSTATE_BV[0] (bit 0 of the XSAVE header) is 0 iff hardware x87 was in
  // its architectural initial configuration (FCW=0x037f, FSW=0, FTW=0xffff).
  testb $1, XSAVE_HEADER_OFFSET(%rax)
  jz .Lskip_fninit
  fninit
  jmp .Lskip_fninit
.Lcheck_fxsave_x87:
  // FXSAVE always writes legacy fcw (offset 0, u16), fsw (offset 2, u16), and abbreviated ftw
  // (offset 4, u8: 0 means all 8 x87 registers are empty and the CPU is not in MMX mode).
  // The 32-bit cmpl at FXSAVE_FCW_OFFSET checks the packed (fcw=0x037f, fsw=0x0000) pair
  // together in one load.
  cmpl $0x0000037f, FXSAVE_FCW_OFFSET(%rax)
  jne .Ldo_fninit
  cmpb $0, FXSAVE_FTW_OFFSET(%rax)
  je .Lskip_fninit
.Ldo_fninit:
  fninit
.Lskip_fninit:

  // Load callback function context pointer from stack
  mov 16(%rsp), %rdi

  // Load restricted state mapping address from stack to a callee-saved register.
  mov 8(%rsp), %r14

  // Load frame pointer from restricted state to connect Starnix stack to Linux's.
  // This offset matches the offset of rbp in the `zx_restricted_state_t` struct.
  mov 0x10(%r14), %rbp

  // Emit CFI directives referring to the current restricted mode register state to
  // emulate the restricted mode code "calling" the restricted exit callback.
  .cfi_remember_state
  .cfi_def_cfa r14, 0
  // These offsets match the offsets of
  // the register values in the `zx_restricted_state_t` struct.
  .cfi_offset rdi, 0x00
  .cfi_offset rsi, 0x08
  .cfi_offset rbp, 0x10
  .cfi_offset rbx, 0x18
  .cfi_offset rdx, 0x20
  .cfi_offset rcx, 0x28
  .cfi_offset rax, 0x30
  .cfi_offset rsp, 0x38
  .cfi_offset r8,  0x40
  .cfi_offset r9,  0x48
  .cfi_offset r10, 0x50
  .cfi_offset r11, 0x58
  .cfi_offset r12, 0x60
  .cfi_offset r13, 0x68
  .cfi_offset r14, 0x70
  .cfi_offset r15, 0x78
  .cfi_offset rip, 0x80

  // Invoke callback with context and reason_code:
  //       fn restricted_exit_callback_c(
  // %rdi    context: usize,
  // %rsi    reason_code: zx::sys::zx_restricted_reason_t,
  // %rdx    extended_pstate_ptr: *mut ExtendedPstatePointer,
  // %rax  ) -> bool

  // Restore reason code
  mov %rbx, %rsi

  // Restore extended pstate pointer
  mov 0(%rsp), %rdx

  // Invoke callback
  callq restricted_exit_callback_c

  // Restore CFI state
  .cfi_restore_state

  // Did the callback tell us to exit?
  test %eax, %eax
  je .restricted_enter_loop_ret

  // Restore extended processor state
  mov 0(%rsp), %rdi
  call restore_extended_pstate

  // Go back to the loop.
  jmp .restricted_enter_loop_top
  // Never reached
END_FUNCTION(restricted_return_loop)
