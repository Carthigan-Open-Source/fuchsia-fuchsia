// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Comprehensive native host unit tests for `vx_component_server`.
//!
//! Backed by an in-memory mock Zircon kernel that:
//! - Tracks every live handle and asserts zero handle leaks and zero double-closes.
//! - Hard-panics on any forbidden `zx_channel_call` or `zx_handle_duplicate`.
//! - Exercises `OutgoingDir`, `DirectoryCtx`, `ServiceFsCore`, `ServiceFs`,
//!   `SessionPoolCore`, `SessionPool`, child-slot helpers, and every branch of
//!   `read_outgoing_open_into` including retryable `SHOULD_WAIT` /
//!   `BUFFER_TOO_SMALL`, fatal `PEER_CLOSED` / `BAD_HANDLE`, valid
//!   `fuchsia.io/Directory.Open` decoding + path copy, forged self-alias handle
//!   protection, insufficient rights, wrong object type,
//!   `FLAG_SEND_REPRESENTATION`, non-canonical paths, and undersized `out_path`
//!   buffers.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::mem::{align_of, size_of};

use fidl_fuchsia_io::{
    AlignedBuf as IoBuf, DIRECTORY_OPEN_ORDINAL, DirectoryAsyncProxy, Flags, Options,
};
use vx_component_server::{
    CHANNEL_WAIT_SIGNALS, DEFAULT_DIR_MSG_BUF_CAP, DEFAULT_SERVICE_RIGHTS, DirectoryCtx, Executor,
    MAX_STATEFUL_SERVICES, OutgoingDir, OutgoingOpen, OutgoingOpenEvent, PacketAction,
    PerConnectionSession, ReceiverSlot, ServiceEntry, ServiceFs, ServiceFsCore, SessionPool,
    SessionPoolCore, accept_channel, count_child_slots, install_opened_channel, match_service_path,
    read_outgoing_open_into, register_child_slot, register_child_slot_capped, session_slot_ptr,
};
use vx_fidl::AlignedBuf;
use vx_fidl_wire::{FIDL_ALLOC_PRESENT, FIDL_HANDLE_PRESENT, FIDL_HEADER_SIZE, write_header};
use vx_types::{
    ZX_CHANNEL_READABLE, ZX_ERR_BAD_HANDLE, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_PEER_CLOSED,
    ZX_ERR_SHOULD_WAIT, ZX_HANDLE_INVALID, ZX_OBJ_TYPE_CHANNEL, ZX_OBJ_TYPE_EVENT,
    ZX_OBJ_TYPE_PORT, ZX_OK, ZxHandle, ZxHandleInfo, ZxObjType, ZxRights, ZxSignals, ZxStatus,
};
use vx_zx::{
    AsHandleRef, Channel, Handle, NullableHandle, Port, Rights, Signals, Status,
    ZX_CHANNEL_READ_MAY_DISCARD,
};

// ============================================================================
// In-Memory Mock Zircon Kernel
// ============================================================================

#[derive(Clone)]
struct QueuedMsg {
    bytes: Vec<u8>,
    handles: Vec<(ZxHandle, ZxObjType, ZxRights)>,
}

struct MockChannel {
    peer: Option<ZxHandle>,
    queue: VecDeque<QueuedMsg>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
struct RecordedWait {
    handle: ZxHandle,
    port: ZxHandle,
    key: u64,
    signals: ZxSignals,
    options: u32,
}

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live: BTreeMap<ZxHandle, (ZxObjType, ZxRights)>,
    channels: BTreeMap<ZxHandle, MockChannel>,
    waits: Vec<RecordedWait>,
    closed_handles: Vec<ZxHandle>,
    double_closes: Vec<ZxHandle>,
    force_wait_async_err: Option<ZxStatus>,
    port_packets: VecDeque<Result<(u64, ZxSignals), ZxStatus>>,
    read_etc_calls: usize,
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
        self.next_handle = 100;
    }

    fn alloc(&mut self, ty: ZxObjType, rights: ZxRights) -> ZxHandle {
        let h = self.next_handle;
        self.next_handle += 1;
        self.live.insert(h, (ty, rights));
        h
    }

    fn create_port(&mut self) -> Port {
        let h = self.alloc(ZX_OBJ_TYPE_PORT, 0xFFFF_FFFF);
        unsafe { Port::from_raw(h) }
    }

    fn create_channel_pair(&mut self) -> (Channel, Channel) {
        let a = self.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits());
        let b = self.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits());
        self.channels.insert(a, MockChannel { peer: Some(b), queue: VecDeque::new() });
        self.channels.insert(b, MockChannel { peer: Some(a), queue: VecDeque::new() });
        unsafe { (Channel::from_raw(a), Channel::from_raw(b)) }
    }

    fn close_raw(&mut self, h: ZxHandle) {
        if h == ZX_HANDLE_INVALID {
            return;
        }
        if self.live.remove(&h).is_none() {
            self.double_closes.push(h);
            return;
        }
        self.closed_handles.push(h);
        if let Some(ch) = self.channels.remove(&h) {
            if let Some(peer) = ch.peer
                && let Some(pch) = self.channels.get_mut(&peer)
            {
                pch.peer = None;
            }
            for msg in ch.queue {
                for (mh, _, _) in msg.handles {
                    self.close_raw(mh);
                }
            }
        }
    }

    fn assert_clean(&self) {
        assert!(self.double_closes.is_empty(), "double-closed handles: {:?}", self.double_closes);
        assert!(self.live.is_empty(), "leaked live handles: {:?}", self.live);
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
        if handle == ZX_HANDLE_INVALID {
            return ZX_OK;
        }
        k.close_raw(handle);
        ZX_OK
    })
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
        if let Some(st) = k.force_wait_async_err {
            return st;
        }
        if !k.live.contains_key(&handle) || !k.live.contains_key(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.waits.push(RecordedWait { handle, port, key, signals, options });
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write(
    handle: ZxHandle,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *const ZxHandle,
    num_handles: u32,
) -> ZxStatus {
    let byte_vec = if num_bytes == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
    };
    let raw_handles = if num_handles == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(handles, num_handles as usize) }.to_vec()
    };
    with_kernel(|k| {
        let mut moved = Vec::new();
        for &h in &raw_handles {
            if let Some(&(ty, rights)) = k.live.get(&h) {
                moved.push((h, ty, rights));
            }
        }
        let Some(peer) = k.channels.get(&handle).and_then(|c| c.peer) else {
            for (h, _, _) in moved {
                k.close_raw(h);
            }
            return ZX_ERR_PEER_CLOSED;
        };
        if let Some(pch) = k.channels.get_mut(&peer) {
            pch.queue.push_back(QueuedMsg { bytes: byte_vec, handles: moved });
            ZX_OK
        } else {
            for (h, _, _) in moved {
                k.close_raw(h);
            }
            ZX_ERR_PEER_CLOSED
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_read_etc(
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
        k.read_etc_calls += 1;
        let Some(ch) = k.channels.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let Some(front) = ch.queue.front() else {
            return if ch.peer.is_none() { ZX_ERR_PEER_CLOSED } else { ZX_ERR_SHOULD_WAIT };
        };
        let need_b = front.bytes.len() as u32;
        let need_h = front.handles.len() as u32;
        if !actual_bytes.is_null() {
            unsafe { *actual_bytes = need_b };
        }
        if !actual_handles.is_null() {
            unsafe { *actual_handles = need_h };
        }
        if need_b > num_bytes || need_h > num_handles {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                let discarded = ch.queue.pop_front().unwrap();
                for (dh, _, _) in discarded.handles {
                    if dh != handle {
                        k.close_raw(dh);
                    }
                }
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        let msg = ch.queue.pop_front().unwrap();
        if !msg.bytes.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
            }
        }
        for (i, (h, ty, rights)) in msg.handles.into_iter().enumerate() {
            unsafe {
                *handles.add(i) = ZxHandleInfo { handle: h, ty, rights, unused: 0 };
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_create(_options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        let h = k.alloc(ZX_OBJ_TYPE_PORT, 0xFFFF_FFFF);
        if !out.is_null() {
            unsafe { *out = h };
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_replace(
    handle: ZxHandle,
    rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        let Some((ty, _)) = k.live.remove(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let new_h = k.alloc(ty, rights);
        if let Some(ch) = k.channels.remove(&handle) {
            if let Some(peer) = ch.peer
                && let Some(pch) = k.channels.get_mut(&peer)
            {
                pch.peer = Some(new_h);
            }
            k.channels.insert(new_h, ch);
        }
        if !out.is_null() {
            unsafe { *out = new_h };
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write_etc(
    handle: ZxHandle,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *mut vx_types::ZxHandleDisposition,
    num_handles: u32,
) -> ZxStatus {
    let byte_vec = if num_bytes == 0 {
        Vec::new()
    } else {
        unsafe { std::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
    };
    let disps = if num_handles == 0 {
        &mut []
    } else {
        unsafe { std::slice::from_raw_parts_mut(handles, num_handles as usize) }
    };
    with_kernel(|k| {
        let mut moved = Vec::new();
        for d in disps.iter_mut() {
            d.result = ZX_OK;
            if let Some(&(ty, rights)) = k.live.get(&d.handle) {
                moved.push((d.handle, ty, rights));
            }
        }
        let Some(peer) = k.channels.get(&handle).and_then(|c| c.peer) else {
            for (h, _, _) in moved {
                k.close_raw(h);
            }
            return ZX_ERR_PEER_CLOSED;
        };
        if let Some(pch) = k.channels.get_mut(&peer) {
            pch.queue.push_back(QueuedMsg { bytes: byte_vec, handles: moved });
            ZX_OK
        } else {
            for (h, _, _) in moved {
                k.close_raw(h);
            }
            ZX_ERR_PEER_CLOSED
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel(port: ZxHandle, source: ZxHandle, key: u64) -> ZxStatus {
    with_kernel(|k| {
        if !k.live.contains_key(&port) || !k.live.contains_key(&source) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.waits.retain(|w| !(w.port == port && w.handle == source && w.key == key));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(port: ZxHandle, _options: u32, key: u64) -> ZxStatus {
    with_kernel(|k| {
        if !k.live.contains_key(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.waits.retain(|w| !(w.port == port && w.key == key));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_wait(
    port: ZxHandle,
    _deadline: i64,
    out: *mut vx_types::ZxPortPacket,
) -> ZxStatus {
    with_kernel(|k| {
        if !k.live.contains_key(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        match k.port_packets.pop_front() {
            Some(Ok((key, observed))) => {
                // If a test queued a bare slot index (`key >> 16 == 0`), resolve
                // the latest generation-tagged key armed on `port` for that slot.
                let resolved_key = if (key >> 16) == 0 {
                    k.waits
                        .iter()
                        .rev()
                        .find(|w| w.port == port && (w.key & 0xffff) == key)
                        .map(|w| w.key)
                        .unwrap_or(key)
                } else {
                    key
                };
                if !out.is_null() {
                    let mut pkt: vx_types::ZxPortPacket = unsafe { core::mem::zeroed() };
                    pkt.key = resolved_key;
                    pkt.pkt_type = vx_types::ZX_PKT_TYPE_SIGNAL_ONE;
                    pkt.signal.observed = observed;
                    unsafe { *out = pkt };
                }
                ZX_OK
            }
            Some(Err(st)) => st,
            None => vx_types::ZX_ERR_CANCELED,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_call() -> ZxStatus {
    panic!("FORBIDDEN: zx_channel_call must never be invoked by vx_component_server!");
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_duplicate() -> ZxStatus {
    panic!("FORBIDDEN: zx_handle_duplicate must never be invoked by vx_component_server!");
}

/// Encode a real `fuchsia.io/Directory.Open` message into the peer of `client`.
fn send_open(client: &Channel, path: &str, flags: Flags, obj: Channel) {
    let mut buf = IoBuf::<DEFAULT_DIR_MSG_BUF_CAP>::uninit();
    let res = DirectoryAsyncProxy::send_open(
        client,
        path,
        flags,
        &Options::EMPTY,
        obj,
        buf.as_zeroed_mut(),
    );
    assert!(res.is_ok(), "send_open failed");
}

/// ============================================================================
// Tests
// ============================================================================

#[test]
fn read_outgoing_open_into_valid_and_retry_and_closed() {
    with_kernel(|k| k.reset());
    {
        let mut msg_buf = AlignedBuf::<DEFAULT_DIR_MSG_BUF_CAP>::uninit();
        let mut path_buf = [0u8; 64];

        // 1. Invalid dir handle -> immediate Closed(BAD_HANDLE), zero read syscalls.
        let inv = Channel::from_handle(NullableHandle::invalid());
        match read_outgoing_open_into(&inv, msg_buf.as_zeroed_mut(), &mut path_buf).into_open() {
            OutgoingOpen::Closed(st) => assert_eq!(st.into_raw(), Status::BAD_HANDLE.into_raw()),
            _ => panic!("expected Closed(BAD_HANDLE)"),
        }
        assert_eq!(with_kernel(|k| k.read_etc_calls), 0);

        let (dir_client, dir_server) = with_kernel(|k| k.create_channel_pair());

        // 2. Empty queue -> SHOULD_WAIT -> Retry.
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );

        // 3. Valid `fuchsia.io/Directory.Open` -> Opened with exact path & owned channel.
        let (svc_client, svc_server) = with_kernel(|k| k.create_channel_pair());
        let expected_server_raw = svc_server.raw_handle();
        let expected_path = "svc/fuchsia.test.Echo";
        send_open(&dir_client, expected_path, Flags::PROTOCOL_SERVICE, svc_server);

        match read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf)
            .into_open()
        {
            OutgoingOpen::Opened { path_len, channel } => {
                assert_eq!(&path_buf[..path_len], expected_path.as_bytes());
                assert_eq!(channel.raw_handle(), expected_server_raw);
                assert!(with_kernel(|k| k.live.contains_key(&expected_server_raw)));
                drop(channel);
                assert!(!with_kernel(|k| k.live.contains_key(&expected_server_raw)));
            }
            _ => panic!("expected Opened"),
        }
        drop(svc_client);

        // 4. Oversized message -> BUFFER_TOO_SMALL -> Retry (discarded, zero leak).
        let (svc_c2, svc_s2) = with_kernel(|k| k.create_channel_pair());
        let s2_raw = svc_s2.raw_handle();
        send_open(&dir_client, "svc/fuchsia.test.Echo", Flags::PROTOCOL_SERVICE, svc_s2);
        let mut tiny_msg = [0u8; 16];
        match read_outgoing_open_into(&dir_server, &mut tiny_msg, &mut path_buf).into_open() {
            OutgoingOpen::Closed(st) => {
                assert_eq!(st.into_raw(), Status::BUFFER_TOO_SMALL.into_raw());
            }
            _ => panic!("expected Closed(BUFFER_TOO_SMALL)"),
        }
        assert!(!with_kernel(|k| k.live.contains_key(&s2_raw)));
        drop(svc_c2);

        // 5. Undersized `out_path` -> Retry + RAII closes decoded channel (zero leak).
        let (svc_c3, svc_s3) = with_kernel(|k| k.create_channel_pair());
        let s3_raw = svc_s3.raw_handle();
        send_open(&dir_client, "svc/fuchsia.test.Echo", Flags::PROTOCOL_SERVICE, svc_s3);
        let mut tiny_path = [0u8; 4];
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut tiny_path)
                .is_retry()
        );
        assert!(!with_kernel(|k| k.live.contains_key(&s3_raw)));
        drop(svc_c3);

        // 6. Peer closed -> Closed(PEER_CLOSED).
        drop(dir_client);
        match read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf)
            .into_open()
        {
            OutgoingOpen::Closed(st) => assert_eq!(st.into_raw(), Status::PEER_CLOSED.into_raw()),
            _ => panic!("expected Closed(PEER_CLOSED)"),
        }
        drop(dir_server);
    }
    with_kernel(|k| k.assert_clean());
}

#[test]
fn read_outgoing_open_into_security_guards_self_alias_rights_type_and_flags() {
    with_kernel(|k| k.reset());
    {
        let (dir_client, dir_server) = with_kernel(|k| k.create_channel_pair());
        let dir_raw = dir_server.raw_handle();
        let mut msg_buf = AlignedBuf::<DEFAULT_DIR_MSG_BUF_CAP>::uninit();
        let mut path_buf = [0u8; 64];

        // 1. Forged self-alias handle (`incoming.raw_handle() == dir.raw_handle()`):
        //    MUST return Retry AND MUST NOT close `dir_server`!
        with_kernel(|k| {
            k.channels.get_mut(&dir_raw).unwrap().queue.push_back(QueuedMsg {
                bytes: vec![0u8; 64],
                handles: vec![(dir_raw, ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits())],
            });
        });
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );
        assert!(
            with_kernel(|k| k.live.contains_key(&dir_raw)),
            "forged self-alias must never close dir_server"
        );

        // 2. Non-Open message (e.g. Query/ReadDirents with 0 handles) -> Closed(NOT_SUPPORTED);
        //    0-handle Open -> Closed(INVALID_ARGS).
        with_kernel(|k| {
            let mut non_open = vec![0u8; 32];
            non_open[0..4].copy_from_slice(&1u32.to_le_bytes()); // two-way txid
            non_open[8..16].copy_from_slice(&0x1234_5678u64.to_le_bytes());
            k.channels
                .get_mut(&dir_raw)
                .unwrap()
                .queue
                .push_back(QueuedMsg { bytes: non_open, handles: vec![] });
        });
        match read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf)
            .into_open()
        {
            OutgoingOpen::Closed(st) => {
                assert_eq!(st.into_raw(), Status::NOT_SUPPORTED.into_raw());
            }
            _ => panic!("expected Closed(NOT_SUPPORTED)"),
        }
        with_kernel(|k| {
            k.channels
                .get_mut(&dir_raw)
                .unwrap()
                .queue
                .push_back(QueuedMsg { bytes: encode_raw_open(b"svc/x", 0), handles: vec![] });
        });
        match read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf)
            .into_open()
        {
            OutgoingOpen::Closed(st) => {
                assert_eq!(st.into_raw(), Status::INVALID_ARGS.into_raw());
            }
            _ => panic!("expected Closed(INVALID_ARGS)"),
        }

        // 3. Insufficient rights (missing WRITE) on Open -> Retry + incoming handle closed via RAII.
        let bad_rights_h = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, 0));
        with_kernel(|k| {
            k.channels.get_mut(&dir_raw).unwrap().queue.push_back(QueuedMsg {
                bytes: encode_raw_open(b"svc/x", 0),
                handles: vec![(bad_rights_h, ZX_OBJ_TYPE_CHANNEL, 0)],
            });
        });
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );
        assert!(!with_kernel(|k| k.live.contains_key(&bad_rights_h)));

        // 4. Wrong object type (Event instead of Channel) on Open -> Retry + closed via RAII.
        let ev_h = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_EVENT, DEFAULT_SERVICE_RIGHTS.bits()));
        with_kernel(|k| {
            k.channels.get_mut(&dir_raw).unwrap().queue.push_back(QueuedMsg {
                bytes: encode_raw_open(b"svc/x", 0),
                handles: vec![(ev_h, ZX_OBJ_TYPE_EVENT, DEFAULT_SERVICE_RIGHTS.bits())],
            });
        });
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );
        assert!(!with_kernel(|k| k.live.contains_key(&ev_h)));

        // 5. `FLAG_SEND_REPRESENTATION` rejected by `decode_open` -> Retry + closed via RAII.
        let (c_repr, s_repr) = with_kernel(|k| k.create_channel_pair());
        let repr_raw = s_repr.raw_handle();
        send_open(
            &dir_client,
            "svc/fuchsia.test.Echo",
            Flags::PROTOCOL_SERVICE.union(Flags::FLAG_SEND_REPRESENTATION),
            s_repr,
        );
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );
        assert!(!with_kernel(|k| k.live.contains_key(&repr_raw)));
        drop(c_repr);

        // 6. Non-canonical traversal path `"../escape"` rejected -> Retry + closed via RAII.
        let (c_badp, s_badp) = with_kernel(|k| k.create_channel_pair());
        let badp_raw = s_badp.raw_handle();
        send_open(&dir_client, "../escape", Flags::PROTOCOL_SERVICE, s_badp);
        assert!(
            read_outgoing_open_into(&dir_server, msg_buf.as_zeroed_mut(), &mut path_buf).is_retry()
        );
        assert!(!with_kernel(|k| k.live.contains_key(&badp_raw)));
        drop(c_badp);

        drop(dir_client);
        drop(dir_server);
    }
    with_kernel(|k| k.assert_clean());
}

// ============================================================================
// ServiceFsCore, ServiceFs, SessionPoolCore, SessionPool & Child-Slot Tests
// ============================================================================

fn dummy_service_rx(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    _handle: vx_zx::HandleRef<'_>,
    _observed: vx_zx::Signals,
    _ctx: *mut u8,
) -> PacketAction {
    PacketAction::Close
}

fn dummy_child_rx_a(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    _handle: vx_zx::HandleRef<'_>,
    _observed: vx_zx::Signals,
    _ctx: *mut u8,
) -> PacketAction {
    PacketAction::Rearm
}

fn dummy_child_rx_b(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    _handle: vx_zx::HandleRef<'_>,
    _observed: vx_zx::Signals,
    _ctx: *mut u8,
) -> PacketAction {
    PacketAction::Stop
}

#[test]
fn service_fs_core_layout_registration_bind_state_and_drop() {
    use core::mem::MaybeUninit;

    assert_eq!(size_of::<ServiceFsCore<'_>>(), 64);
    assert_eq!(align_of::<ServiceFsCore<'_>>(), 8);

    with_kernel(|k| k.reset());
    {
        // Empty core lifecycle & idempotent init_empty / Drop.
        let mut empty = ServiceFsCore::empty();
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
        assert_eq!(empty.capacity(), 0);
        let entry = ServiceEntry::new(
            "fuchsia.test.None",
            DEFAULT_SERVICE_RIGHTS,
            dummy_service_rx,
            core::ptr::null_mut(),
        );
        assert_eq!(
            // SAFETY: `dummy_service_rx` ignores its null context pointer.
            unsafe { empty.add_entry(&entry, false) }.unwrap_err().into_raw(),
            Status::NO_RESOURCES.into_raw(),
        );
        empty.init_empty();
        empty.init_empty();
        drop(empty);

        // Slice-backed ServiceFsCore: raw vs stateful entries, capacity enforcement,
        // bind_state selectivity, and RAII slot cleanup on init_empty / Drop.
        let mut entries = [ServiceEntry::new(
            "",
            DEFAULT_SERVICE_RIGHTS,
            dummy_service_rx,
            core::ptr::null_mut(),
        ); 2];
        let mut slots = [const { ReceiverSlot::EMPTY }; 3];
        let mut dir_buf_storage = IoBuf::<64>::uninit();
        let dir_buf = dir_buf_storage.as_zeroed_mut();

        let tmp_port = with_kernel(|k| k.create_port());
        let (c0, p0) = with_kernel(|k| k.create_channel_pair());
        let c0_raw = c0.raw_handle();
        register_child_slot(
            &tmp_port,
            &mut slots,
            vx_zx::Handle::try_from(c0.into_handle()).ok().unwrap(),
            dummy_service_rx,
        );
        drop(tmp_port);

        let mut core_slot = MaybeUninit::<ServiceFsCore<'_>>::uninit();
        ServiceFsCore::init_into(&mut entries, &mut slots, dir_buf, &mut core_slot);
        let mut core = unsafe { core_slot.assume_init() };
        assert_eq!(core.len(), 0);
        assert!(core.is_empty());
        assert_eq!(core.capacity(), 2);

        let mut raw_sentinel: usize = 0xDEAD;
        let raw_ctx = (&mut raw_sentinel as *mut usize).cast::<u8>();
        assert!(
            // SAFETY: `dummy_service_rx` does not dereference `raw_ctx`.
            unsafe {
                core.add_raw_service(
                    "fuchsia.test.Raw",
                    DEFAULT_SERVICE_RIGHTS,
                    dummy_service_rx,
                    raw_ctx,
                )
            }
            .is_ok()
        );
        let stateful_entry = ServiceEntry::new(
            "fuchsia.test.Stateful",
            DEFAULT_SERVICE_RIGHTS,
            dummy_service_rx,
            core::ptr::null_mut(),
        );
        // SAFETY: `dummy_service_rx` accepts any bound state pointer.
        assert!(unsafe { core.add_entry(&stateful_entry, true) }.is_ok());
        assert_eq!(core.len(), 2);
        assert!(!core.is_empty());
        // Full capacity -> rejected cleanly.
        assert_eq!(
            // SAFETY: `dummy_service_rx` ignores its null context pointer.
            unsafe { core.add_entry(&stateful_entry, false) }.unwrap_err().into_raw(),
            Status::NO_RESOURCES.into_raw(),
        );
        assert_eq!(core.len(), 2);

        // Bind state -> updates only entry 1 (`uses_state == true`), leaves entry 0 untouched.
        let mut state_val: u64 = 42;
        let state_ptr = (&mut state_val as *mut u64).cast::<u8>();
        let invalid_dir =
            OutgoingDir::from_channel(Channel::from_handle(NullableHandle::invalid()));
        let err = unsafe { core.serve(invalid_dir, state_ptr) }.unwrap_err();
        assert_eq!(err.into_raw(), Status::BAD_HANDLE.into_raw());

        // Resetting core via `init_empty` drops the prior value and closes `slots[0]` (zero leaks).
        core.init_empty();
        assert_eq!(core.len(), 0);
        assert_eq!(core.capacity(), 0);
        assert!(!with_kernel(|k| k.live.contains_key(&c0_raw)));
        // Idempotent second `init_empty` and automatic `Drop` must not double-close.
        core.init_empty();
        drop(core);

        assert_eq!(entries[0].proto(), "fuchsia.test.Raw");
        assert_eq!(entries[0].ctx(), raw_ctx);
        assert_eq!(entries[1].proto(), "fuchsia.test.Stateful");
        assert_eq!(entries[1].ctx(), state_ptr);

        // Also exercise generic ServiceFs wrapper delegation (add_raw_service, add_entry,
        // len/is_empty, serve on invalid OutgoingDir, Drop).
        let mut fs = ServiceFs::<2, 3, u64, 64>::with_state(7);
        assert!(fs.is_empty());
        assert_eq!(fs.len(), 0);
        assert_eq!(*fs.state(), 7);
        *fs.state_mut() = 9;
        assert_eq!(*fs.state(), 9);
        assert!(
            // SAFETY: `dummy_service_rx` does not dereference `raw_ctx`.
            unsafe {
                fs.add_raw_service(
                    "fuchsia.test.WrapperRaw",
                    DEFAULT_SERVICE_RIGHTS,
                    dummy_service_rx,
                    raw_ctx,
                )
            }
            .is_ok()
        );
        // SAFETY: `dummy_service_rx` ignores its null context pointer.
        assert!(unsafe { fs.add_entry(stateful_entry) }.is_ok());
        assert_eq!(
            // SAFETY: `dummy_service_rx` ignores its null context pointer.
            unsafe { fs.add_entry(stateful_entry) }.unwrap_err().into_raw(),
            Status::NO_RESOURCES.into_raw(),
        );
        assert_eq!(fs.len(), 2);
        assert!(!fs.is_empty());
        let inv2 = OutgoingDir::from_channel(Channel::from_handle(NullableHandle::invalid()));
        assert_eq!(fs.serve(inv2).unwrap_err().into_raw(), Status::BAD_HANDLE.into_raw());
        drop(fs);
        drop(p0);
    }
    with_kernel(|k| k.assert_clean());
}

#[test]
fn child_slot_count_and_capped_registration_zero_leaks() {
    with_kernel(|k| k.reset());
    {
        let port = with_kernel(|k| k.create_port());
        let mut slots = [const { ReceiverSlot::EMPTY }; 4];
        assert_eq!(count_child_slots(&slots, dummy_child_rx_a), 0);

        let (c0, p0) = with_kernel(|k| k.create_channel_pair());
        let (c1, p1) = with_kernel(|k| k.create_channel_pair());
        let (c2, p2) = with_kernel(|k| k.create_channel_pair());
        let (c3, p3) = with_kernel(|k| k.create_channel_pair());
        let c0_raw = c0.raw_handle();
        let c1_raw = c1.raw_handle();
        let c2_raw = c2.raw_handle();
        let c3_raw = c3.raw_handle();

        // Register 1 child with rx_b and 2 children with rx_a under cap=2.
        register_child_slot(
            &port,
            &mut slots,
            vx_zx::Handle::try_from(c0.into_handle()).ok().unwrap(),
            dummy_child_rx_b,
        );
        assert_eq!(count_child_slots(&slots, dummy_child_rx_a), 0);
        assert_eq!(count_child_slots(&slots, dummy_child_rx_b), 1);

        register_child_slot_capped(
            &mut slots,
            &port,
            vx_zx::Handle::try_from(c1.into_handle()).ok().unwrap(),
            dummy_child_rx_a,
            2,
        );
        register_child_slot_capped(
            &mut slots,
            &port,
            vx_zx::Handle::try_from(c2.into_handle()).ok().unwrap(),
            dummy_child_rx_a,
            2,
        );
        assert_eq!(count_child_slots(&slots, dummy_child_rx_a), 2);
        assert!(with_kernel(|k| k.live.contains_key(&c0_raw)));
        assert!(with_kernel(|k| k.live.contains_key(&c1_raw)));
        assert!(with_kernel(|k| k.live.contains_key(&c2_raw)));

        // 3rd child with rx_a exceeds cap=2 -> dropped immediately via RAII even though slot 3 is free.
        register_child_slot_capped(
            &mut slots,
            &port,
            vx_zx::Handle::try_from(c3.into_handle()).ok().unwrap(),
            dummy_child_rx_a,
            2,
        );
        assert_eq!(count_child_slots(&slots, dummy_child_rx_a), 2);
        assert!(!with_kernel(|k| k.live.contains_key(&c3_raw)));
        assert!(slots[3].is_empty());

        for slot in slots.iter_mut() {
            slot.clear();
        }
        drop((p0, p1, p2, p3, port));
    }
    with_kernel(|k| k.assert_clean());
}

#[test]
fn session_pool_core_and_wrapper_lifecycle_bounds_and_reset() {
    use core::mem::MaybeUninit;

    assert_eq!(size_of::<SessionPoolCore<'_>>(), 24);
    assert_eq!(align_of::<SessionPoolCore<'_>>(), 8);

    #[repr(C)]
    #[derive(Debug, PartialEq, Eq)]
    struct TestSession {
        id: u64,
        resets: u64,
    }
    impl PerConnectionSession for TestSession {
        fn reset(&mut self) {
            self.id = 0;
            self.resets += 1;
        }
    }

    // 1. Pure leaf `session_slot_ptr` checks null, OOB, overflow, and valid offsets.
    let mut backing = [MaybeUninit::<u8>::zeroed(); 48];
    let base = backing.as_mut_ptr().cast::<u8>();
    assert!(session_slot_ptr(core::ptr::null_mut(), 0, 3, 16).is_null());
    assert!(session_slot_ptr(base, 3, 3, 16).is_null());
    assert!(session_slot_ptr(base, usize::MAX, usize::MAX, 16).is_null());
    assert_eq!(session_slot_ptr(base, 0, 3, 16), base);
    assert_eq!(session_slot_ptr(base, 2, 3, 16), unsafe { base.add(32) });

    // 2. SessionPoolCore validation errors & empty lifecycle.
    let mut empty = SessionPoolCore::empty();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    assert_eq!(empty.stride(), 0);
    assert!(empty.base_ptr().is_null());
    assert!(empty.slot_ptr(0).is_null());
    empty.init_empty();
    empty.init_empty();
    drop(empty);

    assert_eq!(
        SessionPoolCore::new(&mut backing, usize::MAX, 16).err().unwrap().into_raw(),
        Status::INVALID_ARGS.into_raw()
    );
    assert_eq!(
        SessionPoolCore::new(&mut backing, 4, 16).err().unwrap().into_raw(),
        Status::BUFFER_TOO_SMALL.into_raw()
    );

    // 3. SessionPoolCore over a live `SessionPool` via `as_core_into`: cursor iteration,
    //    `reset_slot_with`, `reset_all_with`, and `init_empty` / `Drop`.
    let mut pool = SessionPool::new([
        TestSession { id: 10, resets: 0 },
        TestSession { id: 20, resets: 0 },
        TestSession { id: 30, resets: 0 },
    ]);
    assert_eq!(pool.len(), 3);
    assert!(!pool.is_empty());
    {
        let mut core_slot = MaybeUninit::<SessionPoolCore<'_>>::uninit();
        assert!(pool.as_core_into(&mut core_slot).is_ok());
        let mut core = unsafe { core_slot.assume_init() };
        assert_eq!(core.len(), 3);
        assert_eq!(core.stride(), size_of::<TestSession>());
        assert!(!core.is_empty());
        assert!(core.slot_ptr(3).is_null());

        // Reset slot 1 only via core.
        assert!(core.reset_slot_with(1, |ptr| unsafe {
            (&mut *ptr.cast::<TestSession>()).reset();
        }));
        assert!(!core.reset_slot_with(9, |_| panic!("out-of-bounds must not invoke reset")));

        // Reset all slots via cursor iteration.
        let mut visited = 0usize;
        core.reset_all_with(|ptr| {
            visited += 1;
            unsafe { (&mut *ptr.cast::<TestSession>()).reset() };
        });
        assert_eq!(visited, 3);
        core.init_empty();
        assert!(core.is_empty());
        assert!(core.base_ptr().is_null());
    }
    assert_eq!(pool.get(0), Some(&TestSession { id: 0, resets: 1 }));
    assert_eq!(pool.get(1), Some(&TestSession { id: 0, resets: 2 }));
    assert_eq!(pool.get(2), Some(&TestSession { id: 0, resets: 1 }));

    // 4. Generic `SessionPool::reset_slot` delegates to `session_slot_ptr`.
    pool.get_mut(2).unwrap().id = 99;
    pool.reset_slot(2);
    pool.reset_slot(99);
    assert_eq!(pool.get(2), Some(&TestSession { id: 0, resets: 2 }));

    // 5. Padded `PerConnectionSession` stays sound through `as_core_into` (`MaybeUninit<u8>`).
    #[repr(C)]
    #[derive(Debug, PartialEq, Eq)]
    struct PaddedSession {
        tag: u8,
        // 7 bytes of trailing/interior padding.
        value: u64,
    }
    impl PerConnectionSession for PaddedSession {
        fn reset(&mut self) {
            self.tag = 0;
            self.value = 0;
        }
    }
    let mut padded = SessionPool::new([PaddedSession { tag: 7, value: 99 }]);
    {
        let mut core_slot = MaybeUninit::<SessionPoolCore<'_>>::uninit();
        assert!(padded.as_core_into(&mut core_slot).is_ok());
        let mut core = unsafe { core_slot.assume_init() };
        assert_eq!(core.stride(), size_of::<PaddedSession>());
        assert!(core.reset_slot_with(0, |ptr| unsafe {
            (&mut *ptr.cast::<PaddedSession>()).reset();
        }));
    }
    assert_eq!(padded.get(0), Some(&PaddedSession { tag: 0, value: 0 }));
}

fn stateful_counter_rx(
    _port: &Port,
    _slots: &mut [ReceiverSlot],
    _slot_idx: usize,
    _handle: vx_zx::HandleRef<'_>,
    observed: vx_zx::Signals,
    ctx: *mut u8,
) -> PacketAction {
    if !observed.contains(vx_zx::Signals::CHANNEL_READABLE) || ctx.is_null() {
        return PacketAction::Close;
    }
    unsafe {
        *ctx.cast::<u64>() += 1;
    }
    PacketAction::Stop
}

#[test]
fn service_fs_core_end_to_end_directory_open_and_stateful_dispatch() {
    use vx_component_server::{OutgoingDir, ReceiverSlot, ServiceEntry, ServiceFsCore};

    with_kernel(|k| k.reset());
    {
        let (dir_client, dir_server) = with_kernel(|k| k.create_channel_pair());
        let (svc_client, svc_server) = with_kernel(|k| k.create_channel_pair());

        // Queue a real `fuchsia.io/Directory.Open("svc/fuchsia.test.Counter")` message.
        send_open(&dir_client, "svc/fuchsia.test.Counter", Flags::PROTOCOL_SERVICE, svc_server);

        // Port packets:
        // 1. Key 0 (outgoing dir) readable -> accepts `svc_server` into slot 1.
        // 2. Key 1 (accepted client) readable -> invokes `stateful_counter_rx`, increments state, returns Stop!
        with_kernel(|k| {
            k.port_packets.push_back(Ok((0, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_READABLE)));
        });

        let mut entries = [ServiceEntry::new(
            "",
            DEFAULT_SERVICE_RIGHTS,
            dummy_service_rx,
            core::ptr::null_mut(),
        ); 2];
        let mut slots = [const { ReceiverSlot::EMPTY }; 4];
        let mut dir_buf_storage = IoBuf::<256>::uninit();
        let dir_buf = dir_buf_storage.as_zeroed_mut();
        let mut state: u64 = 10;

        let mut core = ServiceFsCore::new(&mut entries, &mut slots, dir_buf);
        let entry = ServiceEntry::new(
            "fuchsia.test.Counter",
            DEFAULT_SERVICE_RIGHTS,
            stateful_counter_rx,
            core::ptr::null_mut(),
        );
        // SAFETY: `core.serve` binds `&mut state` (`*mut u64`) for `stateful_counter_rx`.
        assert!(unsafe { core.add_entry(&entry, true) }.is_ok());
        let res = unsafe {
            core.serve(OutgoingDir::from_channel(dir_server), (&mut state as *mut u64).cast::<u8>())
        };
        assert!(res.is_ok());
        assert_eq!(state, 11);

        // `OutgoingDir::register_on` rejects unaligned `dir_buf` and lets callers
        // register any number of channels on a caller-owned `Executor`, propagating
        // `NO_RESOURCES` when slots are exhausted.
        let (dc2, ds2) = with_kernel(|k| k.create_channel_pair());
        let mut one_slot = [const { ReceiverSlot::EMPTY }; 1];
        let mut unaligned = IoBuf::<32>::uninit();
        let err_unalign = {
            let mut bad_ctx = DirectoryCtx::new(&[], &mut unaligned.as_zeroed_mut()[1..]);
            let Ok(mut exec) = Executor::new(&mut one_slot) else {
                panic!("executor");
            };
            unsafe { OutgoingDir::from_channel(ds2).register_on(&mut exec, &mut bad_ctx) }
                .unwrap_err()
        };
        assert_eq!(err_unalign.into_raw(), Status::INVALID_ARGS.into_raw());

        // `ServiceFs::serve_with` propagates registration errors (e.g. NO_RESOURCES)
        // and supports registering multiple pre-opened channels sharing `&mut S`.
        let (dc3, ds3) = with_kernel(|k| k.create_channel_pair());
        let (ec3, es3) = with_kernel(|k| k.create_channel_pair());
        let mut fs_full = ServiceFs::<1, 1, u64>::with_state(0);
        let err_full = fs_full
            .serve_with(OutgoingDir::from_channel(ds3), |r| r.add_channel(es3, |_, _| Ok(false)))
            .unwrap_err();
        assert_eq!(err_full.into_raw(), Status::NO_RESOURCES.into_raw());

        let (dc4, ds4) = with_kernel(|k| k.create_channel_pair());
        let (ec4a, es4a) = with_kernel(|k| k.create_channel_pair());
        let (ec4b, es4b) = with_kernel(|k| k.create_channel_pair());
        let mut fs_multi = ServiceFs::<1, 4, u64>::with_state(0);
        with_kernel(|k| {
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((2, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((0, vx_types::ZX_CHANNEL_PEER_CLOSED)));
        });
        assert!(
            fs_multi
                .serve_with(OutgoingDir::from_channel(ds4), |r| {
                    r.add_channel(es4a, |st, _| {
                        *st += 1;
                        Err(Status::PEER_CLOSED)
                    })?;
                    r.add_channel(es4b, |st, _| {
                        *st += 10;
                        Err(Status::PEER_CLOSED)
                    })
                })
                .is_ok()
        );
        assert_eq!(*fs_multi.state(), 11);
        drop((dc2, dc3, ec3, dc4, ec4a, ec4b, fs_full, fs_multi));

        drop(core);
        drop(svc_client);
        drop(dir_client);
    }
    with_kernel(|k| k.assert_clean());
}

#[test]
fn service_fs_core_rejects_stateful_entry_at_max_stateful_services() {
    let mut entries =
        [ServiceEntry::new("", DEFAULT_SERVICE_RIGHTS, dummy_service_rx, core::ptr::null_mut());
            MAX_STATEFUL_SERVICES + 1];
    let mut slots = [const { ReceiverSlot::EMPTY }; 1];
    let mut dir_buf_storage = IoBuf::<64>::uninit();
    let mut core = ServiceFsCore::new(&mut entries, &mut slots, dir_buf_storage.as_zeroed_mut());

    let entry = ServiceEntry::new(
        "fuchsia.test.Svc",
        DEFAULT_SERVICE_RIGHTS,
        dummy_service_rx,
        core::ptr::null_mut(),
    );
    for _ in 0..MAX_STATEFUL_SERVICES {
        // SAFETY: `dummy_service_rx` ignores its bound state pointer.
        assert!(unsafe { core.add_entry(&entry, true) }.is_ok());
    }
    assert_eq!(core.len(), MAX_STATEFUL_SERVICES);
    assert_eq!(
        // SAFETY: `dummy_service_rx` ignores its bound state pointer.
        unsafe { core.add_entry(&entry, true) }.unwrap_err().into_raw(),
        Status::NO_RESOURCES.into_raw(),
    );
    assert_eq!(core.len(), MAX_STATEFUL_SERVICES);
    // SAFETY: `dummy_service_rx` ignores its null context pointer.
    assert!(unsafe { core.add_entry(&entry, false) }.is_ok());
    assert_eq!(core.len(), MAX_STATEFUL_SERVICES + 1);
}

#[test]
fn outgoing_open_event_layout_and_drop_idempotent() {
    assert_eq!(size_of::<OutgoingOpenEvent>(), 16);
    assert_eq!(align_of::<OutgoingOpenEvent>(), 8);
    with_kernel(|k| k.reset());
    {
        let (e0, e1) = with_kernel(|k| k.create_channel_pair());
        let e0_raw = e0.raw_handle();
        {
            let ev = OutgoingOpenEvent::opened(12, e0);
            assert!(!ev.is_retry());
        }
        assert!(!with_kernel(|k| k.live.contains_key(&e0_raw)));
        drop(e1);
    }
    with_kernel(|k| k.assert_clean());
}

fn encode_raw_open(path: &[u8], flags: u64) -> Vec<u8> {
    let padded_path = (path.len() + 7) & !7;
    let mut buf = vec![0u8; FIDL_HEADER_SIZE + 48 + padded_path];
    assert!(write_header(&mut buf, 0, DIRECTORY_OPEN_ORDINAL, true));
    let body = &mut buf[FIDL_HEADER_SIZE..FIDL_HEADER_SIZE + 48];
    body[0..8].copy_from_slice(&(path.len() as u64).to_le_bytes());
    body[8..16].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    body[16..24].copy_from_slice(&flags.to_le_bytes());
    body[32..40].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    body[40..44].copy_from_slice(&FIDL_HANDLE_PRESENT.to_le_bytes());
    buf[FIDL_HEADER_SIZE + 48..FIDL_HEADER_SIZE + 48 + path.len()].copy_from_slice(path);
    buf
}

#[test]
fn match_service_path_checks_prefix_exact_bytes_and_canonicality() {
    assert!(match_service_path(b"svc/fuchsia.examples.Echo", b"fuchsia.examples.Echo"));
    assert!(match_service_path(b"svc/a", b"a"));
    assert!(!match_service_path(b"fuchsia.examples.Echo", b"fuchsia.examples.Echo"));
    assert!(!match_service_path(b"out/fuchsia.examples.Echo", b"fuchsia.examples.Echo"));
    assert!(!match_service_path(b"SVC/fuchsia.examples.Echo", b"fuchsia.examples.Echo"));
    assert!(!match_service_path(b"svc/", b""));
    assert!(!match_service_path(b"svc", b""));
    assert!(!match_service_path(b"svc/fuchsia.examples.Echo2", b"fuchsia.examples.Echo"));
    assert!(!match_service_path(b"svc/fuchsia.examples.Ech", b"fuchsia.examples.Echo"));
    assert!(!match_service_path(b"svc/.", b"."));
    assert!(!match_service_path(b"svc/..", b".."));
    assert!(!match_service_path(b"svc/a//b", b"a//b"));
    assert!(!match_service_path(b"svc/a/", b"a/"));
    assert!(!match_service_path(b"svc/a\0b", b"a\0b"));
    assert!(!match_service_path(&[b's', b'v', b'c', b'/', 0xff], &[0xff]));
}

#[test]
fn directory_ctx_lookup_accept_install_and_on_directory() {
    assert_eq!(size_of::<ServiceEntry>(), 40);
    assert_eq!(align_of::<ServiceEntry>(), 8);
    assert_eq!(size_of::<DirectoryCtx<'_>>(), 32);
    assert_eq!(align_of::<DirectoryCtx<'_>>(), 8);

    with_kernel(|k| k.reset());
    let port = with_kernel(|k| k.create_port());
    let (dir_client, dir_chan) = with_kernel(|k| k.create_channel_pair());
    let h_dir = dir_chan.raw_handle();

    let entries = [ServiceEntry::new(
        "fuchsia.examples.Echo",
        DEFAULT_SERVICE_RIGHTS,
        dummy_child_rx_a,
        core::ptr::null_mut(),
    )];
    let mut msg_buf = AlignedBuf::<256>::uninit();
    let mut dir_ctx = DirectoryCtx::new(&entries, msg_buf.as_zeroed_mut());
    assert_eq!(dir_ctx.lookup_service(b"svc/fuchsia.examples.Echo"), Some(0));
    assert_eq!(dir_ctx.lookup_service(b"svc/fuchsia.unknown.Protocol"), None);
    assert_eq!(dir_ctx.lookup_service(b"svc/.."), None);

    let mut slots = [const { ReceiverSlot::EMPTY }; 2];
    let h_denied = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, Rights::READ.bits()));
    let chan_denied = unsafe { Channel::from_raw(h_denied) };
    assert!(
        accept_channel(&port, &mut slots, chan_denied, Rights::READ, &entries[0])
            == Err(Status::ACCESS_DENIED)
    );
    assert!(with_kernel(|k| !k.live.contains_key(&h_denied)));

    let h_ok = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits()));
    let chan_ok = unsafe { Channel::from_raw(h_ok) };
    assert!(
        accept_channel(&port, &mut slots, chan_ok, DEFAULT_SERVICE_RIGHTS, &entries[0]) == Ok(0)
    );
    let slot0_gen = slots[0].generation();
    assert_ne!(slot0_gen, 0);
    with_kernel(|k| {
        assert_eq!(k.waits.len(), 1);
        assert_eq!(vx_async::decode_port_key(k.waits[0].key), (slot0_gen, 0));
        assert_eq!(k.waits[0].signals, CHANNEL_WAIT_SIGNALS.bits());
    });

    // Aliasing an active slot handle must not close the active slot.
    let aliased = unsafe { Channel::from_raw(h_ok) };
    install_opened_channel(&port, &mut slots, &entries, aliased, DEFAULT_SERVICE_RIGHTS, 0);
    assert!(with_kernel(|k| k.live.contains_key(&h_ok)));
    assert!(slots[1].is_empty());

    // OOB entry index closes handle cleanly.
    let h_oob = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits()));
    install_opened_channel(
        &port,
        &mut slots,
        &entries,
        unsafe { Channel::from_raw(h_oob) },
        DEFAULT_SERVICE_RIGHTS,
        99,
    );
    assert!(with_kernel(|k| !k.live.contains_key(&h_oob)));
    slots[0].clear();

    // Non-readable or null ctx => Close; SHOULD_WAIT => Rearm.
    let ctx_ptr = dir_ctx.as_ctx_ptr();
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_PEER_CLOSED,
                ctx_ptr,
            )
        } == PacketAction::Close
    );
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                core::ptr::null_mut(),
            )
        } == PacketAction::Close
    );
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Rearm
    );

    // Valid open -> installed into slot 0.
    let h_svc = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits()));
    with_kernel(|k| {
        k.channels.get_mut(&h_dir).unwrap().queue.push_back(QueuedMsg {
            bytes: encode_raw_open(b"svc/fuchsia.examples.Echo", 0),
            handles: vec![(h_svc, ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits())],
        });
    });
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Rearm
    );
    assert_eq!(slots[0].raw_handle(), h_svc);

    // Unknown service -> closed cleanly, Rearm.
    let h_unk = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits()));
    with_kernel(|k| {
        k.channels.get_mut(&h_dir).unwrap().queue.push_back(QueuedMsg {
            bytes: encode_raw_open(b"svc/fuchsia.unknown.Svc", 0),
            handles: vec![(h_unk, ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits())],
        });
    });
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Rearm
    );
    assert!(with_kernel(|k| !k.live.contains_key(&h_unk)));

    // Non-Open two-way call (e.g. Query/GetAttributes/ReadDirents) -> Close so caller doesn't hang.
    with_kernel(|k| {
        let mut query = vec![0u8; 16];
        query[0..4].copy_from_slice(&1u32.to_le_bytes());
        query[8..16].copy_from_slice(&0x1234_5678u64.to_le_bytes());
        k.channels
            .get_mut(&h_dir)
            .unwrap()
            .queue
            .push_back(QueuedMsg { bytes: query, handles: vec![] });
    });
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Close
    );

    // Echoed `h_dir` self-alias -> Rearm without closing `h_dir`.
    with_kernel(|k| {
        k.channels.get_mut(&h_dir).unwrap().queue.push_back(QueuedMsg {
            bytes: vec![0u8; 16],
            handles: vec![(h_dir, ZX_OBJ_TYPE_CHANNEL, DEFAULT_SERVICE_RIGHTS.bits())],
        });
    });
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Rearm
    );
    assert!(with_kernel(|k| k.live.contains_key(&h_dir)));

    // Peer closed -> Close.
    drop(dir_client);
    assert!(
        unsafe {
            DirectoryCtx::on_directory(
                &port,
                &mut slots,
                0,
                dir_chan.as_handle_ref(),
                Signals::CHANNEL_READABLE,
                ctx_ptr,
            )
        } == PacketAction::Close
    );

    drop(slots);
    drop(dir_chan);
    drop(port);
    with_kernel(|k| k.assert_clean());
}

#[test]
fn service_reactor_state_mut_and_borrowed_env_channels() {
    struct Env {
        tag: u64,
        plain_hits: Cell<u64>,
        spawns: RefCell<VecDeque<Handle>>,
    }
    thread_local! {
        static CHILD_HITS: Cell<u32> = const { Cell::new(0) };
    }
    CHILD_HITS.with(|h| h.set(0));

    with_kernel(|k| k.reset());
    {
        let (dc, ds) = with_kernel(|k| k.create_channel_pair());
        let (pc, ps) = with_kernel(|k| k.create_channel_pair());
        let (sc, ss) = with_kernel(|k| k.create_channel_pair());
        let (c0_client, c0_server) = with_kernel(|k| k.create_channel_pair());
        let (c1_client, c1_server) = with_kernel(|k| k.create_channel_pair());
        let (c2_client, c2_server) = with_kernel(|k| k.create_channel_pair());
        let c0_raw = c0_server.raw_handle();
        let c1_raw = c1_server.raw_handle();
        let c2_raw = c2_server.raw_handle();

        let env = Env {
            tag: 7,
            plain_hits: Cell::new(0),
            spawns: RefCell::new(VecDeque::from([
                Handle::try_from(c0_server.into_handle()).ok().unwrap(),
                Handle::try_from(c1_server.into_handle()).ok().unwrap(),
                Handle::try_from(c2_server.into_handle()).ok().unwrap(),
            ])),
        };

        // Queue: plain channel (slot 1) readable -> re-arm, then peer-closed;
        // spawning channel (slot 2) readable 3x with MAX_CHILD_SLOTS=2 (spawns c0, c1,
        // drops excess c2), then c0 (slot 3) readable -> close, then dir (slot 0)
        // and spawning channel (slot 2) peer-closed.
        let mut fs = ServiceFs::<1, 8, (u64, Option<Channel>)>::with_state((3, Some(ps)));
        with_kernel(|k| {
            // Leave a dummy message on `c0` so the child handler returns `Ok(true)`.
            k.channels
                .get_mut(&c0_raw)
                .unwrap()
                .queue
                .push_back(QueuedMsg { bytes: vec![1, 2, 3, 4], handles: vec![] });
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((1, vx_types::ZX_CHANNEL_PEER_CLOSED)));
            k.port_packets.push_back(Ok((2, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((2, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((2, ZX_CHANNEL_READABLE)));
            k.port_packets.push_back(Ok((1, ZX_CHANNEL_READABLE))); // c0 reused freed slot 1
            k.port_packets.push_back(Ok((2, vx_types::ZX_CHANNEL_PEER_CLOSED)));
            k.port_packets.push_back(Ok((0, vx_types::ZX_CHANNEL_PEER_CLOSED)));
            k.port_packets.push_back(Ok((3, vx_types::ZX_CHANNEL_PEER_CLOSED))); // c1 in slot 3
        });

        let res = fs.serve_with(OutgoingDir::from_channel(ds), |r| {
            r.state_mut().0 += 10;
            let taken = r.state_mut().1.take().expect("owned channel in state");
            r.add_channel_with(taken, &env, |e, _| {
                e.plain_hits.set(e.plain_hits.get() + e.tag);
                Ok(true)
            })?;
            r.add_spawning_channel_with::<2, _, _, _>(
                ss,
                &env,
                |e, _| Ok(e.spawns.borrow_mut().pop_front()),
                |ch| {
                    let drained = with_kernel(|k| {
                        k.channels
                            .get_mut(&ch.raw_handle())
                            .and_then(|c| c.queue.pop_front())
                            .is_some()
                    });
                    if drained {
                        CHILD_HITS.with(|h| h.set(h.get() + 1));
                    }
                    Ok(drained)
                },
            )
        });
        assert!(res.is_ok());
        assert_eq!(fs.state().0, 13);
        assert!(fs.state().1.is_none());
        assert_eq!(env.plain_hits.get(), 7);
        assert!(env.spawns.borrow().is_empty());
        assert_eq!(CHILD_HITS.with(Cell::get), 1);
        // Excess c2 was dropped immediately by the cap (before c0 and c1 closed),
        // and all three child handles were closed with zero leaks.
        with_kernel(|k| {
            assert!(!k.live.contains_key(&c0_raw));
            assert!(!k.live.contains_key(&c1_raw));
            assert!(!k.live.contains_key(&c2_raw));
            let pos = |h| k.closed_handles.iter().position(|x| *x == h).expect("closed handle");
            assert!(pos(c2_raw) < pos(c0_raw));
            assert!(pos(c0_raw) < pos(c1_raw));
        });
        drop((dc, pc, sc, c0_client, c1_client, c2_client, fs));
    }
    with_kernel(|k| k.assert_clean());
}

#[test]
fn test_add_fidl_service_capacity_results() {
    struct DummyMarker;
    impl vx_fidl::FidlProtocol for DummyMarker {
        const PROTOCOL_NAME: &'static str = "test.Dummy";
        const MAX_MSG_BYTES: usize = 16;
        const MAX_HANDLES: usize = 0;
        type MsgBuf = [u64; 2];
        type HandleBuf = [vx_zx::HandleInfo; 0];
        type Request<'a> = ();
        type ControlHandle<'a> = ();
        fn init_handle_buf() -> Self::HandleBuf {
            []
        }
        fn handle_buf_slice(buf: &mut Self::HandleBuf) -> &mut [vx_zx::HandleInfo] {
            buf
        }
        fn decode<'a>(
            _chan: vx_zx::HandleRef<'a>,
            _msg: &'a [u8],
            _handles: &'a mut [vx_zx::HandleInfo],
        ) -> Option<()> {
            None
        }
        fn control_handle<'a>(_chan: vx_zx::HandleRef<'a>) {}
    }

    let mut stateless = ServiceFs::<1, 1>::new();
    assert!(stateless.add_fidl_service(DummyMarker, |(), ()| Ok(())).is_ok());
    assert!(matches!(
        stateless.add_fidl_service(DummyMarker, |(), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));
    assert!(matches!(
        stateless.add_fidl_service_with_buf::<16, _, _>(DummyMarker, |(), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));

    let mut stateful = ServiceFs::<1, 1, u32>::with_state(0);
    assert!(stateful.add_fidl_service_with_state(DummyMarker, |_, (), ()| Ok(())).is_ok());
    assert!(matches!(
        stateful.add_fidl_service_with_state(DummyMarker, |_, (), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));
    assert!(matches!(
        stateful.add_fidl_service_with_state_and_buf::<16, _, _>(DummyMarker, |_, (), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));

    struct DummySession;
    impl PerConnectionSession for DummySession {
        fn reset(&mut self) {}
    }
    let mut per_conn =
        ServiceFs::<1, 1, SessionPool<DummySession, 1>>::with_sessions(SessionPool::new([
            DummySession,
        ]));
    assert!(per_conn.add_fidl_service_per_connection(DummyMarker, |_, (), ()| Ok(())).is_ok());
    assert!(matches!(
        per_conn.add_fidl_service_per_connection(DummyMarker, |_, (), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));
    assert!(matches!(
        per_conn
            .add_fidl_service_per_connection_bounded::<16, _, _>(DummyMarker, |_, (), ()| Ok(())),
        Err(st) if st == Status::NO_RESOURCES
    ));
}
