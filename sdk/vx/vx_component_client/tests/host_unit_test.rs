// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//sdk/vx/vx_component_client` covering `IncomingSvc`
//! startup retrieval, service open validation, and `open_service_from_startup`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use fidl_fuchsia_io::{DirectoryRequest, Flags, decode_directory_request};
use vx_component_client::{IncomingSvc, OPEN_MAX_PROTO_LEN, SVC_DIR, open_service_from_startup};
use vx_types::{
    ZX_ERR_PEER_CLOSED, ZX_HANDLE_INVALID, ZX_OK, ZxHandle, ZxHandleDisposition, ZxStatus,
};
use vx_zx::{Channel, HandleInfo, HandleRef, ObjectType, Rights, Status};

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live: BTreeSet<ZxHandle>,
    ns_dirs: BTreeMap<String, ZxHandle>,
    sent: Vec<(ZxHandle, Vec<u8>, Vec<ZxHandle>)>,
    fail_write: Option<ZxStatus>,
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
pub unsafe extern "C" fn zx_handle_replace(
    handle: ZxHandle,
    _rights: u32,
    out: *mut ZxHandle,
) -> ZxStatus {
    unsafe { *out = handle };
    ZX_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_create(
    _options: u32,
    out0: *mut ZxHandle,
    out1: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        unsafe {
            *out0 = k.alloc();
            *out1 = k.alloc();
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_write(
    handle: ZxHandle,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *const ZxHandle,
    num_handles: u32,
) -> ZxStatus {
    with_kernel(|k| {
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec();
        let hs = unsafe { core::slice::from_raw_parts(handles, num_handles as usize) }.to_vec();
        if let Some(err) = k.fail_write.take() {
            for h in hs {
                k.live.remove(&h);
            }
            return err;
        }
        for &h in &hs {
            assert!(k.live.remove(&h));
        }
        k.sent.push((handle, data, hs));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_write_etc(
    handle: ZxHandle,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *mut ZxHandleDisposition,
    num_handles: u32,
) -> ZxStatus {
    with_kernel(|k| {
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec();
        let disps = unsafe { core::slice::from_raw_parts_mut(handles, num_handles as usize) };
        let mut hs = Vec::new();
        for d in disps {
            d.result = ZX_OK;
            assert!(k.live.remove(&d.handle));
            hs.push(d.handle);
        }
        if let Some(err) = k.fail_write.take() {
            return err;
        }
        k.sent.push((handle, data, hs));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(_port: ZxHandle, _options: u32, _key: u64) -> ZxStatus {
    ZX_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vx_take_namespace_dir(path_ptr: *const u8, path_len: usize) -> u32 {
    with_kernel(|k| {
        let slice = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
        let path = core::str::from_utf8(slice).unwrap_or("");
        k.ns_dirs.remove(path).unwrap_or(ZX_HANDLE_INVALID)
    })
}

#[test]
fn incoming_svc_invalid_and_from_startup() {
    with_kernel(|k| k.reset());
    let inv = IncomingSvc::invalid();
    assert!(inv.is_invalid());
    assert_eq!(inv.raw_handle(), ZX_HANDLE_INVALID);
    assert!(inv.open_service("fuchsia.examples.Echo").err() == Some(Status::INVALID_ARGS));
    drop(inv);

    assert!(IncomingSvc::from_startup().err() == Some(Status::NOT_FOUND));

    let svc_raw = with_kernel(|k| {
        let h = k.alloc();
        k.ns_dirs.insert(SVC_DIR.into(), h);
        h
    });
    let svc = IncomingSvc::from_startup().ok().expect("expected /svc");
    assert_eq!(svc.raw_handle(), svc_raw);
    assert!(IncomingSvc::from_startup().err() == Some(Status::NOT_FOUND));
    drop(svc);
    with_kernel(|k| assert!(k.live.is_empty()));
}

#[test]
fn incoming_svc_open_service_validation_and_wire_message() {
    with_kernel(|k| k.reset());
    let svc_raw = with_kernel(|k| k.alloc());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });

    assert!(svc.open_service("").err() == Some(Status::INVALID_ARGS));
    let overlong = "a".repeat(OPEN_MAX_PROTO_LEN + 1);
    assert!(svc.open_service(&overlong).err() == Some(Status::INVALID_ARGS));
    with_kernel(|k| assert!(k.sent.is_empty()));

    let client = svc.open_service("fuchsia.examples.Echo").ok().expect("open_service");
    let (bytes, srv_raw) = with_kernel(|k| {
        assert_eq!(k.sent.len(), 1);
        let (target, bytes, hs) = &k.sent[0];
        assert_eq!(*target, svc_raw);
        assert_eq!(hs.len(), 1);
        let srv_raw = hs[0];
        k.live.insert(srv_raw);
        (bytes.clone(), srv_raw)
    });
    let mut hinfos = [HandleInfo::new(
        unsafe { vx_zx::NullableHandle::from_raw(srv_raw) },
        ObjectType::CHANNEL,
        Rights::SAME_RIGHTS,
    )];
    match decode_directory_request(HandleRef::invalid(), &bytes, &mut hinfos) {
        Some(DirectoryRequest::Open { path, flags, .. }) => {
            assert_eq!(path, "fuchsia.examples.Echo");
            assert!(flags == Flags::PROTOCOL_SERVICE);
        }
        _ => panic!("expected Directory.Open"),
    }
    drop(hinfos);
    drop(client);

    with_kernel(|k| k.fail_write = Some(ZX_ERR_PEER_CLOSED));
    assert!(svc.open_service("fuchsia.examples.Echo").err() == Some(Status::PEER_CLOSED));
    drop(svc);
    with_kernel(|k| assert!(k.live.is_empty()));
}

#[test]
fn open_service_from_startup_takes_and_drops_svc() {
    with_kernel(|k| k.reset());
    assert!(open_service_from_startup("fuchsia.examples.Echo").err() == Some(Status::NOT_FOUND));

    let svc_raw = with_kernel(|k| {
        let h = k.alloc();
        k.ns_dirs.insert(SVC_DIR.into(), h);
        h
    });
    let client = open_service_from_startup("fuchsia.examples.Echo").ok().expect("open");
    with_kernel(|k| assert!(!k.live.contains(&svc_raw), "/svc must be dropped immediately"));
    drop(client);
    with_kernel(|k| assert!(k.live.is_empty()));
}
