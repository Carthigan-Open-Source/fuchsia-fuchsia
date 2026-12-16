// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//sdk/vx/vx_component` covering `ComponentContext`
//! startup retrieval, partial-failure handle hygiene, and ownership transfer.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use vx_component::{ComponentContext, SVC_DIR};
use vx_types::{ZX_HANDLE_INVALID, ZX_OK, ZxHandle, ZxStatus};
use vx_zx::Status;

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live: BTreeSet<ZxHandle>,
    startup_handles: BTreeMap<u32, ZxHandle>,
    ns_dirs: BTreeMap<String, ZxHandle>,
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
        self.next_handle = 100;
    }

    fn alloc(&mut self) -> ZxHandle {
        let h = self.next_handle;
        self.next_handle += 1;
        self.live.insert(h);
        h
    }
}

thread_local! {
    static KERNEL: RefCell<MockKernel> = RefCell::new(MockKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockKernel) -> R) -> R {
    KERNEL.with(|k| f(&mut k.borrow_mut()))
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if handle != ZX_HANDLE_INVALID {
            assert!(k.live.remove(&handle), "double-close or unknown handle {handle}");
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn __vx_take_startup_handle(info: u32) -> u32 {
    with_kernel(|k| k.startup_handles.remove(&info).unwrap_or(ZX_HANDLE_INVALID))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vx_take_namespace_dir(path_ptr: *const u8, path_len: usize) -> u32 {
    with_kernel(|k| {
        let slice = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
        let path = core::str::from_utf8(slice).unwrap_or("");
        k.ns_dirs.remove(path).unwrap_or(ZX_HANDLE_INVALID)
    })
}

fn dir_request_info() -> u32 {
    vx_component::client::HandleInfo::new(vx_component::client::HandleType::DirectoryRequest, 0)
        .as_raw()
}

#[test]
fn component_context_invalid_and_partial_startup_errors() {
    with_kernel(|k| k.reset());
    let inv = ComponentContext::invalid();
    assert!(inv.incoming().is_invalid());
    assert!(inv.outgoing().as_channel().is_invalid());
    drop(inv);

    // Missing outgoing directory leaves `/svc` intact in startup namespace.
    let svc_raw = with_kernel(|k| {
        let h = k.alloc();
        k.ns_dirs.insert(SVC_DIR.into(), h);
        h
    });
    assert!(ComponentContext::from_startup().err() == Some(Status::NOT_FOUND));
    with_kernel(|k| {
        assert_eq!(k.ns_dirs.get(SVC_DIR).copied(), Some(svc_raw));
        k.ns_dirs.clear();
        k.live.remove(&svc_raw);
    });

    // Missing `/svc` closes the already-taken outgoing handle via RAII.
    let out_raw = with_kernel(|k| {
        let h = k.alloc();
        k.startup_handles.insert(dir_request_info(), h);
        h
    });
    assert!(ComponentContext::from_startup().err() == Some(Status::NOT_FOUND));
    with_kernel(|k| {
        assert!(!k.live.contains(&out_raw), "outgoing must be closed when /svc is missing");
        assert!(k.live.is_empty());
    });
}

#[test]
fn component_context_ownership_transfers_leak_free() {
    with_kernel(|k| k.reset());

    let seed = || {
        with_kernel(|k| {
            let svc = k.alloc();
            let out = k.alloc();
            k.ns_dirs.insert(SVC_DIR.into(), svc);
            k.startup_handles.insert(dir_request_info(), out);
            (svc, out)
        })
    };

    // 1. take_incoming + drop closes remaining outgoing.
    let (svc1, out1) = seed();
    let mut ctx1 = ComponentContext::from_startup().ok().expect("ctx1");
    let inc1 = ctx1.take_incoming();
    assert_eq!(inc1.raw_handle(), svc1);
    assert!(ctx1.incoming().is_invalid());
    drop(ctx1);
    with_kernel(|k| {
        assert!(k.live.contains(&svc1));
        assert!(!k.live.contains(&out1));
    });
    drop(inc1);
    with_kernel(|k| assert!(k.live.is_empty()));

    // 2. into_parts preserves both handles without closing on ctx forget.
    let (svc2, out2) = seed();
    let ctx2 = ComponentContext::from_startup().ok().expect("ctx2");
    let (inc2, dir2) = ctx2.into_parts();
    assert_eq!(inc2.raw_handle(), svc2);
    assert_eq!(dir2.as_channel().raw_handle(), out2);
    with_kernel(|k| assert_eq!(k.live.len(), 2));
    drop((inc2, dir2));
    with_kernel(|k| assert!(k.live.is_empty()));

    // 3. into_outgoing drops incoming immediately and returns outgoing.
    let (svc3, out3) = seed();
    let ctx3 = ComponentContext::from_startup().ok().expect("ctx3");
    let dir3 = ctx3.into_outgoing();
    assert_eq!(dir3.as_channel().raw_handle(), out3);
    with_kernel(|k| {
        assert!(!k.live.contains(&svc3));
        assert!(k.live.contains(&out3));
    });
    drop(dir3);
    with_kernel(|k| assert!(k.live.is_empty()));

    // 4. into_channels transfers both channels cleanly.
    let (svc4, out4) = seed();
    let ctx4 = ComponentContext::from_startup().ok().expect("ctx4");
    let (inc4, ch4) = ctx4.into_channels();
    assert_eq!(inc4.raw_handle(), svc4);
    assert_eq!(ch4.raw_handle(), out4);
    drop((inc4, ch4));
    with_kernel(|k| assert!(k.live.is_empty()));
}
