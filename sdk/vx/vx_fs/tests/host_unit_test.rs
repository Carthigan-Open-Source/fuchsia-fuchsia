// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Comprehensive native host unit tests for `//sdk/vx/vx_fs`:
//! 1. Exact `#[repr(C)]` ABI layouts (`SeekOrigin`, `Stream`, `File`).
//! 2. RAII drop ordering: **stream MUST close strictly before channel** per `fuchsia.io/file.fidl`.
//! 3. `zx::Stream` fast path (`read`, `read_at`, `write`, `write_at`, `seek`, `read_to_buf`,
//!    `write_all`) via both `open_file` and `open_file_on_port` (0 FIDL I/O RPCs!).
//! 4. `FileAsyncProxy` fallback path (`stream == None`): multi-chunk `read`, `read_at`, `write`,
//!    `write_at`, `seek`, `read_to_buf` (> `FIDL_IO_CHUNK_BYTES`), `write_all`, server errors,
//!    and **zero** blocking `zx_channel_call`.
//! 5. Bounded reads, missing file epitaph (`Status::NOT_FOUND`), wrong representation type,
//!    invalid path rejection, observer handle cleanup, `DirentIter`, `read_dirents_chunk`,
//!    deadline forwarding, and strict zero-leak verification!

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::mem::size_of;
use std::rc::Rc;

use fidl_fuchsia_io::{DirectoryRequest, Flags as VfsFlags, decode_directory_request};
use vx_fidl_async_client::FIDL_ORDINAL_EPITAPH;
use vx_fidl_wire::{FIDL_ALLOC_PRESENT, FIDL_HANDLE_PRESENT, FIDL_HEADER_SIZE, write_header};
use vx_fs::directory::{
    Dirent, DirentIter, dirent_type_from_u8, open_entry, open_file, open_file_into,
    open_file_on_port, open_file_on_port_into, open_file_read_only, read_dirents_chunk, read_file,
    read_file_bounded, write_file,
};
use vx_fs::file::File;
use vx_fs::{DirentType, Flags, SeekOrigin};
use vx_zx::sys::{
    ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_ERR_ACCESS_DENIED, ZX_ERR_BAD_HANDLE,
    ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_FOUND, ZX_ERR_NOT_SUPPORTED,
    ZX_ERR_OUT_OF_RANGE, ZX_ERR_PEER_CLOSED, ZX_ERR_SHOULD_WAIT, ZX_ERR_TIMED_OUT,
    ZX_HANDLE_INVALID, ZX_HANDLE_OP_DUPLICATE, ZX_HANDLE_OP_MOVE, ZX_OBJ_TYPE_CHANNEL,
    ZX_OBJ_TYPE_EVENT, ZX_OBJ_TYPE_PORT, ZX_OBJ_TYPE_STREAM, ZX_OK, ZX_PKT_TYPE_SIGNAL_ONE,
    ZX_RIGHT_SAME_RIGHTS, ZX_STREAM_SEEK_ORIGIN_CURRENT, ZX_STREAM_SEEK_ORIGIN_END,
    ZX_STREAM_SEEK_ORIGIN_START, ZX_TIME_INFINITE, ZxChannelCallArgs, ZxHandle,
    ZxHandleDisposition, ZxHandleInfo, ZxIovec as RawZxIovec, ZxObjType, ZxOff, ZxPacketSignal,
    ZxPortPacket, ZxRights, ZxSignals, ZxStatus, ZxStreamSeekOrigin, ZxTime,
};
use vx_zx::{Channel, Handle, HandleInfo, Port, Status, ZX_CHANNEL_READ_MAY_DISCARD};

const MOCK_NODE_ON_REPRESENTATION_ORDINAL: u64 = 0x5cb4_0567_d80a_510c;
const MOCK_FILE_READ_ORDINAL: u64 = 0x057e_419a_298c_8ede;
const MOCK_FILE_READ_AT_ORDINAL: u64 = 0x1607_a293_a60d_723e;
const MOCK_FILE_WRITE_ORDINAL: u64 = 0x6a31_4378_3246_9f82;
const MOCK_FILE_WRITE_AT_ORDINAL: u64 = 0x793e_efc0_045e_792b;
const MOCK_FILE_SEEK_ORDINAL: u64 = 0x7807_9168_162c_5207;
const MOCK_DIRECTORY_READ_DIRENTS_ORDINAL: u64 = 0x3582_806b_f27f_aa0a;
const MOCK_REPRESENTATION_ORDINAL_FILE: u64 = 3;
const MOCK_FIDL_IO_CHUNK_BYTES: usize = 512;
const MOCK_OPEN_PATH_MAX_LEN: usize = 256;

// ============================================================================
// In-Memory Mock Zircon Kernel (Channels + Ports + Streams + Drop-Order Log)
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

struct MockStream {
    data: Vec<u8>,
    offset: usize,
    writable: bool,
}

struct PendingWait {
    handle: ZxHandle,
    port: ZxHandle,
    key: u64,
    signals: ZxSignals,
}

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live: BTreeMap<ZxHandle, (ZxObjType, ZxRights)>,
    channels: BTreeMap<ZxHandle, MockChannel>,
    streams: BTreeMap<ZxHandle, MockStream>,
    ports: BTreeMap<ZxHandle, VecDeque<ZxPortPacket>>,
    waits: Vec<PendingWait>,
    close_order: Vec<ZxHandle>,
    server_handles: Vec<ZxHandle>,
    wait_deadlines: Vec<ZxTime>,
    stream_ops_count: usize,
    duplicate_count: usize,
    channel_call_count: usize,
    // Optional callback invoked whenever a message is written onto a server channel
    // so tests can run an inline mock `fuchsia.io` server without threads!
    server_hook: Option<Box<dyn FnMut(&mut MockKernel, ZxHandle)>>,
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
        self.next_handle = 100;
    }

    fn record_server(&mut self, h: ZxHandle) {
        self.server_handles.push(h);
    }

    fn close_recorded_servers(&mut self) {
        let servers = core::mem::take(&mut self.server_handles);
        for h in servers {
            let _ = self.close_raw(h);
        }
    }

    fn alloc(&mut self, ty: ZxObjType, rights: ZxRights) -> ZxHandle {
        let h = self.next_handle;
        self.next_handle += 1;
        self.live.insert(h, (ty, rights));
        h
    }

    fn create_channel_pair(&mut self) -> (ZxHandle, ZxHandle) {
        let a = self.alloc(ZX_OBJ_TYPE_CHANNEL, ZX_RIGHT_SAME_RIGHTS);
        let b = self.alloc(ZX_OBJ_TYPE_CHANNEL, ZX_RIGHT_SAME_RIGHTS);
        self.channels.insert(a, MockChannel { peer: Some(b), queue: VecDeque::new() });
        self.channels.insert(b, MockChannel { peer: Some(a), queue: VecDeque::new() });
        (a, b)
    }

    fn create_stream(&mut self, data: Vec<u8>, writable: bool) -> ZxHandle {
        let h = self.alloc(ZX_OBJ_TYPE_STREAM, ZX_RIGHT_SAME_RIGHTS);
        self.streams.insert(h, MockStream { data, offset: 0, writable });
        h
    }

    fn channel_signals(&self, h: ZxHandle) -> ZxSignals {
        let Some(ch) = self.channels.get(&h) else {
            return 0;
        };
        let mut sig = 0;
        if !ch.queue.is_empty() {
            sig |= ZX_CHANNEL_READABLE;
        }
        if ch.peer.is_none() {
            sig |= ZX_CHANNEL_PEER_CLOSED;
        }
        sig
    }

    fn fire_waits(&mut self, h: ZxHandle) {
        let obs = self.channel_signals(h);
        let pending = core::mem::take(&mut self.waits);
        let mut keep = Vec::new();
        for w in pending {
            if w.handle == h && (obs & w.signals) != 0 {
                if let Some(q) = self.ports.get_mut(&w.port) {
                    q.push_back(ZxPortPacket {
                        key: w.key,
                        pkt_type: ZX_PKT_TYPE_SIGNAL_ONE,
                        status: ZX_OK,
                        signal: ZxPacketSignal {
                            trigger: w.signals,
                            observed: obs,
                            count: 1,
                            timestamp: 0,
                            reserved1: 0,
                        },
                    });
                }
            } else {
                keep.push(w);
            }
        }
        self.waits = keep;
    }

    fn enqueue_to_peer(&mut self, src: ZxHandle, msg: QueuedMsg) -> ZxStatus {
        let Some(peer) = self.channels.get(&src).and_then(|c| c.peer) else {
            // Close handles carried in undeliverable message.
            for (h, _, _) in msg.handles {
                self.close_raw(h);
            }
            return ZX_ERR_PEER_CLOSED;
        };
        if let Some(p) = self.channels.get_mut(&peer) {
            p.queue.push_back(msg);
        }
        self.fire_waits(peer);
        if let Some(mut hook) = self.server_hook.take() {
            hook(self, peer);
            self.server_hook = Some(hook);
        }
        ZX_OK
    }

    fn close_raw(&mut self, h: ZxHandle) -> ZxStatus {
        if h == ZX_HANDLE_INVALID {
            return ZX_OK;
        }
        if self.live.remove(&h).is_none() {
            return ZX_ERR_BAD_HANDLE;
        }
        self.close_order.push(h);
        self.streams.remove(&h);
        self.ports.remove(&h);
        if let Some(ch) = self.channels.remove(&h) {
            // Close any queued unread handles.
            for m in ch.queue {
                for (qh, _, _) in m.handles {
                    self.close_raw(qh);
                }
            }
            if let Some(peer) = ch.peer {
                if let Some(pch) = self.channels.get_mut(&peer) {
                    pch.peer = None;
                }
                self.fire_waits(peer);
            }
        }
        ZX_OK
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
    with_kernel(|k| k.close_raw(handle))
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_replace(
    handle: ZxHandle,
    rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        let Some(&(ty, old_rights)) = k.live.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let new_rights =
            if rights == vx_zx::Rights::SAME_RIGHTS.bits() { old_rights } else { rights };
        k.live.insert(handle, (ty, new_rights));
        unsafe { *out = handle };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_duplicate(
    handle: ZxHandle,
    _rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        k.duplicate_count += 1;
        let Some(&(ty, rights)) = k.live.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let dup = k.alloc(ty, rights);
        unsafe { *out = dup };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_create(
    _options: u32,
    out0: *mut ZxHandle,
    out1: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        let (a, b) = k.create_channel_pair();
        unsafe {
            *out0 = a;
            *out1 = b;
        }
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
    with_kernel(|k| {
        let payload = if num_bytes > 0 && !bytes.is_null() {
            unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
        } else {
            Vec::new()
        };
        let mut hs = Vec::new();
        if num_handles > 0 && !handles.is_null() {
            let raw = unsafe { core::slice::from_raw_parts(handles, num_handles as usize) };
            for &h in raw {
                let (ty, r) = k.live.get(&h).copied().unwrap_or((0, 0));
                hs.push((h, ty, r));
            }
        }
        if !k.channels.contains_key(&handle) {
            for (h, _, _) in hs {
                k.close_raw(h);
            }
            return ZX_ERR_BAD_HANDLE;
        }
        k.enqueue_to_peer(handle, QueuedMsg { bytes: payload, handles: hs })
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write_etc(
    handle: ZxHandle,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *mut ZxHandleDisposition,
    num_handles: u32,
) -> ZxStatus {
    with_kernel(|k| {
        let payload = if num_bytes > 0 && !bytes.is_null() {
            unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
        } else {
            Vec::new()
        };
        let mut hs = Vec::new();
        if num_handles > 0 && !handles.is_null() {
            let disps = unsafe { core::slice::from_raw_parts_mut(handles, num_handles as usize) };
            for d in disps.iter_mut() {
                d.result = ZX_OK;
                let h = if d.operation == ZX_HANDLE_OP_DUPLICATE {
                    let (ty, r) = k.live.get(&d.handle).copied().unwrap_or((0, 0));
                    k.alloc(ty, r)
                } else {
                    assert_eq!(d.operation, ZX_HANDLE_OP_MOVE);
                    d.handle
                };
                let (ty, r) = k.live.get(&h).copied().unwrap_or((0, 0));
                hs.push((h, ty, r));
            }
        }
        if !k.channels.contains_key(&handle) {
            for (h, _, _) in hs {
                k.close_raw(h);
            }
            return ZX_ERR_BAD_HANDLE;
        }
        k.enqueue_to_peer(handle, QueuedMsg { bytes: payload, handles: hs })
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
    if (options & !ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
        return ZX_ERR_NOT_SUPPORTED;
    }
    with_kernel(|k| {
        let msg = {
            let Some(ch) = k.channels.get_mut(&handle) else {
                return ZX_ERR_BAD_HANDLE;
            };
            let Some(msg) = ch.queue.pop_front() else {
                return if ch.peer.is_none() { ZX_ERR_PEER_CLOSED } else { ZX_ERR_SHOULD_WAIT };
            };
            msg
        };
        unsafe {
            *actual_bytes = msg.bytes.len() as u32;
            *actual_handles = msg.handles.len() as u32;
        }
        if msg.bytes.len() > num_bytes as usize || msg.handles.len() > num_handles as usize {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                for (h, _, _) in msg.handles {
                    k.close_raw(h);
                }
            } else if let Some(ch) = k.channels.get_mut(&handle) {
                ch.queue.push_front(msg);
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        if !msg.bytes.is_empty() {
            unsafe {
                core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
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
pub extern "C" fn zx_channel_call(
    _handle: ZxHandle,
    _options: u32,
    _deadline: ZxTime,
    _args: *const ZxChannelCallArgs,
    _actual_bytes: *mut u32,
    _actual_handles: *mut u32,
) -> ZxStatus {
    with_kernel(|k| {
        k.channel_call_count += 1;
        panic!("vx_fs MUST NEVER invoke blocking zx_channel_call!");
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_one(
    handle: ZxHandle,
    signals: ZxSignals,
    deadline: ZxTime,
    observed: *mut ZxSignals,
) -> ZxStatus {
    with_kernel(|k| {
        k.wait_deadlines.push(deadline);
        if !k.live.contains_key(&handle) {
            return ZX_ERR_BAD_HANDLE;
        }
        let obs = k.channel_signals(handle);
        unsafe { *observed = obs };
        if (obs & signals) != 0 { ZX_OK } else { ZX_ERR_TIMED_OUT }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_create(_options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        let h = k.alloc(ZX_OBJ_TYPE_PORT, ZX_RIGHT_SAME_RIGHTS);
        k.ports.insert(h, VecDeque::new());
        unsafe { *out = h };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_async(
    handle: ZxHandle,
    port: ZxHandle,
    key: u64,
    signals: ZxSignals,
    _options: u32,
) -> ZxStatus {
    with_kernel(|k| {
        if !k.live.contains_key(&handle) || !k.ports.contains_key(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.waits.push(PendingWait { handle, port, key, signals });
        k.fire_waits(handle);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_wait(
    handle: ZxHandle,
    deadline: ZxTime,
    packet: *mut ZxPortPacket,
) -> ZxStatus {
    with_kernel(|k| {
        k.wait_deadlines.push(deadline);
        let Some(q) = k.ports.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        match q.pop_front() {
            Some(pkt) => {
                unsafe { *packet = pkt };
                ZX_OK
            }
            None => ZX_ERR_TIMED_OUT,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(port: ZxHandle, _options: u32, key: u64) -> ZxStatus {
    with_kernel(|k| {
        if !k.ports.contains_key(&port) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.waits.retain(|w| !(w.port == port && w.key == key));
        if let Some(q) = k.ports.get_mut(&port) {
            q.retain(|p| p.key != key);
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_stream_readv(
    handle: ZxHandle,
    _options: u32,
    vectors: *mut RawZxIovec,
    num_vectors: usize,
    actual: *mut usize,
) -> ZxStatus {
    with_kernel(|k| {
        k.stream_ops_count += 1;
        let Some(s) = k.streams.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let mut total = 0usize;
        if num_vectors > 0 && !vectors.is_null() {
            let iovs = unsafe { core::slice::from_raw_parts_mut(vectors, num_vectors) };
            for iov in iovs {
                if iov.capacity == 0 || iov.buffer.is_null() {
                    continue;
                }
                let avail = s.data.len().saturating_sub(s.offset);
                let n = avail.min(iov.capacity);
                if n > 0 {
                    let dst = unsafe { core::slice::from_raw_parts_mut(iov.buffer as *mut u8, n) };
                    dst.copy_from_slice(&s.data[s.offset..s.offset + n]);
                    s.offset += n;
                    total += n;
                }
            }
        }
        unsafe { *actual = total };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_stream_readv_at(
    handle: ZxHandle,
    _options: u32,
    offset: ZxOff,
    vectors: *mut RawZxIovec,
    num_vectors: usize,
    actual: *mut usize,
) -> ZxStatus {
    with_kernel(|k| {
        k.stream_ops_count += 1;
        let Some(s) = k.streams.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let mut pos = offset as usize;
        let mut total = 0usize;
        if num_vectors > 0 && !vectors.is_null() {
            let iovs = unsafe { core::slice::from_raw_parts_mut(vectors, num_vectors) };
            for iov in iovs {
                if iov.capacity == 0 || iov.buffer.is_null() {
                    continue;
                }
                let avail = s.data.len().saturating_sub(pos);
                let n = avail.min(iov.capacity);
                if n > 0 {
                    let dst = unsafe { core::slice::from_raw_parts_mut(iov.buffer as *mut u8, n) };
                    dst.copy_from_slice(&s.data[pos..pos + n]);
                    pos += n;
                    total += n;
                }
            }
        }
        unsafe { *actual = total };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_stream_writev(
    handle: ZxHandle,
    _options: u32,
    vectors: *const RawZxIovec,
    num_vectors: usize,
    actual: *mut usize,
) -> ZxStatus {
    with_kernel(|k| {
        k.stream_ops_count += 1;
        let Some(s) = k.streams.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if !s.writable {
            return ZX_ERR_ACCESS_DENIED;
        }
        let mut total = 0usize;
        if num_vectors > 0 && !vectors.is_null() {
            let iovs = unsafe { core::slice::from_raw_parts(vectors, num_vectors) };
            for iov in iovs {
                if iov.capacity == 0 || iov.buffer.is_null() {
                    continue;
                }
                let src = unsafe { core::slice::from_raw_parts(iov.buffer, iov.capacity) };
                let end = s.offset + src.len();
                if end > s.data.len() {
                    s.data.resize(end, 0);
                }
                s.data[s.offset..end].copy_from_slice(src);
                s.offset = end;
                total += src.len();
            }
        }
        unsafe { *actual = total };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_stream_writev_at(
    handle: ZxHandle,
    _options: u32,
    offset: ZxOff,
    vectors: *const RawZxIovec,
    num_vectors: usize,
    actual: *mut usize,
) -> ZxStatus {
    with_kernel(|k| {
        k.stream_ops_count += 1;
        let Some(s) = k.streams.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if !s.writable {
            return ZX_ERR_ACCESS_DENIED;
        }
        let mut pos = offset as usize;
        let mut total = 0usize;
        if num_vectors > 0 && !vectors.is_null() {
            let iovs = unsafe { core::slice::from_raw_parts(vectors, num_vectors) };
            for iov in iovs {
                if iov.capacity == 0 || iov.buffer.is_null() {
                    continue;
                }
                let src = unsafe { core::slice::from_raw_parts(iov.buffer, iov.capacity) };
                let end = pos + src.len();
                if end > s.data.len() {
                    s.data.resize(end, 0);
                }
                s.data[pos..end].copy_from_slice(src);
                pos = end;
                total += src.len();
            }
        }
        unsafe { *actual = total };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_stream_seek(
    handle: ZxHandle,
    whence: ZxStreamSeekOrigin,
    offset: i64,
    out_seek: *mut ZxOff,
) -> ZxStatus {
    with_kernel(|k| {
        k.stream_ops_count += 1;
        let Some(s) = k.streams.get_mut(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let base: i64 = match whence {
            ZX_STREAM_SEEK_ORIGIN_START => 0,
            ZX_STREAM_SEEK_ORIGIN_CURRENT => s.offset as i64,
            ZX_STREAM_SEEK_ORIGIN_END => s.data.len() as i64,
            _ => return ZX_ERR_INVALID_ARGS,
        };
        let next = base.checked_add(offset).unwrap_or(-1);
        if next < 0 {
            return ZX_ERR_INVALID_ARGS;
        }
        s.offset = next as usize;
        unsafe { *out_seek = next as ZxOff };
        ZX_OK
    })
}

// ============================================================================
// FIDL v2 Message Builders for Mock `fuchsia.io` Server
// ============================================================================

fn build_on_representation_file(
    is_append: bool,
    observer: Option<ZxHandle>,
    stream: Option<ZxHandle>,
) -> QueuedMsg {
    let mut handles = Vec::new();
    let max_ord: u64 = if stream.is_some() {
        3
    } else if observer.is_some() {
        2
    } else {
        1
    };
    let table_bytes = 16 + (max_ord as usize) * 8;
    let total_bytes = FIDL_HEADER_SIZE + 16 + table_bytes;
    let mut bytes = vec![0u8; total_bytes];
    assert!(write_header(&mut bytes, 0, MOCK_NODE_ON_REPRESENTATION_ORDINAL, false));
    // Union: ordinal = 3 (`Representation::file`), out-of-line envelope
    bytes[16..24].copy_from_slice(&MOCK_REPRESENTATION_ORDINAL_FILE.to_le_bytes());
    let num_handles = (observer.is_some() as u16) + (stream.is_some() as u16);
    bytes[24..28].copy_from_slice(&(table_bytes as u32).to_le_bytes());
    bytes[28..30].copy_from_slice(&num_handles.to_le_bytes());
    bytes[30..32].copy_from_slice(&0u16.to_le_bytes()); // OutOfLine flags = 0
    // Table header at offset 32
    bytes[32..40].copy_from_slice(&max_ord.to_le_bytes());
    bytes[40..48].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    // Ord 1: is_append (inline 1B bool)
    bytes[48] = if is_append { 1 } else { 0 };
    bytes[52..54].copy_from_slice(&0u16.to_le_bytes());
    bytes[54..56].copy_from_slice(&1u16.to_le_bytes()); // Inline flags = 1
    // Ord 2: observer (inline 4B handle if present)
    if let Some(obs_h) = observer {
        bytes[56..60].copy_from_slice(&FIDL_HANDLE_PRESENT.to_le_bytes());
        bytes[60..62].copy_from_slice(&1u16.to_le_bytes()); // 1 handle
        bytes[62..64].copy_from_slice(&1u16.to_le_bytes()); // Inline flags = 1
        handles.push((obs_h, ZX_OBJ_TYPE_EVENT, ZX_RIGHT_SAME_RIGHTS));
    }
    // Ord 3: stream (inline 4B handle if present)
    if let Some(str_h) = stream {
        bytes[64..68].copy_from_slice(&FIDL_HANDLE_PRESENT.to_le_bytes());
        bytes[68..70].copy_from_slice(&1u16.to_le_bytes()); // 1 handle
        bytes[70..72].copy_from_slice(&1u16.to_le_bytes()); // Inline flags = 1
        handles.push((str_h, ZX_OBJ_TYPE_STREAM, ZX_RIGHT_SAME_RIGHTS));
    }
    QueuedMsg { bytes, handles }
}

fn build_epitaph(status: ZxStatus) -> QueuedMsg {
    let mut bytes = vec![0u8; 24];
    assert!(write_header(&mut bytes, 0, FIDL_ORDINAL_EPITAPH, false));
    bytes[16..20].copy_from_slice(&(status as u32).to_le_bytes());
    QueuedMsg { bytes, handles: Vec::new() }
}

fn build_file_read_ok(txid: u32, ordinal: u64, data: &[u8]) -> QueuedMsg {
    let alen = (data.len() + 7) & !7;
    let env_bytes = 16 + alen;
    let mut bytes = vec![0u8; 16 + 16 + env_bytes];
    assert!(write_header(&mut bytes, txid, ordinal, false));
    bytes[16..24].copy_from_slice(&1u64.to_le_bytes()); // Result::Ok
    bytes[24..28].copy_from_slice(&(env_bytes as u32).to_le_bytes());
    bytes[32..40].copy_from_slice(&(data.len() as u64).to_le_bytes());
    bytes[40..48].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    bytes[48..48 + data.len()].copy_from_slice(data);
    QueuedMsg { bytes, handles: Vec::new() }
}

fn build_file_u64_ok(txid: u32, ordinal: u64, val: u64) -> QueuedMsg {
    let mut bytes = vec![0u8; 40];
    assert!(write_header(&mut bytes, txid, ordinal, false));
    bytes[16..24].copy_from_slice(&1u64.to_le_bytes()); // Result::Ok
    bytes[24..28].copy_from_slice(&8u32.to_le_bytes()); // 8 bytes out-of-line
    bytes[32..40].copy_from_slice(&val.to_le_bytes());
    QueuedMsg { bytes, handles: Vec::new() }
}

fn build_file_err(txid: u32, ordinal: u64, status: ZxStatus) -> QueuedMsg {
    let mut bytes = vec![0u8; 32];
    assert!(write_header(&mut bytes, txid, ordinal, false));
    bytes[16..24].copy_from_slice(&2u64.to_le_bytes()); // Result::Err
    bytes[24..28].copy_from_slice(&(status as u32).to_le_bytes());
    bytes[30..32].copy_from_slice(&1u16.to_le_bytes()); // Inline flags = 1
    QueuedMsg { bytes, handles: Vec::new() }
}

// ============================================================================
// Tests
// ============================================================================

fn ok<T>(res: Result<T, Status>, msg: &str) -> T {
    match res {
        Ok(v) => v,
        Err(st) => panic!("{msg}: status={}", st.into_raw()),
    }
}

#[test]
fn test_vx_fs_exact_abi_layouts() {
    assert_eq!(size_of::<SeekOrigin>(), 4);
    assert_eq!(size_of::<DirentType>(), 1);
}

#[test]
fn test_raii_drop_ordering_closes_stream_strictly_before_channel() {
    with_kernel(|k| k.reset());

    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let stream_h_box = Rc::new(RefCell::new(0u32));
    let obs_h_box = Rc::new(RefCell::new(0u32));
    let file_server_box = Rc::new(RefCell::new(0u32));

    // Inline mock directory server: validates `FLAG_SEND_REPRESENTATION | PROTOCOL_FILE`
    // and replies with `Node.OnRepresentation(FileInfo { is_append: true, observer, stream })`.
    let stream_h_copy = Rc::clone(&stream_h_box);
    let obs_h_copy = Rc::clone(&obs_h_box);
    let file_server_copy = Rc::clone(&file_server_box);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let mut hinfos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|&(h, ty, r)| unsafe {
                    core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                })
                .collect();
            let req =
                decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                    .expect("valid Directory.Open");
            match req {
                DirectoryRequest::Open { path, flags, object, .. } => {
                    assert_eq!(path, "config/version");
                    assert!(flags.contains(VfsFlags::FLAG_SEND_REPRESENTATION));
                    assert!(flags.contains(VfsFlags::PROTOCOL_FILE));
                    assert!(flags.contains(VfsFlags::PERM_READ_BYTES));
                    let srv_raw = object.into_raw();
                    *file_server_copy.borrow_mut() = srv_raw;
                    let obs_h = kern.alloc(ZX_OBJ_TYPE_EVENT, ZX_RIGHT_SAME_RIGHTS);
                    let str_h = kern.create_stream(b"2026-stage27\n".to_vec(), false);
                    *obs_h_copy.borrow_mut() = obs_h;
                    *stream_h_copy.borrow_mut() = str_h;
                    let repr = build_on_representation_file(true, Some(obs_h), Some(str_h));
                    let _ = kern.enqueue_to_peer(srv_raw, repr);
                }
                _ => panic!("expected Directory.Open"),
            }
        }));
    });

    let file = ok(
        open_file_read_only(&dir_chan, "config/version", ZX_TIME_INFINITE),
        "open_file_read_only",
    );
    assert!(file.has_stream());

    let chan_raw = file.channel().raw_handle();
    let stream_raw = file.stream().unwrap().raw_handle();

    let obs_h = *obs_h_box.borrow();
    assert_ne!(obs_h, 0);
    assert_eq!(*stream_h_box.borrow(), stream_raw);
    let file_server_h = *file_server_box.borrow();
    assert_ne!(file_server_h, 0);

    // Observer handle was NOT kept and MUST already be closed cleanly (0 leaks).
    with_kernel(|k| {
        assert!(!k.live.contains_key(&obs_h), "observer handle leaked");
        assert!(k.close_order.contains(&obs_h), "observer handle not closed");
        assert!(!k.close_order.contains(&stream_raw), "stream still open");
        assert!(!k.close_order.contains(&chan_raw), "channel still open");
        assert!(k.live.contains_key(&stream_raw));
        assert!(k.live.contains_key(&chan_raw));
    });

    // Drop `file`: stream MUST close strictly BEFORE channel!
    drop(file);
    with_kernel(|k| {
        let s_pos = k.close_order.iter().position(|&h| h == stream_raw).expect("stream closed");
        let c_pos = k.close_order.iter().position(|&h| h == chan_raw).expect("channel closed");
        assert!(
            s_pos < c_pos,
            "RAII drop ordering violated: stream closed at {s_pos}, channel closed at {c_pos}"
        );
    });

    // Clean teardown & strict 0-leak check (close only explicit server handles).
    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        k.close_raw(file_server_h);
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
        assert_eq!(k.channel_call_count, 0);
    });
}

#[test]
fn test_stream_fast_path_io_and_port_open() {
    with_kernel(|k| k.reset());

    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });
    let port = ok(Port::create(), "port");

    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let mut hinfos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|&(h, ty, r)| unsafe {
                    core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                })
                .collect();
            let req =
                decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                    .expect("valid Open");
            let DirectoryRequest::Open { object, .. } = req else {
                panic!("expected Directory.Open");
            };
            let srv_raw = object.into_raw();
            kern.record_server(srv_raw);
            let str_h = kern.create_stream(b"hello-world".to_vec(), true);
            let repr = build_on_representation_file(false, None, Some(str_h));
            let _ = kern.enqueue_to_peer(srv_raw, repr);
            // Close server end? Keep open while file lives (we'll clean up at end).
        }));
    });

    // Open via explicit `Port` (`open_file_on_port`): default `File` now uses `ZxStreamOps`
    // directly over safe `vx_zx::Stream` (`zx_stream_*`) with zero `.with_ops` override!
    let mut file = ok(
        open_file_on_port(
            &dir_chan,
            "cache/region",
            Flags::PERM_READ_BYTES | Flags::PERM_WRITE_BYTES,
            &port,
            0xBEEF,
            ZX_TIME_INFINITE,
        ),
        "open_file_on_port",
    );
    assert!(file.has_stream());
    with_kernel(|k| {
        assert_eq!(k.duplicate_count, 0, "send_open_file must NOT duplicate dir handle")
    });

    // 1. Sequential read + EOF.
    let mut buf = [0u8; 5];
    assert!(file.read(&mut buf, ZX_TIME_INFINITE) == Ok(5));
    assert_eq!(&buf, b"hello");

    // 2. Random-access read_at does NOT disturb seek offset (still at 5).
    let mut at_buf = [0u8; 5];
    assert!(file.read_at(6, &mut at_buf, ZX_TIME_INFINITE) == Ok(5));
    assert_eq!(&at_buf, b"world");

    // 3. Seek + write + write_at + full read_to_buf.
    assert!(file.seek(SeekOrigin::Start, 0, ZX_TIME_INFINITE) == Ok(0));
    assert!(file.write_at(6, b"curry", ZX_TIME_INFINITE) == Ok(5));
    let mut all = [0u8; 64];
    let n = ok(file.read_to_buf(&mut all, ZX_TIME_INFINITE), "read_to_buf");
    assert_eq!(&all[..n], b"hello-curry");

    // 4. Seek to end & append via `write_all`.
    assert!(file.seek(SeekOrigin::End, 0, ZX_TIME_INFINITE) == Ok(11));
    assert!(file.write_all(b"!", ZX_TIME_INFINITE) == Ok(()));
    assert!(file.seek(SeekOrigin::Start, 0, ZX_TIME_INFINITE) == Ok(0));
    let n2 = ok(file.read_to_buf(&mut all, ZX_TIME_INFINITE), "read_to_buf 2");
    assert_eq!(&all[..n2], b"hello-curry!");

    // 5. Bounded read stops cleanly at buffer capacity!
    assert!(file.seek(SeekOrigin::Start, 0, ZX_TIME_INFINITE) == Ok(0));
    let mut small = [0u8; 4];
    assert!(file.read_to_buf(&mut small, ZX_TIME_INFINITE) == Ok(4));
    assert_eq!(&small, b"hell");

    // Verify all I/O ran via `zx_stream_*` with zero `zx_channel_call`.
    with_kernel(|k| {
        assert!(k.stream_ops_count >= 9);
        assert_eq!(k.channel_call_count, 0);
    });

    drop(file);
    drop(port);
    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}

#[test]
fn test_fidl_fallback_path_multi_chunk_and_bounded_reads() {
    with_kernel(|k| k.reset());

    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    // 1,200-byte payload (> 2 * FIDL_IO_CHUNK_BYTES = 1024) to exercise multi-chunk fallback!
    let mut initial = Vec::with_capacity(1200);
    for i in 0..1200usize {
        initial.push(((i * 31 + 7) & 0xFF) as u8);
    }
    let server_data = RefCell::new(initial.clone());
    let server_offset = RefCell::new(0usize);
    let server_chan = RefCell::new(0u32);
    let fidl_ops = RefCell::new(0usize);

    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target == dir_s {
                let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
                let mut hinfos: Vec<HandleInfo> = msg
                    .handles
                    .iter()
                    .map(|&(h, ty, r)| unsafe {
                        core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                    })
                    .collect();
                let DirectoryRequest::Open { path, object, .. } =
                    decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                        .expect("Open")
                else {
                    panic!("expected Directory.Open");
                };
                let srv = object.into_raw();
                kern.record_server(srv);
                if path == "missing.txt" {
                    let _ = kern.enqueue_to_peer(srv, build_epitaph(ZX_ERR_NOT_FOUND));
                    kern.close_raw(srv);
                    return;
                }
                if path == "a_dir" {
                    // Send valid Representation::Directory(DirectoryInfo::EMPTY) -> WRONG_TYPE!
                    let mut bytes = vec![0u8; FIDL_HEADER_SIZE + 16 + 16];
                    assert!(write_header(
                        &mut bytes,
                        0,
                        MOCK_NODE_ON_REPRESENTATION_ORDINAL,
                        false
                    ));
                    bytes[16..24].copy_from_slice(&2u64.to_le_bytes()); // Representation::directory
                    bytes[24..28].copy_from_slice(&16u32.to_le_bytes()); // 16B empty table
                    bytes[32..40].copy_from_slice(&0u64.to_le_bytes()); // max_ordinal = 0
                    bytes[40..48].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
                    let _ = kern.enqueue_to_peer(srv, QueuedMsg { bytes, handles: Vec::new() });
                    kern.close_raw(srv);
                    return;
                }
                *server_chan.borrow_mut() = srv;
                *server_offset.borrow_mut() = 0;
                // Stream = None -> forces FileAsyncProxy fallback!
                let _ = kern.enqueue_to_peer(srv, build_on_representation_file(false, None, None));
                return;
            }
            if target == *server_chan.borrow() {
                let msg = kern.channels.get_mut(&target).unwrap().queue.pop_front().unwrap();
                *fidl_ops.borrow_mut() += 1;
                let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
                let ord = u64::from_le_bytes(msg.bytes[8..16].try_into().unwrap());
                let reply = match ord {
                    MOCK_FILE_READ_ORDINAL => {
                        let count =
                            u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                        let data = server_data.borrow();
                        let mut off = server_offset.borrow_mut();
                        let avail = data.len().saturating_sub(*off);
                        let n = avail.min(count);
                        let slice = &data[*off..*off + n];
                        *off += n;
                        build_file_read_ok(txid, ord, slice)
                    }
                    MOCK_FILE_READ_AT_ORDINAL => {
                        let count =
                            u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                        let at = u64::from_le_bytes(msg.bytes[24..32].try_into().unwrap()) as usize;
                        let data = server_data.borrow();
                        let avail = data.len().saturating_sub(at);
                        let n = avail.min(count);
                        build_file_read_ok(txid, ord, &data[at..at + n])
                    }
                    MOCK_FILE_WRITE_ORDINAL => {
                        let len =
                            u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                        let payload = &msg.bytes[32..32 + len];
                        let mut data = server_data.borrow_mut();
                        let mut off = server_offset.borrow_mut();
                        let end = *off + len;
                        if end > data.len() {
                            data.resize(end, 0);
                        }
                        data[*off..end].copy_from_slice(payload);
                        *off = end;
                        build_file_u64_ok(txid, ord, len as u64)
                    }
                    MOCK_FILE_WRITE_AT_ORDINAL => {
                        let len =
                            u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                        let at = u64::from_le_bytes(msg.bytes[32..40].try_into().unwrap()) as usize;
                        let payload = &msg.bytes[40..40 + len];
                        let mut data = server_data.borrow_mut();
                        let end = at + len;
                        if end > data.len() {
                            data.resize(end, 0);
                        }
                        data[at..end].copy_from_slice(payload);
                        build_file_u64_ok(txid, ord, len as u64)
                    }
                    MOCK_FILE_SEEK_ORDINAL => {
                        let origin = u32::from_le_bytes(msg.bytes[16..20].try_into().unwrap());
                        let delta = i64::from_le_bytes(msg.bytes[24..32].try_into().unwrap());
                        let data_len = server_data.borrow().len() as i64;
                        let mut off = server_offset.borrow_mut();
                        let base = match origin {
                            0 => 0,
                            1 => *off as i64,
                            2 => data_len,
                            _ => -1,
                        };
                        let next = base + delta;
                        if base < 0 || next < 0 {
                            build_file_err(txid, ord, ZX_ERR_OUT_OF_RANGE)
                        } else {
                            *off = next as usize;
                            build_file_u64_ok(txid, ord, next as u64)
                        }
                    }
                    _ => build_file_err(txid, ord, ZX_ERR_INVALID_ARGS),
                };
                let _ = kern.enqueue_to_peer(target, reply);
            }
        }));
    });

    // 1. Missing file epitaph -> Err(Status::NOT_FOUND), wrong type -> Err(Status::WRONG_TYPE),
    //    empty / overlong path -> Err(Status::INVALID_ARGS).
    assert!(
        open_file_read_only(&dir_chan, "missing.txt", ZX_TIME_INFINITE).err()
            == Some(Status::NOT_FOUND)
    );
    assert!(
        open_file_read_only(&dir_chan, "a_dir", ZX_TIME_INFINITE).err() == Some(Status::WRONG_TYPE)
    );
    assert!(
        open_file_read_only(&dir_chan, "", ZX_TIME_INFINITE).err() == Some(Status::INVALID_ARGS)
    );
    let long_path = "a".repeat(MOCK_OPEN_PATH_MAX_LEN + 1);
    assert!(
        open_file_read_only(&dir_chan, &long_path, ZX_TIME_INFINITE).err()
            == Some(Status::INVALID_ARGS)
    );

    // 2. Open fallback file (`stream == None`) and read entire 1,200 bytes across 3 chunks!
    let mut file = ok(
        open_file(
            &dir_chan,
            "data.bin",
            Flags::PERM_READ_BYTES | Flags::PERM_WRITE_BYTES,
            ZX_TIME_INFINITE,
        ),
        "open fallback file",
    );
    assert!(!file.has_stream());

    let mut dst = vec![0u8; 2048];
    let n = ok(file.read_to_buf(&mut dst, ZX_TIME_INFINITE), "multi-chunk read");
    assert_eq!(n, 1200);
    assert_eq!(&dst[..1200], &initial[..]);
    assert!(1200 > MOCK_FIDL_IO_CHUNK_BYTES * 2);

    // 3. Random-access `read_at` & `write_at` & `seek` (including error propagation).
    let mut mid = [0u8; 16];
    assert!(file.read_at(500, &mut mid, ZX_TIME_INFINITE) == Ok(16));
    assert_eq!(&mid, &initial[500..516]);

    assert!(file.write_at(500, b"PATCHED_16_BYTES", ZX_TIME_INFINITE) == Ok(16));
    assert!(file.read_at(500, &mut mid, ZX_TIME_INFINITE) == Ok(16));
    assert_eq!(&mid, b"PATCHED_16_BYTES");

    assert!(file.seek(SeekOrigin::Start, 10, ZX_TIME_INFINITE) == Ok(10));
    assert!(file.seek(SeekOrigin::Start, -5, ZX_TIME_INFINITE) == Err(Status::OUT_OF_RANGE));

    // 4. Multi-chunk `write_all` (> FIDL_IO_CHUNK_BYTES) + convenience `read_file` bounded!
    assert!(file.seek(SeekOrigin::Start, 0, ZX_TIME_INFINITE) == Ok(0));
    let new_data = vec![0xABu8; 700];
    assert!(file.write_all(&new_data, ZX_TIME_INFINITE) == Ok(()));
    drop(file);

    // Bounded convenience helper reads at most `small.len()` bytes (64 < 1200).
    let mut small = [0u8; 64];
    let got = ok(read_file(&dir_chan, "data.bin", &mut small, ZX_TIME_INFINITE), "read_file");
    assert_eq!(got, 64);
    assert_eq!(&small, &[0xABu8; 64]);

    with_kernel(|k| {
        assert_eq!(k.stream_ops_count, 0, "fallback path must not touch zx_stream_*");
        assert_eq!(k.channel_call_count, 0, "must never call blocking zx_channel_call");
    });

    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}

fn build_read_dirents_reply(txid: u32, status: ZxStatus, dirents: &[u8]) -> QueuedMsg {
    let alen = (dirents.len() + 7) & !7;
    let mut bytes = vec![0u8; 40 + alen];
    assert!(write_header(&mut bytes, txid, MOCK_DIRECTORY_READ_DIRENTS_ORDINAL, false));
    bytes[16..20].copy_from_slice(&(status as u32).to_le_bytes());
    bytes[24..32].copy_from_slice(&(dirents.len() as u64).to_le_bytes());
    bytes[32..40].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    bytes[40..40 + dirents.len()].copy_from_slice(dirents);
    QueuedMsg { bytes, handles: Vec::new() }
}

fn push_packed_dirent(out: &mut Vec<u8>, ino: u64, ty: DirentType, name: &str) {
    out.extend_from_slice(&ino.to_le_bytes());
    out.push(name.len() as u8);
    out.push(ty.into_raw());
    out.extend_from_slice(name.as_bytes());
}

#[test]
fn test_read_dirents_chunk_and_dirent_iter() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let mut chunk1 = Vec::new();
    push_packed_dirent(&mut chunk1, 1, DirentType::DIRECTORY, ".");
    push_packed_dirent(&mut chunk1, 2, DirentType::FILE, "bringup.profiles");
    push_packed_dirent(&mut chunk1, 3, DirentType::FILE, "core.profiles");
    let chunk1_len = chunk1.len();

    let call_idx = RefCell::new(0usize);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
            let ord = u64::from_le_bytes(msg.bytes[8..16].try_into().unwrap());
            assert_eq!(ord, MOCK_DIRECTORY_READ_DIRENTS_ORDINAL);
            let mut idx = call_idx.borrow_mut();
            let reply = if *idx == 0 {
                build_read_dirents_reply(txid, ZX_OK, &chunk1)
            } else {
                build_read_dirents_reply(txid, ZX_OK, &[])
            };
            *idx += 1;
            let _ = kern.enqueue_to_peer(dir_s, reply);
        }));
    });

    let mut buf = [0u8; 512];
    let mut txid_counter = 0u32;
    let n = ok(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf),
        "read_dirents 1",
    );
    assert_eq!(txid_counter, 1);
    assert_eq!(n, chunk1_len);

    let mut names = Vec::new();
    let mut it = DirentIter::new(&buf[..n]);
    while let Some(ent) = it.next_entry() {
        names.push((ent.ino, ent.ty, ent.name.to_string()));
    }
    assert!(
        names
            == vec![
                (1, DirentType::DIRECTORY, ".".into()),
                (2, DirentType::FILE, "bringup.profiles".into()),
                (3, DirentType::FILE, "core.profiles".into()),
            ]
    );

    let n_eof = ok(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf),
        "read_dirents eof",
    );
    assert_eq!(txid_counter, 2);
    assert_eq!(n_eof, 0);

    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        assert!(k.live.is_empty());
        assert_eq!(k.channel_call_count, 0);
    });
}

#[test]
fn test_read_bounded_file_from_dir_exact_under_overflow_and_errors() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let payload: Vec<u8> = (0..700usize).map(|i| ((i * 19 + 5) & 0xFF) as u8).collect();
    let payload_for_hook = payload.clone();
    let last_stream = RefCell::new(0u32);
    let last_server = RefCell::new(0u32);
    let server_data: RefCell<Vec<u8>> = RefCell::new(Vec::new());
    let server_offset = RefCell::new(0usize);

    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target == dir_s {
                let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
                let mut hinfos: Vec<HandleInfo> = msg
                    .handles
                    .iter()
                    .map(|&(h, ty, r)| unsafe {
                        core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                    })
                    .collect();
                let DirectoryRequest::Open { path, object, .. } =
                    decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                        .expect("Open")
                else {
                    panic!("expected Directory.Open");
                };
                let srv = object.into_raw();
                kern.record_server(srv);
                *last_server.borrow_mut() = srv;
                if path == "missing" {
                    let _ = kern.enqueue_to_peer(srv, build_epitaph(ZX_ERR_NOT_FOUND));
                    kern.close_raw(srv);
                    return;
                }
                if path == "empty_stream" {
                    let sh = kern.create_stream(Vec::new(), false);
                    *last_stream.borrow_mut() = sh;
                    let _ = kern
                        .enqueue_to_peer(srv, build_on_representation_file(false, None, Some(sh)));
                    return;
                }
                if path == "data_stream" {
                    let sh = kern.create_stream(payload_for_hook.clone(), false);
                    *last_stream.borrow_mut() = sh;
                    let _ = kern
                        .enqueue_to_peer(srv, build_on_representation_file(false, None, Some(sh)));
                    return;
                }
                if path == "data_fidl" {
                    *server_data.borrow_mut() = payload_for_hook.clone();
                    *server_offset.borrow_mut() = 0;
                    let _ =
                        kern.enqueue_to_peer(srv, build_on_representation_file(false, None, None));
                    return;
                }
                if path == "empty_fidl" {
                    *server_data.borrow_mut() = Vec::new();
                    *server_offset.borrow_mut() = 0;
                    let _ =
                        kern.enqueue_to_peer(srv, build_on_representation_file(false, None, None));
                    return;
                }
                let _ = kern.enqueue_to_peer(srv, build_epitaph(ZX_ERR_INVALID_ARGS));
                kern.close_raw(srv);
                return;
            }
            if target == *last_server.borrow() {
                let msg = kern.channels.get_mut(&target).unwrap().queue.pop_front().unwrap();
                let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
                let ord = u64::from_le_bytes(msg.bytes[8..16].try_into().unwrap());
                assert_eq!(ord, MOCK_FILE_READ_ORDINAL);
                let count = u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                let data = server_data.borrow();
                let mut off = server_offset.borrow_mut();
                let avail = data.len().saturating_sub(*off);
                let n = avail.min(count);
                let reply = build_file_read_ok(txid, ord, &data[*off..*off + n]);
                *off += n;
                let _ = kern.enqueue_to_peer(target, reply);
            }
        }));
    });

    // 1. Stream fast-path: under-capacity, exact-fit, 1-byte overflow, small overflow, empty cases.
    let mut big = vec![0u8; 1024];
    assert_eq!(
        ok(read_file_bounded(&dir_chan, "data_stream", &mut big, ZX_TIME_INFINITE), "under"),
        700
    );
    assert_eq!(&big[..700], &payload[..]);

    let mut exact = vec![0u8; 700];
    assert_eq!(
        ok(read_file_bounded(&dir_chan, "data_stream", &mut exact, ZX_TIME_INFINITE), "exact"),
        700
    );
    assert_eq!(&exact[..], &payload[..]);

    let mut short_by_one = vec![0u8; 699];
    assert!(
        read_file_bounded(&dir_chan, "data_stream", &mut short_by_one, ZX_TIME_INFINITE)
            == Err(Status::BUFFER_TOO_SMALL)
    );

    let mut empty_buf: [u8; 0] = [];
    assert_eq!(
        ok(
            read_file_bounded(&dir_chan, "empty_stream", &mut empty_buf, ZX_TIME_INFINITE),
            "empty in empty"
        ),
        0
    );
    assert!(
        read_file_bounded(&dir_chan, "data_stream", &mut empty_buf, ZX_TIME_INFINITE)
            == Err(Status::BUFFER_TOO_SMALL)
    );

    // 2. FIDL fallback path (multi-chunk > 512B): exact-fit, 1-byte overflow, empty file.
    let mut fidl_exact = vec![0u8; 700];
    assert_eq!(
        ok(
            read_file_bounded(&dir_chan, "data_fidl", &mut fidl_exact, ZX_TIME_INFINITE),
            "fidl exact"
        ),
        700
    );
    assert_eq!(&fidl_exact[..], &payload[..]);

    let mut fidl_short = vec![0u8; 699];
    assert!(
        read_file_bounded(&dir_chan, "data_fidl", &mut fidl_short, ZX_TIME_INFINITE)
            == Err(Status::BUFFER_TOO_SMALL)
    );

    assert_eq!(
        ok(
            read_file_bounded(&dir_chan, "empty_fidl", &mut empty_buf, ZX_TIME_INFINITE),
            "fidl empty"
        ),
        0
    );

    // 3. Direct `File::read_bounded_to_buf` and error propagation (`NOT_FOUND`, `INVALID_ARGS`).
    let mut file = ok(open_file_read_only(&dir_chan, "data_fidl", ZX_TIME_INFINITE), "open");
    let mut small = [0u8; 32];
    assert!(
        file.read_bounded_to_buf(&mut small, ZX_TIME_INFINITE) == Err(Status::BUFFER_TOO_SMALL)
    );
    drop(file);

    assert!(
        read_file_bounded(&dir_chan, "missing", &mut big, ZX_TIME_INFINITE)
            == Err(Status::NOT_FOUND)
    );
    assert!(
        read_file_bounded(&dir_chan, "", &mut big, ZX_TIME_INFINITE) == Err(Status::INVALID_ARGS)
    );

    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        assert_eq!(k.channel_call_count, 0);
        assert_eq!(k.duplicate_count, 0);
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}

#[test]
fn test_write_file_to_dir_and_zero_progress_error() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let last_server = RefCell::new(0u32);
    let captured_flags = Rc::new(RefCell::new(0u64));
    let written_data: Rc<RefCell<Vec<u8>>> = Rc::new(RefCell::new(Vec::new()));
    let zero_progress_mode = RefCell::new(false);

    let captured_flags_hook = Rc::clone(&captured_flags);
    let written_data_hook = Rc::clone(&written_data);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target == dir_s {
                let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
                let mut hinfos: Vec<HandleInfo> = msg
                    .handles
                    .iter()
                    .map(|&(h, ty, r)| unsafe {
                        core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                    })
                    .collect();
                let DirectoryRequest::Open { path, flags, object, .. } =
                    decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                        .expect("Open")
                else {
                    panic!("expected Directory.Open");
                };
                *captured_flags_hook.borrow_mut() = flags.bits();
                let srv = object.into_raw();
                kern.record_server(srv);
                *last_server.borrow_mut() = srv;
                if path == "denied" {
                    let _ = kern.enqueue_to_peer(srv, build_epitaph(ZX_ERR_ACCESS_DENIED));
                    kern.close_raw(srv);
                    return;
                }
                written_data_hook.borrow_mut().clear();
                *zero_progress_mode.borrow_mut() = path == "stall";
                let _ = kern.enqueue_to_peer(srv, build_on_representation_file(false, None, None));
                return;
            }
            if target == *last_server.borrow() {
                let msg = kern.channels.get_mut(&target).unwrap().queue.pop_front().unwrap();
                let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
                let ord = u64::from_le_bytes(msg.bytes[8..16].try_into().unwrap());
                assert_eq!(ord, MOCK_FILE_WRITE_ORDINAL);
                if *zero_progress_mode.borrow() {
                    let _ = kern.enqueue_to_peer(target, build_file_u64_ok(txid, ord, 0));
                } else {
                    let len = u64::from_le_bytes(msg.bytes[16..24].try_into().unwrap()) as usize;
                    written_data_hook.borrow_mut().extend_from_slice(&msg.bytes[32..32 + len]);
                    let _ = kern.enqueue_to_peer(target, build_file_u64_ok(txid, ord, len as u64));
                }
            }
        }));
    });

    let flags = Flags::PERM_WRITE_BYTES | Flags::FLAG_MAYBE_CREATE | Flags::FILE_TRUNCATE;
    let body: Vec<u8> = (0..700usize).map(|i| ((i * 13 + 3) & 0xFF) as u8).collect();
    ok(write_file(&dir_chan, "region.txt", flags, &body, ZX_TIME_INFINITE), "write_file_to_dir");
    assert_eq!(*written_data.borrow(), body);
    let expected_flags = (flags | Flags::FLAG_SEND_REPRESENTATION | Flags::PROTOCOL_FILE).bits();
    assert_eq!(*captured_flags.borrow(), expected_flags);

    // Empty write succeeds without issuing any `File.Write` RPC.
    ok(write_file(&dir_chan, "empty.txt", flags, &[], ZX_TIME_INFINITE), "empty write");
    assert!(written_data.borrow().is_empty());

    // Zero-progress write returns `Status::IO`.
    assert!(write_file(&dir_chan, "stall", flags, b"abc", ZX_TIME_INFINITE) == Err(Status::IO));

    // Open error propagates cleanly.
    assert!(
        write_file(&dir_chan, "denied", flags, b"abc", ZX_TIME_INFINITE)
            == Err(Status::ACCESS_DENIED)
    );

    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        assert_eq!(k.channel_call_count, 0);
        assert_eq!(k.duplicate_count, 0);
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}

#[test]
fn test_open_dir_entry_preserves_caller_flags_and_handles_errors() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let recorded: Rc<RefCell<Vec<(String, u64, ZxHandle)>>> = Rc::new(RefCell::new(Vec::new()));
    let recorded_hook = Rc::clone(&recorded);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let mut hinfos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|&(h, ty, r)| unsafe {
                    core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                })
                .collect();
            let DirectoryRequest::Open { path, flags, object, .. } =
                decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                    .expect("Open")
            else {
                panic!("expected Directory.Open");
            };
            recorded_hook.borrow_mut().push((path.to_string(), flags.bits(), object.into_raw()));
        }));
    });

    // 1. Subdirectory with `FLAG_SEND_REPRESENTATION` (no forced `PROTOCOL_FILE`).
    let lib_flags = Flags::PROTOCOL_DIRECTORY
        | Flags::PERM_CONNECT
        | Flags::PERM_READ_BYTES
        | Flags::FLAG_SEND_REPRESENTATION;
    let lib_chan = ok(open_entry(&dir_chan, "lib", lib_flags), "open lib dir");

    // 2. Clone directory "." without `FLAG_SEND_REPRESENTATION`.
    let clone_flags = Flags::PROTOCOL_DIRECTORY | Flags::PERM_READ_BYTES;
    let cloned_chan = ok(open_entry(&dir_chan, ".", clone_flags), "clone dir");

    // 3. Executable file without `FLAG_SEND_REPRESENTATION`.
    let exec_flags = Flags::PROTOCOL_FILE | Flags::PERM_READ_BYTES | Flags::PERM_EXECUTE;
    let bin_chan = ok(open_entry(&dir_chan, "bin/app", exec_flags), "open exec");

    {
        let recs = recorded.borrow();
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[0].0, "lib");
        assert_eq!(recs[0].1, lib_flags.bits());
        assert_eq!(recs[1].0, ".");
        assert_eq!(recs[1].1, clone_flags.bits());
        assert_eq!(recs[2].0, "bin/app");
        assert_eq!(recs[2].1, exec_flags.bits());
    }

    // 4. Invalid arguments rejected before any syscall.
    assert!(open_entry(&Channel::invalid(), "lib", lib_flags).err() == Some(Status::INVALID_ARGS));
    assert!(open_entry(&dir_chan, "", lib_flags).err() == Some(Status::INVALID_ARGS));
    let overlong = "x".repeat(MOCK_OPEN_PATH_MAX_LEN + 1);
    assert!(open_entry(&dir_chan, &overlong, lib_flags).err() == Some(Status::INVALID_ARGS));

    // 5. Peer-closed directory returns `PEER_CLOSED` and leaks zero handles.
    drop(lib_chan);
    drop(cloned_chan);
    drop(bin_chan);
    for &(_, _, srv) in recorded.borrow().iter() {
        with_kernel(|k| k.close_raw(srv));
    }
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
    });
    assert!(open_entry(&dir_chan, "lib", lib_flags).err() == Some(Status::PEER_CLOSED));

    drop(dir_chan);
    with_kernel(|k| {
        assert_eq!(k.channel_call_count, 0);
        assert_eq!(k.duplicate_count, 0);
        assert!(k.live.is_empty(), "zero leaked handles after error paths");
    });
}

#[test]
fn test_opaque_layout_and_sealed_file_lifecycle() {
    use core::mem::{align_of, offset_of};

    // 1. Pinned #[repr(C)] layout stability for all public aggregates.
    assert_eq!(size_of::<File>(), 12);
    assert_eq!(align_of::<File>(), 4);

    assert_eq!(size_of::<Dirent<'_>>(), 32);
    assert_eq!(align_of::<Dirent<'_>>(), 8);
    assert_eq!(offset_of!(Dirent<'_>, ino), 0);
    assert_eq!(offset_of!(Dirent<'_>, ty), 8);
    assert_eq!(offset_of!(Dirent<'_>, name), 16);

    assert_eq!(size_of::<DirentIter<'_>>(), 24);
    assert_eq!(align_of::<DirentIter<'_>>(), 8);

    assert_eq!(DirentType::UNKNOWN.into_raw(), 0);
    assert_eq!(DirentType::DIRECTORY.into_raw(), 4);
    assert_eq!(DirentType::BLOCK_DEVICE.into_raw(), 6);
    assert_eq!(DirentType::FILE.into_raw(), 8);
    assert_eq!(DirentType::SYMLINK.into_raw(), 10);
    assert_eq!(DirentType::SERVICE.into_raw(), 16);

    // 2. DirentIter verified constructors (`new`, `init_into`) and accessors (`pos`, `remaining`).
    let mut raw = Vec::new();
    push_packed_dirent(&mut raw, 7, DirentType::FILE, "a.txt");
    push_packed_dirent(&mut raw, 8, DirentType::DIRECTORY, "dir");

    let mut it = DirentIter::new(&[]);
    assert_eq!(it.pos(), 0);
    assert!(it.remaining().is_empty());

    DirentIter::init_into(&raw, &mut it);
    assert_eq!(it.pos(), 0);
    assert_eq!(it.remaining().len(), raw.len());

    let mut ent = Dirent { ino: 0, ty: DirentType::UNKNOWN, name: "" };
    assert!(it.next_into(&mut ent));
    assert_eq!(ent.ino, 7);
    assert!(ent.ty == DirentType::FILE);
    assert_eq!(ent.name, "a.txt");
    assert_eq!(it.pos(), 10 + 5);
    assert_eq!(it.remaining().len(), 10 + 3);

    assert!(it.next_into(&mut ent));
    assert_eq!(ent.ino, 8);
    assert!(ent.ty == DirentType::DIRECTORY);
    assert_eq!(ent.name, "dir");
    assert_eq!(it.pos(), raw.len());
    assert!(it.remaining().is_empty());
    assert!(!it.next_into(&mut ent));

    // 3. File::empty(), init_empty(), and automatic File drop ordering.
    with_kernel(|k| k.reset());
    let mut empty = File::empty();
    assert!(!empty.has_stream());
    assert!(empty.stream().is_none());
    assert!(empty.stream_handle().is_none());
    assert!(empty.channel_handle().is_none());
    assert!(empty.channel().is_invalid());
    // Idempotent teardown on empty file must perform zero syscalls.
    empty.init_empty();
    drop(empty);
    with_kernel(|k| assert!(k.close_order.is_empty()));

    // 4. Open into `File` via `open_file_into` and verify stream-before-channel drop.
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    let server_file_chans: Rc<RefCell<Vec<ZxHandle>>> = Rc::new(RefCell::new(Vec::new()));
    let sfc_hook = Rc::clone(&server_file_chans);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let mut hinfos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|&(h, ty, r)| unsafe {
                    core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                })
                .collect();
            let DirectoryRequest::Open { object, .. } =
                decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                    .expect("Open")
            else {
                panic!("expected Directory.Open");
            };
            let file_server_h = object.into_raw();
            sfc_hook.borrow_mut().push(file_server_h);
            let stream_h = kern.create_stream(b"sealed-fs-payload".to_vec(), true);
            let repr = build_on_representation_file(true, None, Some(stream_h));
            let _ = kern.enqueue_to_peer(file_server_h, repr);
        }));
    });

    let (stream_raw, chan_raw) = {
        let mut file = File::empty();
        ok(
            open_file_into(
                &dir_chan,
                "sealed.txt",
                Flags::PERM_READ_BYTES,
                ZX_TIME_INFINITE,
                &mut file,
            ),
            "open_file_into",
        );
        assert!(file.has_stream());
        let sh = file.stream_handle().expect("stream handle");
        let ch = file.channel_handle().expect("channel handle");
        assert_eq!(file.stream().expect("stream ref").raw_handle(), sh);
        assert_eq!(file.channel().raw_handle(), ch);

        let mut buf = [0u8; 32];
        let n = ok(file.read(&mut buf, ZX_TIME_INFINITE), "read via File");
        assert_eq!(&buf[..n], b"sealed-fs-payload");
        (sh, ch)
        // `file` drops here via self-sealing `Drop` -> `File::sealed_drop`!
    };

    with_kernel(|k| {
        let s_idx = k.close_order.iter().position(|&h| h == stream_raw).expect("stream closed");
        let c_idx = k.close_order.iter().position(|&h| h == chan_raw).expect("channel closed");
        assert!(s_idx < c_idx, "File MUST close stream before channel");
    });

    // 5. Open via `open_file_on_port_into` and explicitly call `init_empty()` (idempotent).
    let port = ok(Port::create(), "port");
    let mut sealed_port = File::empty();
    ok(
        open_file_on_port_into(
            &dir_chan,
            "sealed_port.txt",
            Flags::PERM_READ_BYTES,
            &port,
            42,
            ZX_TIME_INFINITE,
            &mut sealed_port,
        ),
        "open_file_on_port_into",
    );
    let sh2 = sealed_port.stream_handle().expect("stream2");
    let ch2 = sealed_port.channel_handle().expect("chan2");
    sealed_port.init_empty();
    assert!(!sealed_port.has_stream());
    assert!(sealed_port.stream_handle().is_none());
    assert!(sealed_port.channel_handle().is_none());
    // Dropping `sealed_port` after `init_empty()` must be a no-op (no double-close).
    drop(sealed_port);
    drop(port);

    with_kernel(|k| {
        let s_idx = k.close_order.iter().position(|&h| h == sh2).expect("stream2 closed");
        let c_idx = k.close_order.iter().position(|&h| h == ch2).expect("chan2 closed");
        assert!(s_idx < c_idx, "init_empty() MUST close stream before channel");
        k.server_hook = None;
        k.close_raw(dir_s);
    });
    for &h in server_file_chans.borrow().iter() {
        with_kernel(|k| k.close_raw(h));
    }
    drop(dir_chan);
    with_kernel(|k| {
        assert_eq!(k.channel_call_count, 0);
        assert_eq!(k.duplicate_count, 0);
        assert!(k.live.is_empty(), "zero leaked handles after sealed lifecycle");
    });
}

#[test]
fn test_read_dirents_allocates_monotonic_txids_and_discards_malformed_replies() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });

    assert!(dirent_type_from_u8(255) == DirentType::UNKNOWN);

    let mut good_chunk = Vec::new();
    push_packed_dirent(&mut good_chunk, 7, DirentType::FILE, "ok.txt");
    let good_chunk_len = good_chunk.len();

    let step = RefCell::new(0usize);
    let seen_txids: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let seen_txids_hook = Rc::clone(&seen_txids);
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
            seen_txids_hook.borrow_mut().push(txid);
            let mut s = step.borrow_mut();
            let reply = match *s {
                0 => {
                    let stray_ev = kern.alloc(ZX_OBJ_TYPE_EVENT, ZX_RIGHT_SAME_RIGHTS);
                    let mut bad = build_read_dirents_reply(txid, ZX_OK, &good_chunk);
                    bad.handles.push((stray_ev, ZX_OBJ_TYPE_EVENT, ZX_RIGHT_SAME_RIGHTS));
                    bad
                }
                1 => QueuedMsg { bytes: vec![0u8; 600], handles: Vec::new() },
                2 => build_read_dirents_reply(txid.wrapping_add(1), ZX_OK, &good_chunk),
                _ => build_read_dirents_reply(txid, ZX_OK, &good_chunk),
            };
            *s += 1;
            let _ = kern.enqueue_to_peer(dir_s, reply);
        }));
    });

    let mut buf = [0u8; 512];
    let mut txid_counter = 0u32;
    assert!(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf)
            == Err(Status::BUFFER_TOO_SMALL)
    );
    assert!(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf)
            == Err(Status::BUFFER_TOO_SMALL)
    );
    assert!(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf)
            == Err(Status::IO_INVALID)
    );
    let n = ok(
        read_dirents_chunk(&dir_chan, &mut txid_counter, ZX_TIME_INFINITE, &mut buf),
        "recovered dirents",
    );
    assert_eq!(n, good_chunk_len);
    assert_eq!(*seen_txids.borrow(), vec![1, 2, 3, 4]);
    let mut it = DirentIter::new(&buf[..n]);
    let ent = it.next_entry().expect("expected ok.txt");
    assert_eq!(ent.name, "ok.txt");
    assert!(it.next_entry().is_none());

    let mut wrap_counter = 0x7FFF_FFFFu32;
    let n2 = ok(
        read_dirents_chunk(&dir_chan, &mut wrap_counter, ZX_TIME_INFINITE, &mut buf),
        "wrapped dirents",
    );
    assert_eq!(n2, good_chunk_len);
    assert_eq!(wrap_counter, 1);
    assert_eq!(*seen_txids.borrow().last().unwrap(), 1);

    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        assert!(k.live.is_empty(), "stray handle from discarded reply must not leak");
    });
}

#[test]
fn test_open_file_on_port_timeout_cancels_port_wait() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });
    let port = ok(Port::create(), "port");

    let res = open_file_on_port(&dir_chan, "hang.txt", Flags::PERM_READ_BYTES, &port, 0xCAFE, 0);
    assert!(res.err() == Some(Status::TIMED_OUT));
    with_kernel(|k| assert!(k.waits.is_empty(), "timed-out port wait must be canceled"));

    drop(port);
    drop(dir_chan);
    with_kernel(|k| {
        k.close_raw(dir_s);
        assert!(k.live.is_empty(), "zero leaked handles after timeout");
    });
}

#[test]
fn test_dirent_iter_fusing_read_dirents_errors_and_deadline_forwarding() {
    with_kernel(|k| k.reset());

    // `DirentIter` fuses on invalid UTF-8 (subsequent call stays `None`) and on truncated tail.
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend_from_slice(&1u64.to_le_bytes());
    bad_utf8.push(2); // name len
    bad_utf8.push(DirentType::FILE.into_raw());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]); // invalid UTF-8
    // Follow with a valid entry that must NOT be yielded after fusing.
    bad_utf8.extend_from_slice(&2u64.to_le_bytes());
    bad_utf8.push(1);
    bad_utf8.push(DirentType::FILE.into_raw());
    bad_utf8.push(b'a');
    let mut it = DirentIter::new(&bad_utf8);
    assert!(it.next_entry().is_none());
    assert!(it.next_entry().is_none());

    let mut trunc_it = DirentIter::new(&[0u8; 5]);
    assert!(trunc_it.next_entry().is_none());
    assert!(trunc_it.next_entry().is_none());

    // `read_dirents_chunk` edge cases: invalid dir, empty dst, non-OK status, overflow when dst < 512.
    let mut dst = [0u8; 32];
    let mut txid = 0u32;
    assert!(
        read_dirents_chunk(&Channel::invalid(), &mut txid, 123, &mut dst)
            == Err(Status::INVALID_ARGS)
    );
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });
    assert!(read_dirents_chunk(&dir_chan, &mut txid, 123, &mut []) == Err(Status::INVALID_ARGS));

    // Deadline forwarding on `open_file_on_port` and `read_dirents_chunk`.
    let port = ok(Port::create(), "port");
    with_kernel(|k| k.wait_deadlines.clear());
    assert!(
        open_file_on_port(&dir_chan, "slow", Flags::PERM_READ_BYTES, &port, 1, 987_654).err()
            == Some(Status::TIMED_OUT)
    );
    assert!(read_dirents_chunk(&dir_chan, &mut txid, 111_222, &mut dst) == Err(Status::TIMED_OUT));
    with_kernel(|k| {
        assert!(k.wait_deadlines.contains(&987_654));
        assert!(k.wait_deadlines.contains(&111_222));
    });

    // Non-OK FIDL `s` and oversized dirents payload when `dst.len() < 512`.
    let mode = Rc::new(RefCell::new(0u8));
    let mode_hook = Rc::clone(&mode);
    with_kernel(|k| {
        let stale: Vec<QueuedMsg> = k.channels.get_mut(&dir_s).unwrap().queue.drain(..).collect();
        for m in stale {
            for (h, _, _) in m.handles {
                let _ = k.close_raw(h);
            }
        }
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let req_txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
            let m = *mode_hook.borrow();
            let reply = if m == 0 {
                build_read_dirents_reply(req_txid, ZX_ERR_ACCESS_DENIED, &[])
            } else {
                build_read_dirents_reply(req_txid, ZX_OK, &[0x41u8; 64])
            };
            let _ = kern.enqueue_to_peer(dir_s, reply);
        }));
    });
    assert!(
        read_dirents_chunk(&dir_chan, &mut txid, ZX_TIME_INFINITE, &mut dst)
            == Err(Status::ACCESS_DENIED)
    );
    *mode.borrow_mut() = 1;
    assert!(
        read_dirents_chunk(&dir_chan, &mut txid, ZX_TIME_INFINITE, &mut dst)
            == Err(Status::BUFFER_TOO_SMALL)
    );

    // Read-only `Stream` write error and negative `SeekOrigin::Start`.
    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target != dir_s {
                return;
            }
            let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
            let mut hinfos: Vec<HandleInfo> = msg
                .handles
                .iter()
                .map(|&(h, ty, r)| unsafe {
                    core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                })
                .collect();
            let DirectoryRequest::Open { object, .. } =
                decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                    .expect("Open")
            else {
                panic!("expected Open");
            };
            let srv = object.into_raw();
            kern.record_server(srv);
            let sh = kern.create_stream(b"ro".to_vec(), false);
            let _ = kern.enqueue_to_peer(srv, build_on_representation_file(false, None, Some(sh)));
        }));
    });
    let mut ro_file = ok(open_file_read_only(&dir_chan, "ro", ZX_TIME_INFINITE), "open ro");
    assert!(ro_file.seek(SeekOrigin::Start, -1, ZX_TIME_INFINITE) == Err(Status::INVALID_ARGS));
    assert!(ro_file.write(b"x", ZX_TIME_INFINITE) == Err(Status::ACCESS_DENIED));
    drop(ro_file);

    drop(port);
    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}

#[test]
fn test_file_read_timeout_does_not_wedge_subsequent_seek() {
    with_kernel(|k| k.reset());
    let (dir_c, dir_s) = with_kernel(|k| k.create_channel_pair());
    let dir_chan = Channel::from(unsafe { Handle::from_raw_unchecked(dir_c) });
    let file_srv = Rc::new(RefCell::new(0u32));
    let file_srv_hook = Rc::clone(&file_srv);
    let drop_first_read = Rc::new(RefCell::new(true));
    let drop_first_read_hook = Rc::clone(&drop_first_read);
    let inject_inflight_on_seek = Rc::new(RefCell::new(false));
    let inject_inflight_hook = Rc::clone(&inject_inflight_on_seek);

    with_kernel(|k| {
        k.server_hook = Some(Box::new(move |kern, target| {
            if target == dir_s {
                let msg = kern.channels.get_mut(&dir_s).unwrap().queue.pop_front().unwrap();
                let mut hinfos: Vec<HandleInfo> = msg
                    .handles
                    .iter()
                    .map(|&(h, ty, r)| unsafe {
                        core::mem::transmute(ZxHandleInfo { handle: h, ty, rights: r, unused: 0 })
                    })
                    .collect();
                let DirectoryRequest::Open { object, .. } =
                    decode_directory_request(vx_zx::HandleRef::invalid(), &msg.bytes, &mut hinfos)
                        .expect("Open")
                else {
                    panic!("expected Open");
                };
                let srv = object.into_raw();
                kern.record_server(srv);
                *file_srv_hook.borrow_mut() = srv;
                // Stream = None so `File` uses `FileAsyncProxy` over the channel.
                let _ = kern.enqueue_to_peer(srv, build_on_representation_file(false, None, None));
                return;
            }
            if target == *file_srv_hook.borrow() {
                let msg = kern.channels.get_mut(&target).unwrap().queue.pop_front().unwrap();
                let txid = u32::from_le_bytes(msg.bytes[0..4].try_into().unwrap());
                let ord = u64::from_le_bytes(msg.bytes[8..16].try_into().unwrap());
                if ord == MOCK_FILE_READ_ORDINAL && *drop_first_read_hook.borrow() {
                    // Simulate timeout: withhold the reply to txid 1 for now.
                    *drop_first_read_hook.borrow_mut() = false;
                    return;
                }
                if ord == MOCK_FILE_SEEK_ORDINAL {
                    if *inject_inflight_hook.borrow() {
                        *inject_inflight_hook.borrow_mut() = false;
                        let inflight_late =
                            build_file_read_ok(1, MOCK_FILE_READ_ORDINAL, &[0xCD; 256]);
                        let _ = kern.enqueue_to_peer(target, inflight_late);
                    }
                    let reply = build_file_u64_ok(txid, ord, 12);
                    let _ = kern.enqueue_to_peer(target, reply);
                }
            }
        }));
    });

    let mut file = ok(open_file_read_only(&dir_chan, "slow.bin", ZX_TIME_INFINITE), "open");
    assert!(!file.has_stream());

    // Read (txid 1) times out because the server withheld its reply.
    let mut buf = [0u8; 256];
    assert!(file.read(&mut buf, 0) == Err(Status::TIMED_OUT));

    // The late 256-byte read reply for txid 1 (much larger than Seek's reply buffer)
    // arrives before the next Seek call.
    let srv = *file_srv.borrow();
    let late_reply = build_file_read_ok(1, MOCK_FILE_READ_ORDINAL, &[0xAB; 256]);
    with_kernel(|k| {
        let _ = k.enqueue_to_peer(srv, late_reply);
    });

    // Seek (txid 2) drains the already-queued oversized late reply before sending
    // and succeeds directly without a spurious BUFFER_TOO_SMALL.
    let pos = ok(file.seek(SeekOrigin::Start, 12, ZX_TIME_INFINITE), "seek after pre-send drain");
    assert_eq!(pos, 12);

    // If an oversized late reply arrives *in flight* directly ahead of Seek's reply,
    // post-discard non-blocking drain still recovers Seek's reply directly.
    *inject_inflight_on_seek.borrow_mut() = true;
    let pos2 =
        ok(file.seek(SeekOrigin::Start, 12, ZX_TIME_INFINITE), "seek after post-discard drain");
    assert_eq!(pos2, 12);

    drop(file);
    drop(dir_chan);
    with_kernel(|k| {
        k.server_hook = None;
        k.close_raw(dir_s);
        k.close_recorded_servers();
        assert!(k.live.is_empty(), "leaked handles: {:?}", k.live);
    });
}
