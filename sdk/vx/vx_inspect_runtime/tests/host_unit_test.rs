// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//sdk/vx/vx_inspect_runtime` verifying
//! `InspectSink.Publish`, `Tree` / `TreeNameIterator` dispatch (including
//! `ListBlobChildNames` inline draining and oversized unknown flexible message
//! draining), and `HealthPublisher` ABA-safe port lifecycle.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use fidl_fuchsia_inspect::{TREE_OPEN_BLOB_CHILD_ORDINAL, TREE_OPEN_CHILD_ORDINAL};
use vx_async::{Executor, PacketAction, ReceiverSlot, decode_port_key, dispatch_slot_packet};
use vx_component_client::IncomingSvc;
use vx_component_server::{OutgoingDir, ServiceFs};
use vx_fidl::AlignedBuf;
use vx_fidl_async_client::AsyncProxy;
use vx_fidl_wire::{FIDL_ALLOC_PRESENT, FIDL_HANDLE_PRESENT, write_header};
use vx_inspect::{
    HealthNode, INSPECT_VMO_SIZE, NodeId, READONLY_VMO_RIGHTS, create_int, create_vmo_from_buffer,
    init_buffer,
};
use vx_inspect_runtime::{
    HealthPublisher, InspectSinkAsyncProxy, MAX_PENDING_TREE_ITERATORS, publish_new_tree,
    serve_empty_tree_name_iterator_once, serve_tree_once, serve_tree_once_or_defer,
    serve_tree_snapshot_once,
};
use vx_zx::sys::{
    ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_ERR_BAD_HANDLE, ZX_ERR_BUFFER_TOO_SMALL,
    ZX_ERR_CANCELED, ZX_ERR_SHOULD_WAIT, ZX_HANDLE_INVALID, ZX_OK, ZX_PKT_TYPE_SIGNAL_ONE,
    ZX_PROP_VMO_CONTENT_SIZE, ZxHandle, ZxHandleDisposition, ZxHandleInfo, ZxPortPacket, ZxRights,
    ZxSignals, ZxStatus,
};
use vx_zx::{Channel, Port, Rights, Signals, Status, ZX_CHANNEL_READ_MAY_DISCARD};

const MOCK_VMO_FROZEN: u64 = u64::MAX - 1;
const MOCK_INSPECT_SINK_PUBLISH_ORDINAL: u64 = 0x0f9c_eb1a_b8ec_6b4b;
const MOCK_TREE_GET_CONTENT_ORDINAL: u64 = 0x6ce0_c1e4_2f90_3b47;
const MOCK_TREE_LIST_CHILD_NAMES_ORDINAL: u64 = 0x577c_988a_8307_84a3;
const MOCK_TREE_LIST_BLOB_CHILD_NAMES_ORDINAL: u64 = 0x3641_ccaa_436d_6728;
const MOCK_TREE_NAME_ITERATOR_GET_NEXT_ORDINAL: u64 = 0x6a7d_7af5_a325_c8ac;
const MOCK_TREE_GET_CONTENT_REPLY_BYTES: usize = 56;
const MOCK_TREE_NAME_ITER_EMPTY_REPLY_BYTES: usize = 32;
const MOCK_FRAMEWORK_ERR_REPLY_BYTES: usize = 32;

#[derive(Default)]
struct MockChannelMsg {
    bytes: Vec<u8>,
    handles: Vec<(ZxHandle, u32, u32)>,
}

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live_handles: BTreeSet<ZxHandle>,
    handle_rights: BTreeMap<ZxHandle, ZxRights>,
    ns_dirs: BTreeMap<String, ZxHandle>,
    vmos: BTreeMap<ZxHandle, (Vec<u8>, u64)>,
    channel_tx: BTreeMap<ZxHandle, Vec<MockChannelMsg>>,
    channel_rx: BTreeMap<ZxHandle, VecDeque<MockChannelMsg>>,
    wait_async_log: Vec<(ZxHandle, ZxHandle, u64, ZxSignals, u32)>,
    cancel_key_log: Vec<(ZxHandle, u64)>,
    port_packets: VecDeque<Result<(u64, ZxSignals), ZxStatus>>,
    force_wait_async_err: Option<ZxStatus>,
}

impl MockKernel {
    fn alloc_handle(&mut self) -> ZxHandle {
        if self.next_handle == 0 {
            self.next_handle = 200;
        }
        let h = self.next_handle;
        self.next_handle += 1;
        self.live_handles.insert(h);
        h
    }
}

thread_local! {
    static KERNEL: RefCell<MockKernel> = RefCell::new(MockKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockKernel) -> R) -> R {
    KERNEL.with(|k| f(&mut k.borrow_mut()))
}

fn reset_kernel() {
    with_kernel(|k| *k = MockKernel::default());
}

fn ok<T>(r: Result<T, Status>) -> T {
    match r {
        Ok(v) => v,
        Err(st) => panic!("unexpected Status({})", st.into_raw()),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.remove(&handle), "double-close or unknown handle {handle}");
        k.handle_rights.remove(&handle);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_handle_replace(
    handle: ZxHandle,
    rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        if !k.live_handles.contains(&handle) {
            return ZX_ERR_BAD_HANDLE;
        }
        if rights != Rights::SAME_RIGHTS.bits() {
            k.handle_rights.insert(handle, rights);
        }
        unsafe { *out = handle };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_handle_duplicate(
    handle: ZxHandle,
    rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle));
        let dup = k.alloc_handle();
        if let Some(vmo) = k.vmos.get(&handle).cloned() {
            k.vmos.insert(dup, vmo);
        }
        k.handle_rights.insert(dup, rights);
        unsafe { *out = dup };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_vmo_create(size: u64, _options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        let h = k.alloc_handle();
        k.vmos.insert(h, (vec![0u8; size as usize], size));
        unsafe { *out = h };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_vmo_write(
    handle: ZxHandle,
    buf: *const u8,
    offset: u64,
    len: usize,
) -> ZxStatus {
    with_kernel(|k| {
        let (data, _) = k.vmos.get_mut(&handle).expect("live VMO");
        let src = unsafe { core::slice::from_raw_parts(buf, len) };
        data[offset as usize..offset as usize + len].copy_from_slice(src);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_object_set_property(
    handle: ZxHandle,
    property: u32,
    value: *const u8,
    size: usize,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle));
        if property == ZX_PROP_VMO_CONTENT_SIZE && size == 8 {
            let bytes = unsafe { core::slice::from_raw_parts(value, 8) };
            let sz = u64::from_le_bytes(bytes.try_into().unwrap());
            if let Some((_, csz)) = k.vmos.get_mut(&handle) {
                *csz = sz;
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_create(
    _options: u32,
    out0: *mut ZxHandle,
    out1: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        let h0 = k.alloc_handle();
        let h1 = k.alloc_handle();
        unsafe {
            *out0 = h0;
            *out1 = h1;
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
        assert!(k.live_handles.contains(&handle));
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec();
        let mut hs = Vec::new();
        for i in 0..num_handles as usize {
            let h = unsafe { *handles.add(i) };
            k.live_handles.remove(&h);
            let rights = k.handle_rights.remove(&h).unwrap_or(0);
            hs.push((h, 0, rights));
        }
        k.channel_tx.entry(handle).or_default().push(MockChannelMsg { bytes: data, handles: hs });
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
        assert!(k.live_handles.contains(&handle));
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec();
        let mut hs = Vec::new();
        for i in 0..num_handles as usize {
            let d = unsafe { &mut *handles.add(i) };
            assert!(k.live_handles.remove(&d.handle));
            let old_rights = k.handle_rights.remove(&d.handle).unwrap_or(0);
            let effective_rights =
                if d.rights == Rights::SAME_RIGHTS.bits() { old_rights } else { d.rights };
            hs.push((d.handle, d.type_, effective_rights));
            d.result = ZX_OK;
        }
        k.channel_tx.entry(handle).or_default().push(MockChannelMsg { bytes: data, handles: hs });
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_read(
    handle: ZxHandle,
    options: u32,
    bytes: *mut u8,
    handles: *mut ZxHandle,
    num_bytes: u32,
    num_handles: u32,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle));
        let queue = k.channel_rx.entry(handle).or_default();
        let Some(msg) = queue.pop_front() else {
            return ZX_ERR_SHOULD_WAIT;
        };
        if !actual_bytes.is_null() {
            unsafe { *actual_bytes = msg.bytes.len() as u32 };
        }
        if !actual_handles.is_null() {
            unsafe { *actual_handles = msg.handles.len() as u32 };
        }
        if msg.bytes.len() > num_bytes as usize || msg.handles.len() > num_handles as usize {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                let copy_len = msg.bytes.len().min(num_bytes as usize);
                if copy_len > 0 && !bytes.is_null() {
                    unsafe { core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, copy_len) };
                }
                for (h, _, _) in msg.handles {
                    k.live_handles.remove(&h);
                }
            } else {
                queue.push_front(msg);
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        if !msg.bytes.is_empty() && !bytes.is_null() {
            unsafe { core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len()) };
        }
        for (i, (h, _, _)) in msg.handles.iter().enumerate() {
            unsafe { *handles.add(i) = *h };
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_read_etc(
    handle: ZxHandle,
    options: u32,
    bytes: *mut u8,
    handles: *mut ZxHandleInfo,
    num_bytes: u32,
    num_handles: u32,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle));
        let queue = k.channel_rx.entry(handle).or_default();
        let Some(msg) = queue.pop_front() else {
            return ZX_ERR_SHOULD_WAIT;
        };
        if !actual_bytes.is_null() {
            unsafe { *actual_bytes = msg.bytes.len() as u32 };
        }
        if !actual_handles.is_null() {
            unsafe { *actual_handles = msg.handles.len() as u32 };
        }
        if msg.bytes.len() > num_bytes as usize || msg.handles.len() > num_handles as usize {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                let copy_len = msg.bytes.len().min(num_bytes as usize);
                if copy_len > 0 && !bytes.is_null() {
                    unsafe { core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, copy_len) };
                }
                for (h, _, _) in msg.handles {
                    k.live_handles.remove(&h);
                }
            } else {
                queue.push_front(msg);
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        unsafe {
            core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
            for (i, (h, ty, rights)) in msg.handles.iter().enumerate() {
                *handles.add(i) = ZxHandleInfo { handle: *h, ty: *ty, rights: *rights, unused: 0 };
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn __vx_take_startup_handle(_info: u32) -> u32 {
    ZX_HANDLE_INVALID
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vx_take_namespace_dir(path_ptr: *const u8, path_len: usize) -> u32 {
    with_kernel(|k| {
        let slice = unsafe { core::slice::from_raw_parts(path_ptr, path_len) };
        let path = core::str::from_utf8(slice).unwrap_or("");
        k.ns_dirs.remove(path).unwrap_or(ZX_HANDLE_INVALID)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_clock_get_monotonic() -> i64 {
    999_000
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_async(
    handle: ZxHandle,
    port: ZxHandle,
    key: u64,
    signals: ZxSignals,
    options: u32,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle), "wait_async on dead handle {handle}");
        assert!(k.live_handles.contains(&port), "wait_async on dead port {port}");
        k.wait_async_log.push((handle, port, key, signals, options));
        k.force_wait_async_err.unwrap_or(ZX_OK)
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(port: ZxHandle, _options: u32, key: u64) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&port), "port_cancel_key on dead port {port}");
        k.cancel_key_log.push((port, key));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_port_create(_options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        let h = k.alloc_handle();
        unsafe { *out = h };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_port_wait(
    port: ZxHandle,
    _deadline: i64,
    out: *mut ZxPortPacket,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&port), "port_wait on dead port {port}");
        match k.port_packets.pop_front() {
            Some(Ok((key, observed))) => {
                let resolved_key = if (key >> 16) == 0 {
                    k.wait_async_log
                        .iter()
                        .rev()
                        .find(|(_, p, wk, _, _)| *p == port && (*wk & 0xffff) == key)
                        .map(|(_, _, wk, _, _)| *wk)
                        .unwrap_or(key)
                } else {
                    key
                };
                if !out.is_null() {
                    let mut pkt: ZxPortPacket = unsafe { core::mem::zeroed() };
                    pkt.key = resolved_key;
                    pkt.pkt_type = ZX_PKT_TYPE_SIGNAL_ONE;
                    pkt.signal.observed = observed;
                    unsafe { *out = pkt };
                }
                ZX_OK
            }
            Some(Err(st)) => st,
            None => ZX_ERR_CANCELED,
        }
    })
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn push_list_names_req(tree_raw: ZxHandle, iter_raw: ZxHandle, ordinal: u64, is_flexible: bool) {
    let mut list_req = AlignedBuf::<24>::uninit();
    let lb = list_req.as_zeroed_mut();
    assert!(write_header(lb, 0, ordinal, is_flexible));
    lb[16..20].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    with_kernel(|k| {
        k.channel_rx.entry(tree_raw).or_default().push_back(MockChannelMsg {
            bytes: lb[..24].to_vec(),
            handles: vec![(iter_raw, 4, 0xf00e)],
        });
    });
}

fn push_iter_get_next(iter_raw: ZxHandle, txid: u32) {
    let mut get_next = AlignedBuf::<16>::uninit();
    let gb = get_next.as_zeroed_mut();
    assert!(write_header(gb, txid, MOCK_TREE_NAME_ITERATOR_GET_NEXT_ORDINAL, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(iter_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: gb[..16].to_vec(), handles: vec![] });
    });
}

#[test]
fn test_inspect_sink_publish_and_tree_get_content() {
    reset_kernel();
    let sink_raw = with_kernel(|k| k.alloc_handle());
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));
    let mut health = ok(HealthNode::create(&mut state, &mut buf, NodeId::ROOT, 777));
    ok(health.set_ok(&mut state, &mut buf));

    let vmo = ok(create_vmo_from_buffer(&buf));
    let sink = InspectSinkAsyncProxy::from_channel(unsafe { Channel::from_raw(sink_raw) });
    let tree_server = ok(publish_new_tree(&sink, Some("root")));

    // Verify exact 128-byte max name fits and 129-byte name returns OUT_OF_RANGE without leaking.
    let max_name = "n".repeat(128);
    let max_tree = ok(publish_new_tree(&sink, Some(&max_name)));
    drop(max_tree);
    let over_name = "n".repeat(129);
    assert!(publish_new_tree(&sink, Some(&over_name)).err() == Some(Status::OUT_OF_RANGE));

    with_kernel(|k| {
        let msgs = &k.channel_tx[&sink_raw];
        assert_eq!(msgs.len(), 2);
        let m = &msgs[0];
        assert_eq!(m.bytes.len(), 72);
        assert_eq!(read_u64(&m.bytes, 8), MOCK_INSPECT_SINK_PUBLISH_ORDINAL);
        assert_eq!(read_u64(&m.bytes, 16), 2);
        assert_eq!(read_u64(&m.bytes, 32), 0x0001_0001_FFFF_FFFF);
        assert_eq!(read_u64(&m.bytes, 40), 24);
        assert_eq!(read_u64(&m.bytes, 48), 4);
        assert_eq!(&m.bytes[64..72], b"root\0\0\0\0");
        assert_eq!(m.handles.len(), 1);
    });

    let mut req = AlignedBuf::<16>::uninit();
    let req_bytes = req.as_zeroed_mut();
    assert!(write_header(req_bytes, 9, MOCK_TREE_GET_CONTENT_ORDINAL, false));
    let tree_raw = tree_server.raw_handle();
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: req_bytes[..16].to_vec(), handles: vec![] });
    });

    assert!(serve_tree_once(&tree_server, &vmo, INSPECT_VMO_SIZE as u64) == Ok(true));
    assert!(serve_tree_once(&tree_server, &vmo, INSPECT_VMO_SIZE as u64) == Ok(false));

    let expected_ro_rights =
        Rights::BASIC.union(Rights::READ).union(Rights::MAP).union(Rights::GET_PROPERTY).bits();
    with_kernel(|k| {
        let replies = &k.channel_tx[&tree_raw];
        assert_eq!(replies.len(), 1);
        let r = &replies[0];
        assert_eq!(r.bytes.len(), MOCK_TREE_GET_CONTENT_REPLY_BYTES);
        assert_eq!(read_u32(&r.bytes, 0), 9);
        assert_eq!(read_u64(&r.bytes, 8), MOCK_TREE_GET_CONTENT_ORDINAL);
        assert_eq!(read_u64(&r.bytes, 48), INSPECT_VMO_SIZE as u64);
        assert_eq!(r.handles.len(), 1);
        assert_eq!(r.handles[0].2, expected_ro_rights);
    });

    drop(tree_server);
    drop(sink);
    drop(vmo);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked"));
}

#[test]
fn test_tree_snapshot_frozen_list_children_and_open_protocol() {
    reset_kernel();
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));
    let _ = ok(create_int(&mut state, &mut buf, NodeId::ROOT, "k", 99));

    let tree_raw = with_kernel(|k| k.alloc_handle());
    let tree_server = unsafe { Channel::from_raw(tree_raw) };

    // 1. Frozen snapshot GetContent.
    let mut req = AlignedBuf::<16>::uninit();
    let rb = req.as_zeroed_mut();
    assert!(write_header(rb, 11, MOCK_TREE_GET_CONTENT_ORDINAL, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: rb[..16].to_vec(), handles: vec![] });
    });
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Ok(true));
    with_kernel(|k| {
        let r = &k.channel_tx[&tree_raw][0];
        assert_eq!(r.handles.len(), 1);
        let snap_vmo = r.handles[0].0;
        let (vmo_bytes, csz) = &k.vmos[&snap_vmo];
        assert_eq!(*csz, INSPECT_VMO_SIZE as u64);
        assert_eq!(read_u64(vmo_bytes, 8), MOCK_VMO_FROZEN);
    });

    // 2. ListChildNames with queued GetNext -> replies empty vector cleanly.
    let iter_raw = with_kernel(|k| k.alloc_handle());
    push_iter_get_next(iter_raw, 5);
    push_list_names_req(tree_raw, iter_raw, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Ok(true));
    with_kernel(|k| {
        let iter_replies = &k.channel_tx[&iter_raw];
        assert_eq!(iter_replies.len(), 1);
        assert_eq!(iter_replies[0].bytes.len(), MOCK_TREE_NAME_ITER_EMPTY_REPLY_BYTES);
        assert_eq!(read_u32(&iter_replies[0].bytes, 0), 5);
        assert_eq!(read_u64(&iter_replies[0].bytes, 16), 0);
    });

    // 3. ListBlobChildNames with `defer == false` and queued GetNext also drains inline.
    let blob_iter_raw = with_kernel(|k| k.alloc_handle());
    push_iter_get_next(blob_iter_raw, 6);
    push_list_names_req(tree_raw, blob_iter_raw, MOCK_TREE_LIST_BLOB_CHILD_NAMES_ORDINAL, true);
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Ok(true));
    with_kernel(|k| {
        assert!(!k.live_handles.contains(&blob_iter_raw));
        let iter_replies = &k.channel_tx[&blob_iter_raw];
        assert_eq!(iter_replies.len(), 1);
        assert_eq!(read_u32(&iter_replies[0].bytes, 0), 6);
        assert_eq!(read_u64(&iter_replies[0].bytes, 16), 0);
    });

    // 4. Unknown flexible two-way method -> replies FrameworkErr::UnknownMethod (-2).
    let mut unk_flex = AlignedBuf::<16>::uninit();
    let ub = unk_flex.as_zeroed_mut();
    assert!(write_header(ub, 77, 0x1234_5678_9ABC_DEF0, true));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: ub[..16].to_vec(), handles: vec![] });
    });
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Ok(true));
    with_kernel(|k| {
        let r = k.channel_tx[&tree_raw].last().unwrap();
        assert_eq!(r.bytes.len(), MOCK_FRAMEWORK_ERR_REPLY_BYTES);
        assert_eq!(read_u32(&r.bytes, 0), 77);
        assert_eq!(read_u64(&r.bytes, 8), 0x1234_5678_9ABC_DEF0);
        assert_eq!(read_u64(&r.bytes, 16), 3);
        assert_eq!(read_u64(&r.bytes, 24), 0x0001_0000_FFFF_FFFE);
    });

    // 5. Oversized unknown flexible two-way method -> drained and replies UnknownMethod without leaking.
    let mut big_flex = vec![0u8; 256];
    assert!(write_header(&mut big_flex, 78, 0x2234_5678_9ABC_DEF1, true));
    let stray = with_kernel(|k| k.alloc_handle());
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: big_flex, handles: vec![(stray, 4, 0)] });
    });
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Ok(true));
    with_kernel(|k| {
        assert!(!k.live_handles.contains(&stray));
        let r = k.channel_tx[&tree_raw].last().unwrap();
        assert_eq!(read_u32(&r.bytes, 0), 78);
        assert_eq!(read_u64(&r.bytes, 8), 0x2234_5678_9ABC_DEF1);
    });

    // 6. Unknown strict method -> returns Err(Status::NOT_SUPPORTED).
    let mut unk_strict = AlignedBuf::<16>::uninit();
    let sb = unk_strict.as_zeroed_mut();
    assert!(write_header(sb, 88, 0x1111_2222_3333_4444, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: sb[..16].to_vec(), handles: vec![] });
    });
    assert!(serve_tree_snapshot_once(&tree_server, &buf) == Err(Status::NOT_SUPPORTED));

    drop(tree_server);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked"));
}

#[test]
fn test_serve_tree_once_or_defer_non_pipelined_list_child_and_blob_names() {
    reset_kernel();
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let _ = ok(init_buffer(&mut buf));
    let vmo = ok(create_vmo_from_buffer(&buf));
    let tree_raw = with_kernel(|k| k.alloc_handle());
    let tree_server = unsafe { Channel::from_raw(tree_raw) };

    let iter1_raw = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, iter1_raw, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    let deferred1 = ok(serve_tree_once_or_defer(&tree_server, &vmo, INSPECT_VMO_SIZE as u64))
        .expect("non-pipelined ListChildNames must defer iterator");
    assert_eq!(deferred1.raw_handle(), iter1_raw);

    push_iter_get_next(iter1_raw, 17);
    assert!(serve_empty_tree_name_iterator_once(&deferred1) == Ok(true));
    with_kernel(|k| {
        let replies = &k.channel_tx[&iter1_raw];
        assert_eq!(replies.len(), 1);
        assert_eq!(read_u32(&replies[0].bytes, 0), 17);
        assert_eq!(read_u64(&replies[0].bytes, 16), 0);
    });
    drop(deferred1);

    let iter2_raw = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, iter2_raw, MOCK_TREE_LIST_BLOB_CHILD_NAMES_ORDINAL, true);
    let deferred2 = ok(serve_tree_once_or_defer(&tree_server, &vmo, INSPECT_VMO_SIZE as u64))
        .expect("non-pipelined ListBlobChildNames must defer iterator");
    assert_eq!(deferred2.raw_handle(), iter2_raw);

    push_iter_get_next(iter2_raw, 23);
    assert!(serve_empty_tree_name_iterator_once(&deferred2) == Ok(true));
    drop(deferred2);

    // Pipelined `ListBlobChildNames` with `defer == true` and `defer == false` both answer inline.
    for (txid, defer) in [(31, true), (32, false)] {
        let iter_raw = with_kernel(|k| k.alloc_handle());
        push_iter_get_next(iter_raw, txid);
        push_list_names_req(tree_raw, iter_raw, MOCK_TREE_LIST_BLOB_CHILD_NAMES_ORDINAL, true);
        if defer {
            assert!(
                ok(serve_tree_once_or_defer(&tree_server, &vmo, INSPECT_VMO_SIZE as u64)).is_none()
            );
        } else {
            assert!(serve_tree_once(&tree_server, &vmo, INSPECT_VMO_SIZE as u64) == Ok(true));
        }
        with_kernel(|k| {
            assert!(!k.live_handles.contains(&iter_raw));
            assert_eq!(k.channel_tx[&iter_raw].len(), 1);
            assert_eq!(read_u32(&k.channel_tx[&iter_raw][0].bytes, 0), txid);
        });
    }

    assert!(ok(serve_tree_once_or_defer(&tree_server, &vmo, INSPECT_VMO_SIZE as u64)).is_none());

    drop(tree_server);
    drop(vmo);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked"));
}

#[test]
fn test_health_publisher_publish_and_serve_once() {
    reset_kernel();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
    let mut publisher = HealthPublisher::publish_ok_now_at(&svc);
    drop(svc);

    let tree_raw = publisher.tree().expect("published Tree server expected").raw_handle();
    let vmo_raw = publisher.vmo().expect("backing Health VMO expected").raw_handle();
    with_kernel(|k| {
        assert_eq!(k.channel_tx[&svc_raw].len(), 1);
        assert_eq!(k.vmos[&vmo_raw].1, INSPECT_VMO_SIZE as u64);
    });

    let mut req = AlignedBuf::<16>::uninit();
    let req_bytes = req.as_zeroed_mut();
    assert!(write_header(req_bytes, 42, MOCK_TREE_GET_CONTENT_ORDINAL, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: req_bytes[..16].to_vec(), handles: vec![] });
    });

    assert!(publisher.serve_once());
    assert!(publisher.serve_once());
    with_kernel(|k| {
        assert_eq!(k.channel_tx[&tree_raw].len(), 1);
        assert_eq!(read_u32(&k.channel_tx[&tree_raw][0].bytes, 0), 42);
    });

    let mut bad = AlignedBuf::<16>::uninit();
    let bad_bytes = bad.as_zeroed_mut();
    assert!(write_header(bad_bytes, 99, 0x1111_2222_3333_4444, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: bad_bytes[..16].to_vec(), handles: vec![] });
    });
    assert!(!publisher.serve_once());
    assert!(publisher.tree().is_none());

    drop(publisher);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked"));
}

#[test]
fn test_health_publisher_on_port_event_aba_safe_and_cleanup() {
    assert_eq!(MAX_PENDING_TREE_ITERATORS, 4);
    assert_eq!(core::mem::size_of::<HealthPublisher>(), 144);
    assert_eq!(core::mem::align_of::<HealthPublisher>(), 8);

    reset_kernel();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
    let mut publisher = HealthPublisher::publish_ok_now_at(&svc);
    drop(svc);

    let port_raw = with_kernel(|k| k.alloc_handle());
    let port = unsafe { Port::from_raw(port_raw) };
    let tree_raw = publisher.tree().expect("published Tree server expected").raw_handle();
    let tree_key: u64 = 0x42;
    let iter_key_base: usize = 0x100;

    // 1. Non-pipelined ListChildNames parks slot 0 with ABA-safe generation key and re-arms Tree.
    let iter1_raw = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, iter1_raw, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    publisher.on_port_event(&port, tree_key, iter_key_base, tree_key, Signals::CHANNEL_READABLE);
    let iter1_key = with_kernel(|k| {
        assert!(k.live_handles.contains(&iter1_raw));
        assert_eq!(k.wait_async_log.len(), 2);
        assert_eq!(k.wait_async_log[0].0, iter1_raw);
        let key = k.wait_async_log[0].2;
        let (gen1, idx1) = decode_port_key(key);
        assert_ne!(gen1, 0);
        assert_eq!(idx1, iter_key_base);
        assert_eq!(k.wait_async_log[1].0, tree_raw);
        assert_eq!(k.wait_async_log[1].2, tree_key);
        k.wait_async_log.clear();
        key
    });

    // 2. Spurious CHANNEL_READABLE (SHOULD_WAIT) re-arms slot 0 with the same generation key.
    publisher.on_port_event(&port, tree_key, iter_key_base, iter1_key, Signals::CHANNEL_READABLE);
    with_kernel(|k| {
        assert!(k.live_handles.contains(&iter1_raw));
        assert_eq!(k.wait_async_log.len(), 1);
        assert_eq!(k.wait_async_log[0].0, iter1_raw);
        assert_eq!(k.wait_async_log[0].2, iter1_key);
        k.wait_async_log.clear();
    });

    // 3. GetNext replies empty and closes/clears slot 0.
    push_iter_get_next(iter1_raw, 55);
    publisher.on_port_event(&port, tree_key, iter_key_base, iter1_key, Signals::CHANNEL_READABLE);
    with_kernel(|k| {
        assert!(!k.live_handles.contains(&iter1_raw));
        assert!(k.wait_async_log.is_empty());
        assert_eq!(k.channel_tx[&iter1_raw].len(), 1);
        assert_eq!(read_u32(&k.channel_tx[&iter1_raw][0].bytes, 0), 55);
    });

    // 4. Reusing slot 0 gets a strictly newer generation; stale `iter1_key` is rejected!
    let iter2_raw = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, iter2_raw, MOCK_TREE_LIST_BLOB_CHILD_NAMES_ORDINAL, true);
    publisher.on_port_event(&port, tree_key, iter_key_base, tree_key, Signals::CHANNEL_READABLE);
    let iter2_key = with_kernel(|k| {
        let key = k.wait_async_log[0].2;
        assert_ne!(key, iter1_key);
        assert_eq!(decode_port_key(key).1, iter_key_base);
        k.wait_async_log.clear();
        key
    });
    assert!(!publisher.on_iter_event(
        &port,
        iter_key_base,
        iter1_key,
        Signals::CHANNEL_PEER_CLOSED
    ));
    with_kernel(|k| assert!(k.live_handles.contains(&iter2_raw), "stale packet must be ignored"));

    assert!(publisher.on_iter_event(&port, iter_key_base, iter2_key, Signals::CHANNEL_PEER_CLOSED));
    with_kernel(|k| assert!(!k.live_handles.contains(&iter2_raw)));

    // 5. Reject/drop incoming 5th iterator when all 4 slots are full without disturbing slots 0..3.
    let mut parked = [0u32; 4];
    for slot in &mut parked {
        let h = with_kernel(|k| k.alloc_handle());
        *slot = h;
        push_list_names_req(tree_raw, h, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
        publisher.on_port_event(
            &port,
            tree_key,
            iter_key_base,
            tree_key,
            Signals::CHANNEL_READABLE,
        );
    }
    with_kernel(|k| k.wait_async_log.clear());
    let fifth_h = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, fifth_h, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    publisher.on_port_event(&port, tree_key, iter_key_base, tree_key, Signals::CHANNEL_READABLE);
    with_kernel(|k| {
        assert!(!k.live_handles.contains(&fifth_h));
        for h in &parked {
            assert!(k.live_handles.contains(h));
        }
        assert_eq!(k.wait_async_log.len(), 1);
        assert_eq!(k.wait_async_log[0].0, tree_raw);
    });

    // 6. `wait_async` failure on Tree re-arm closes `tree`.
    with_kernel(|k| k.force_wait_async_err = Some(ZX_ERR_BAD_HANDLE));
    publisher.on_port_event(&port, tree_key, iter_key_base, tree_key, Signals::CHANNEL_READABLE);
    assert!(publisher.tree().is_none());
    with_kernel(|k| k.force_wait_async_err = None);

    // 7. Out-of-range and zero-generation keys are harmless no-ops.
    assert!(!publisher.on_iter_event(&port, iter_key_base, 0, Signals::CHANNEL_READABLE));
    assert!(!publisher.on_iter_event(
        &port,
        iter_key_base,
        (1u64 << 16) | (iter_key_base as u64 + 9),
        Signals::CHANNEL_READABLE,
    ));

    // 8. `close_tree` and `init_empty` remain clean and idempotent.
    publisher.close_tree();
    publisher.init_empty();
    publisher.init_empty();
    assert!(!publisher.has_channel());
    assert_eq!(publisher.channel_handle(), None);
    assert!(publisher.vmo().is_none());

    drop(publisher);
    drop(port);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked: {:?}", k.live_handles));
}

#[test]
fn test_tree_long_open_child_names_snapshot_rights_and_port_reset_aba() {
    reset_kernel();
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));
    let mut health = ok(HealthNode::create(&mut state, &mut buf, NodeId::ROOT, 1));
    ok(health.set_ok(&mut state, &mut buf));
    let vmo = ok(create_vmo_from_buffer(&buf));

    let tree_raw = with_kernel(|k| k.alloc_handle());
    let tree = unsafe { Channel::from_raw(tree_raw) };

    // Long `OpenChild` name (> 24 bytes) must fit in `TREE_RX_BUF_BYTES` and close child cleanly.
    let long_name = "c".repeat(64);
    let child_raw = with_kernel(|k| k.alloc_handle());
    let mut open_child = AlignedBuf::<128>::uninit();
    let oc = open_child.as_zeroed_mut();
    assert!(write_header(&mut oc[..16], 0, TREE_OPEN_CHILD_ORDINAL, false));
    oc[16..24].copy_from_slice(&(long_name.len() as u64).to_le_bytes());
    oc[24..32].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    oc[32..36].copy_from_slice(&FIDL_HANDLE_PRESENT.to_le_bytes());
    oc[40..40 + long_name.len()].copy_from_slice(long_name.as_bytes());
    with_kernel(|k| {
        k.channel_rx.entry(tree_raw).or_default().push_back(MockChannelMsg {
            bytes: oc[..40 + long_name.len()].to_vec(),
            handles: vec![(child_raw, 4, 0xf00e)],
        });
    });
    assert!(serve_tree_once(&tree, &vmo, INSPECT_VMO_SIZE as u64) == Ok(true));
    with_kernel(|k| assert!(!k.live_handles.contains(&child_raw)));

    // Long `OpenBlobChild` name (> 32 bytes) replies with `Status::NOT_FOUND` (result err).
    let blob_name = "b".repeat(80);
    let mut open_blob = AlignedBuf::<128>::uninit();
    let ob = open_blob.as_zeroed_mut();
    assert!(write_header(&mut ob[..16], 77, TREE_OPEN_BLOB_CHILD_ORDINAL, true));
    ob[16..24].copy_from_slice(&(blob_name.len() as u64).to_le_bytes());
    ob[24..32].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    ob[32..32 + blob_name.len()].copy_from_slice(blob_name.as_bytes());
    with_kernel(|k| {
        k.channel_rx.entry(tree_raw).or_default().push_back(MockChannelMsg {
            bytes: ob[..32 + blob_name.len()].to_vec(),
            handles: vec![],
        });
    });
    assert!(serve_tree_once(&tree, &vmo, INSPECT_VMO_SIZE as u64) == Ok(true));
    with_kernel(|k| {
        let reply = k.channel_tx[&tree_raw].last().expect("OpenBlobChild reply");
        assert_eq!(read_u32(&reply.bytes, 0), 77);
        assert_eq!(read_u64(&reply.bytes, 16), 2); // union err variant
        let err_raw = i32::from_le_bytes(reply.bytes[24..28].try_into().unwrap());
        assert_eq!(err_raw, Status::NOT_FOUND.into_raw());
    });

    // `serve_tree_snapshot_once` restricts the frozen VMO to `READONLY_VMO_RIGHTS`.
    let mut get_req = AlignedBuf::<16>::uninit();
    let gb = get_req.as_zeroed_mut();
    assert!(write_header(gb, 88, MOCK_TREE_GET_CONTENT_ORDINAL, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: gb.to_vec(), handles: vec![] });
    });
    assert!(serve_tree_snapshot_once(&tree, &buf) == Ok(true));
    with_kernel(|k| {
        let reply = k.channel_tx[&tree_raw].last().expect("GetContent snapshot reply");
        assert_eq!(reply.handles[0].2, READONLY_VMO_RIGHTS.bits());
    });
    drop(tree);
    drop(vmo);

    // `publish_ok_at_with_buf` validates `buf` before opening `InspectSink`.
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
    let mut publisher = HealthPublisher::empty();
    let mut short = [0u8; 32];
    assert!(
        HealthPublisher::publish_ok_at_with_buf(&svc, &mut short, 10, &mut publisher)
            == Err(Status::INVALID_ARGS)
    );
    with_kernel(|k| assert!(!k.channel_tx.contains_key(&svc_raw)));

    // `init_empty` preserves/advances parked iterator slot generations across re-publish (ABA-safe),
    // and `close_on_port` cancels `tree_key` and `iter_key_base + slot`.
    let port_raw = with_kernel(|k| k.alloc_handle());
    let port = unsafe { Port::from_raw(port_raw) };
    let tree_key: u64 = 0x55;
    let iter_key_base: usize = 0x200;
    ok(HealthPublisher::publish_ok_at_with_buf(&svc, &mut buf, 10, &mut publisher));
    let t1 = publisher.channel_handle().unwrap();
    let i1 = with_kernel(|k| k.alloc_handle());
    push_list_names_req(t1, i1, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    with_kernel(|k| k.wait_async_log.clear());
    assert!(publisher.serve_tree_on_port(&port, iter_key_base));
    let key1 = with_kernel(|k| k.wait_async_log[0].2);

    publisher.init_empty();
    ok(HealthPublisher::publish_ok_at_with_buf(&svc, &mut buf, 20, &mut publisher));
    let t2 = publisher.channel_handle().unwrap();
    let i2 = with_kernel(|k| k.alloc_handle());
    push_list_names_req(t2, i2, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    with_kernel(|k| k.wait_async_log.clear());
    assert!(publisher.serve_tree_on_port(&port, iter_key_base));
    let key2 = with_kernel(|k| k.wait_async_log[0].2);
    assert_ne!(key1, key2, "init_empty must not reset slot generation to 0");
    assert!(!publisher.on_iter_event(&port, iter_key_base, key1, Signals::CHANNEL_PEER_CLOSED));
    with_kernel(|k| assert!(k.live_handles.contains(&i2)));

    with_kernel(|k| k.cancel_key_log.clear());
    publisher.close_on_port(&port, tree_key, iter_key_base);
    with_kernel(|k| {
        assert!(k.cancel_key_log.contains(&(port_raw, tree_key)));
        assert!(k.cancel_key_log.contains(&(port_raw, key2)));
        // Drop mock server-side channel ends pushed via `svc` Open/Publish.
        k.channel_tx.clear();
        k.live_handles.retain(|h| *h == svc_raw || *h == port_raw);
    });
    drop(publisher);
    drop(port);
    drop(svc);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked: {:?}", k.live_handles));
}

#[test]
fn test_health_publisher_init_ok_and_serve_channel() {
    reset_kernel();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });

    // Empty publisher has no channel and rejects `serve_channel` with `BAD_STATE`.
    let mut empty = HealthPublisher::EMPTY;
    assert!(empty.take_tree().is_none());
    let dummy_raw = with_kernel(|k| k.alloc_handle());
    let dummy = unsafe { Channel::from_raw(dummy_raw) };
    assert!(matches!(empty.serve_channel(&dummy), Err(st) if st == Status::BAD_STATE));
    drop(dummy);
    drop(empty);

    // `init_ok_at`, `init_ok_now_at`, and `publish_ok_at` populate channel + VMO.
    let mut publisher = HealthPublisher::EMPTY;
    ok(publisher.init_ok_at(&svc, 123_456));
    assert!(publisher.has_channel());
    assert!(publisher.vmo().is_some());

    publisher.init_ok_now_at(&svc);
    assert!(publisher.has_channel());
    assert!(publisher.vmo().is_some());

    let published = ok(HealthPublisher::publish_ok_at(&svc, 654_321));
    assert!(published.has_channel());
    drop(published);

    // `take_tree` detaches the server channel while retaining the VMO for `serve_channel`.
    let tree = publisher.take_tree().expect("expected Tree server channel");
    let tree_raw = tree.raw_handle();
    assert!(!publisher.has_channel());
    assert!(publisher.take_tree().is_none());
    assert!(publisher.vmo().is_some());

    let mut get_req = AlignedBuf::<16>::uninit();
    let gb = get_req.as_zeroed_mut();
    assert!(write_header(gb, 7, MOCK_TREE_GET_CONTENT_ORDINAL, false));
    with_kernel(|k| {
        k.channel_rx
            .entry(tree_raw)
            .or_default()
            .push_back(MockChannelMsg { bytes: gb.to_vec(), handles: vec![] });
    });
    assert!(ok(publisher.serve_channel(&tree)).is_none());
    with_kernel(|k| {
        let reply = k.channel_tx[&tree_raw].last().expect("GetContent reply");
        assert_eq!(reply.bytes.len(), MOCK_TREE_GET_CONTENT_REPLY_BYTES);
        assert_eq!(reply.handles[0].2, READONLY_VMO_RIGHTS.bits());
    });

    // Deferred `TreeNameIterator` is returned to the caller as an owned `Handle`.
    let iter_raw = with_kernel(|k| k.alloc_handle());
    push_list_names_req(tree_raw, iter_raw, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
    let iter_handle = ok(publisher.serve_channel(&tree)).expect("expected deferred iterator");
    assert_eq!(iter_handle.raw_handle(), iter_raw);
    let iter_chan = unsafe { Channel::from_raw(iter_handle.into_raw()) };
    push_iter_get_next(iter_raw, 9);
    assert!(ok(serve_empty_tree_name_iterator_once(&iter_chan)));
    drop(iter_chan);

    drop(tree);
    drop(publisher);
    drop(svc);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked: {:?}", k.live_handles));
}

#[test]
fn test_health_publisher_register_on_executor() {
    reset_kernel();
    assert_eq!(HealthPublisher::SLOTS, 1 + MAX_PENDING_TREE_ITERATORS);
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });

    // Inactive publisher returns `Ok(None)`.
    {
        let mut empty = HealthPublisher::EMPTY;
        let port = unsafe { Port::from_raw(with_kernel(|k| k.alloc_handle())) };
        let mut slots = [const { ReceiverSlot::EMPTY }; 2];
        let mut exec = Executor::from_parts(port, &mut slots);
        assert_eq!(ok(unsafe { empty.register_on(&mut exec) }), None);
    }

    // Zero-slot executor returns `Err(NO_RESOURCES)` without leaking the taken `Tree`.
    {
        let mut publisher = HealthPublisher::EMPTY;
        ok(publisher.init_ok_at(&svc, 1));
        let tree_raw = publisher.channel_handle().expect("tree");
        let port = unsafe { Port::from_raw(with_kernel(|k| k.alloc_handle())) };
        let mut exec = Executor::from_parts(port, &mut []);
        assert!(matches!(
            unsafe { publisher.register_on(&mut exec) },
            Err(st) if st == Status::NO_RESOURCES
        ));
        assert!(!publisher.has_channel());
        assert!(publisher.vmo().is_some());
        with_kernel(|k| assert!(!k.live_handles.contains(&tree_raw)));
    }

    // Multi-slot executor serves `GetContent`, ignores aliased handles, parks up to
    // `MAX_PENDING_TREE_ITERATORS` deferred iterators, drops excess iterators, and
    // cleans up all remaining handles when `exec` and `publisher` drop.
    {
        let mut publisher = HealthPublisher::EMPTY;
        ok(publisher.init_ok_at(&svc, 42));
        let tree_raw = publisher.channel_handle().expect("tree");

        let port_raw = with_kernel(|k| k.alloc_handle());
        let port = unsafe { Port::from_raw(port_raw) };
        let mut slots = [const { ReceiverSlot::EMPTY }; MAX_PENDING_TREE_ITERATORS + 4];
        let mut exec = Executor::from_parts(port, &mut slots);
        with_kernel(|k| k.wait_async_log.clear());
        let tree_idx = ok(unsafe { publisher.register_on(&mut exec) }).expect("slot index");
        assert_eq!(tree_idx, 0);
        assert!(!publisher.has_channel());
        assert!(publisher.vmo().is_some());
        let tree_key = with_kernel(|k| {
            assert_eq!(k.wait_async_log.len(), 1);
            assert_eq!(k.wait_async_log[0].0, tree_raw);
            let key = k.wait_async_log[0].2;
            k.wait_async_log.clear();
            key
        });
        let port_ref = core::mem::ManuallyDrop::new(unsafe { Port::from_raw(port_raw) });

        // `GetContent` replies with read-only duplicated VMO and re-arms `Tree`.
        let mut get_req = AlignedBuf::<16>::uninit();
        let gb = get_req.as_zeroed_mut();
        assert!(write_header(gb, 11, MOCK_TREE_GET_CONTENT_ORDINAL, false));
        with_kernel(|k| {
            k.channel_rx
                .entry(tree_raw)
                .or_default()
                .push_back(MockChannelMsg { bytes: gb.to_vec(), handles: vec![] });
        });
        assert!(
            dispatch_slot_packet(&port_ref, exec.slots(), tree_key, Signals::CHANNEL_READABLE)
                == Some(PacketAction::Rearm)
        );
        with_kernel(|k| {
            let reply = k.channel_tx[&tree_raw].last().expect("GetContent reply");
            assert_eq!(reply.handles[0].2, READONLY_VMO_RIGHTS.bits());
            k.wait_async_log.clear();
        });

        // Forged handles aliasing `port` or `tree` are forgotten without closing.
        for aliased in [port_raw, tree_raw] {
            push_list_names_req(tree_raw, aliased, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
            assert!(
                dispatch_slot_packet(&port_ref, exec.slots(), tree_key, Signals::CHANNEL_READABLE)
                    == Some(PacketAction::Rearm)
            );
            with_kernel(|k| {
                assert!(k.live_handles.contains(&port_raw));
                assert!(k.live_handles.contains(&tree_raw));
                k.wait_async_log.clear();
            });
        }

        // Park `MAX_PENDING_TREE_ITERATORS` deferred iterators directly in `exec`'s slots.
        let mut iter_raws = Vec::new();
        let mut iter_keys = Vec::new();
        for _ in 0..MAX_PENDING_TREE_ITERATORS {
            let iter_raw = with_kernel(|k| k.alloc_handle());
            push_list_names_req(tree_raw, iter_raw, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
            assert!(
                dispatch_slot_packet(&port_ref, exec.slots(), tree_key, Signals::CHANNEL_READABLE)
                    == Some(PacketAction::Rearm)
            );
            let iter_key = with_kernel(|k| {
                assert!(k.live_handles.contains(&iter_raw));
                let entry = k
                    .wait_async_log
                    .iter()
                    .find(|(h, _, _, _, _)| *h == iter_raw)
                    .expect("iterator wait_async");
                let key = entry.2;
                k.wait_async_log.clear();
                key
            });
            iter_raws.push(iter_raw);
            iter_keys.push(iter_key);
        }

        // Excess iterator beyond `MAX_PENDING_TREE_ITERATORS` is closed immediately.
        let extra_iter = with_kernel(|k| k.alloc_handle());
        push_list_names_req(tree_raw, extra_iter, MOCK_TREE_LIST_CHILD_NAMES_ORDINAL, false);
        assert!(
            dispatch_slot_packet(&port_ref, exec.slots(), tree_key, Signals::CHANNEL_READABLE)
                == Some(PacketAction::Rearm)
        );
        with_kernel(|k| assert!(!k.live_handles.contains(&extra_iter)));

        // Serve one parked iterator via `dispatch_slot_packet` and verify it closes.
        push_iter_get_next(iter_raws[0], 13);
        assert!(
            dispatch_slot_packet(&port_ref, exec.slots(), iter_keys[0], Signals::CHANNEL_READABLE)
                == Some(PacketAction::Close)
        );
        with_kernel(|k| {
            assert!(!k.live_handles.contains(&iter_raws[0]));
            assert_eq!(
                k.channel_tx[&iter_raws[0]][0].bytes.len(),
                MOCK_TREE_NAME_ITER_EMPTY_REPLY_BYTES
            );
        });

        // `PEER_CLOSED` closes the `Tree` slot; dropping `exec` closes remaining parked iterators.
        assert!(
            dispatch_slot_packet(&port_ref, exec.slots(), tree_key, Signals::CHANNEL_PEER_CLOSED)
                == Some(PacketAction::Close)
        );
        with_kernel(|k| assert!(!k.live_handles.contains(&tree_raw)));
        drop(exec);
        for &raw in &iter_raws[1..] {
            with_kernel(|k| assert!(!k.live_handles.contains(&raw)));
        }
    }

    drop(svc);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked: {:?}", k.live_handles));
}

#[test]
fn test_health_publisher_register_on_reactor() {
    reset_kernel();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });

    // Inactive publisher is a no-op even when the outgoing directory fills the only slot.
    {
        let mut empty = HealthPublisher::EMPTY;
        let dir = OutgoingDir::from_channel(unsafe {
            Channel::from_raw(with_kernel(|k| k.alloc_handle()))
        });
        let mut fs = ServiceFs::<1, 1>::new();
        with_kernel(|k| k.port_packets.push_back(Ok((0, ZX_CHANNEL_PEER_CLOSED))));
        assert!(fs.serve_with(dir, |r| empty.register_on_reactor(r)).is_ok());
    }

    // Full reactor (`MAX_SLOTS = 1`, occupied by `dir`) returns `NO_RESOURCES`,
    // closes the taken `Tree` channel via RAII, and leaves the publisher inactive.
    {
        let mut publisher = HealthPublisher::EMPTY;
        ok(publisher.init_ok_at(&svc, 1));
        let tree_raw = publisher.channel_handle().expect("tree");
        let dir = OutgoingDir::from_channel(unsafe {
            Channel::from_raw(with_kernel(|k| k.alloc_handle()))
        });
        let mut fs = ServiceFs::<1, 1>::new();
        let res = fs.serve_with(dir, |r| publisher.register_on_reactor(r));
        assert!(matches!(res, Err(st) if st == Status::NO_RESOURCES));
        assert!(!publisher.has_channel());
        assert!(publisher.vmo().is_some());
        with_kernel(|k| assert!(!k.live_handles.contains(&tree_raw)));
    }

    // Successful registration serves `GetContent` on the reactor and closes the
    // `Tree` handle cleanly on `PEER_CLOSED` with zero leaks.
    {
        let mut publisher = HealthPublisher::EMPTY;
        ok(publisher.init_ok_at(&svc, 7));
        let tree_raw = publisher.channel_handle().expect("tree");
        let dir = OutgoingDir::from_channel(unsafe {
            Channel::from_raw(with_kernel(|k| k.alloc_handle()))
        });
        let mut req = AlignedBuf::<16>::uninit();
        let rb = req.as_zeroed_mut();
        assert!(write_header(rb, 21, MOCK_TREE_GET_CONTENT_ORDINAL, false));
        with_kernel(|k| {
            k.wait_async_log.clear();
            k.channel_rx
                .entry(tree_raw)
                .or_default()
                .push_back(MockChannelMsg { bytes: rb.to_vec(), handles: vec![] });
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_PEER_CLOSED)));
            k.port_packets.push_back(Ok((0, ZX_CHANNEL_PEER_CLOSED)));
        });
        let mut fs = ServiceFs::<1, { 1 + HealthPublisher::SLOTS }>::new();
        assert!(fs.serve_with(dir, |r| publisher.register_on_reactor(r)).is_ok());
        assert!(!publisher.has_channel());
        with_kernel(|k| {
            let reply = k.channel_tx[&tree_raw].last().expect("GetContent reply");
            assert_eq!(read_u32(&reply.bytes, 0), 21);
            assert!(!k.live_handles.contains(&tree_raw));
        });
    }

    drop(svc);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked: {:?}", k.live_handles));
}
