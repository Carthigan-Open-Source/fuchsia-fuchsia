// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Native host unit tests for `//src/vx/visor/abi` (`visor_abi`).

use core::mem::{MaybeUninit, align_of, size_of};
use core::ptr::null_mut;

use visor_abi::{
    FiberId, ProgramId, TenantId, VisorContext, VisorMode, current_context, read_tpidr_el0,
    set_current_context, write_tpidr_el0,
};

#[test]
fn test_id_newtypes_and_modes() {
    assert_eq!(TenantId::HOST, TenantId(0));
    assert!(TenantId::NONE.is_none());
    assert!(!TenantId(7).is_none());
    assert_eq!(TenantId(7).as_usize(), 7);

    assert!(ProgramId::NONE.is_none());
    assert!(!ProgramId(3).is_none());
    assert_eq!(ProgramId(3).as_usize(), 3);

    assert!(FiberId::NONE.is_none());
    assert!(!FiberId(11).is_none());
    assert_eq!(FiberId(11).as_usize(), 11);

    assert_eq!(VisorMode::from_u8(0), Some(VisorMode::VisorHost));
    assert_eq!(VisorMode::from_u8(1), Some(VisorMode::GuestFiber));
    assert_eq!(VisorMode::from_u8(2), Some(VisorMode::StandaloneRoot));
    assert_eq!(VisorMode::from_u8(3), None);
    assert_eq!(VisorMode::from_u8(255), None);

    assert!(VisorMode::VisorHost.is_host());
    assert!(!VisorMode::VisorHost.is_guest());
    assert!(!VisorMode::VisorHost.is_standalone());
    assert_eq!(VisorMode::VisorHost.as_u8(), 0);

    assert!(VisorMode::GuestFiber.is_guest());
    assert_eq!(VisorMode::GuestFiber.as_u8(), 1);

    assert!(VisorMode::StandaloneRoot.is_standalone());
    assert_eq!(VisorMode::StandaloneRoot.as_u8(), 2);
}

#[test]
fn test_visor_context_opaque_api_and_accessors() {
    // Opaque contract bounds: positive size, power-of-two alignment, size aligned.
    assert!(size_of::<VisorContext>() > 0);
    assert!(size_of::<VisorContext>() <= 128);
    assert!(align_of::<VisorContext>().is_power_of_two());
    assert_eq!(size_of::<VisorContext>() % align_of::<VisorContext>(), 0);

    // Out-parameter `init_empty_uninit` + `empty()` + `Default`.
    let mut uninit_empty = MaybeUninit::<VisorContext>::uninit();
    VisorContext::init_empty_uninit(&mut uninit_empty);
    let mut ctx = unsafe { uninit_empty.assume_init() };
    assert_eq!(ctx.mode(), VisorMode::VisorHost);
    assert_eq!(ctx.tenant_id(), TenantId::HOST);
    assert_eq!(ctx.program_id(), ProgramId::NONE);
    assert_eq!(ctx.fiber_id(), FiberId::NONE);
    assert_eq!(ctx.hash_seed(), 0);
    assert!(ctx.heap().is_null());
    assert!(ctx.vdso().is_null());
    assert!(ctx.startup().is_null());
    assert!(ctx.sched().is_null());

    let ctx_default = VisorContext::default();
    assert_eq!(ctx_default.mode(), VisorMode::VisorHost);
    assert_eq!(ctx_default.tenant_id(), TenantId::HOST);
    assert_eq!(ctx_default.program_id(), ProgramId::NONE);
    assert_eq!(ctx_default.fiber_id(), FiberId::NONE);

    let ctx_empty = VisorContext::empty();
    assert_eq!(ctx_empty.mode(), VisorMode::VisorHost);
    assert_eq!(ctx_empty.hash_seed(), 0);

    let mut heap_dummy = 0x1111_u64;
    let mut vdso_dummy = 0x2222_u64;
    let mut startup_dummy = 0x3333_u64;
    let mut sched_dummy = 0x4444_u64;

    ctx.set_mode(VisorMode::GuestFiber);
    ctx.set_tenant_id(TenantId(9));
    ctx.set_program_id(ProgramId(4));
    ctx.set_fiber_id(FiberId(2));
    ctx.set_hash_seed(0xDEAD_BEEF_CAFE_BABEu64);
    ctx.set_heap_typed(&mut heap_dummy as *mut u64);
    ctx.set_vdso_typed(&mut vdso_dummy as *mut u64);
    ctx.set_startup_typed(&mut startup_dummy as *mut u64);
    ctx.set_sched_typed(&mut sched_dummy as *mut u64);

    assert_eq!(ctx.mode(), VisorMode::GuestFiber);
    assert_eq!(ctx.tenant_id(), TenantId(9));
    assert_eq!(ctx.program_id(), ProgramId(4));
    assert_eq!(ctx.fiber_id(), FiberId(2));
    assert_eq!(ctx.hash_seed(), 0xDEAD_BEEF_CAFE_BABEu64);
    assert_eq!(ctx.heap_as::<u64>(), &mut heap_dummy as *mut u64);
    assert_eq!(ctx.vdso_as::<u64>(), &mut vdso_dummy as *mut u64);
    assert_eq!(ctx.startup_as::<u64>(), &mut startup_dummy as *mut u64);
    assert_eq!(ctx.sched_as::<u64>(), &mut sched_dummy as *mut u64);

    // Out-parameter `init_uninit`.
    let mut uninit_new = MaybeUninit::<VisorContext>::uninit();
    VisorContext::init_uninit(
        &mut uninit_new,
        VisorMode::StandaloneRoot,
        TenantId(3),
        ProgramId(7),
        FiberId(11),
        0xCAFE_BABEu64,
    );
    let ctx_new = unsafe { uninit_new.assume_init() };
    assert_eq!(ctx_new.mode(), VisorMode::StandaloneRoot);
    assert_eq!(ctx_new.tenant_id(), TenantId(3));
    assert_eq!(ctx_new.program_id(), ProgramId(7));
    assert_eq!(ctx_new.fiber_id(), FiberId(11));
    assert_eq!(ctx_new.hash_seed(), 0xCAFE_BABEu64);
    assert!(ctx_new.heap().is_null());
    assert!(ctx_new.vdso().is_null());
    assert!(ctx_new.startup().is_null());
    assert!(ctx_new.sched().is_null());

    ctx.clear();
    assert_eq!(ctx.mode(), VisorMode::VisorHost);
    assert_eq!(ctx.tenant_id(), TenantId::HOST);
    assert_eq!(ctx.program_id(), ProgramId::NONE);
    assert_eq!(ctx.fiber_id(), FiberId::NONE);
    assert_eq!(ctx.hash_seed(), 0);
    assert!(ctx.heap().is_null());
    assert!(ctx.vdso().is_null());
    assert!(ctx.startup().is_null());
    assert!(ctx.sched().is_null());
}

#[test]
fn test_fls_roundtrip_and_thread_isolation() {
    assert!(current_context().is_null());
    assert_eq!(read_tpidr_el0(), 0);

    let mut ctx = VisorContext::new(
        VisorMode::StandaloneRoot,
        TenantId(1),
        ProgramId(0),
        FiberId(0),
        0x1234_5678_9ABC_DEF0,
    );
    let ptr = &mut ctx as *mut VisorContext;

    unsafe { set_current_context(ptr) };
    assert_eq!(current_context(), ptr);
    assert_eq!(read_tpidr_el0(), ptr as usize);

    // Spawn a fresh thread and verify FLS is strictly thread-local (starts null
    // and mutations do not leak back to the parent thread).
    let child = std::thread::spawn(|| {
        assert!(current_context().is_null());
        let mut child_ctx =
            VisorContext::new(VisorMode::GuestFiber, TenantId(5), ProgramId(2), FiberId(3), 0xABCD);
        let child_ptr = &mut child_ctx as *mut VisorContext;
        unsafe { write_tpidr_el0(child_ptr as usize) };
        assert_eq!(current_context(), child_ptr);
        unsafe { set_current_context(null_mut()) };
        assert!(current_context().is_null());
    });
    child.join().expect("child thread");

    // Parent thread's FLS must be untouched.
    assert_eq!(current_context(), ptr);

    unsafe { set_current_context(null_mut()) };
    assert!(current_context().is_null());
    assert_eq!(read_tpidr_el0(), 0);
}
