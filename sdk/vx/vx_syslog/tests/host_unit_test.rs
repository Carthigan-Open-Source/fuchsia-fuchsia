// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//sdk/vx/vx_syslog` validating wire-exact Fuchsia
//! structured log binary encoding, `zx_iob_writev` transport, `LogSink.OnInit`,
//! and zero-heap `Logger<T>` behavior.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use fidl_fuchsia_logger::LOG_SINK_ON_INIT_ORDINAL;
use vx_component_client::IncomingSvc;
use vx_fidl_async_client::{AlignedBuf, FIDL_ORDINAL_EPITAPH};
use vx_fidl_wire::{FIDL_ALLOC_PRESENT, FIDL_HANDLE_PRESENT, write_header};
use vx_runtime::{HandleInfo as StartupHandleInfo, HandleType};
use vx_syslog::{
    Interest, IobTransport, LogTransport, Logger, RecordEncoder, Severity, SyslogClient, ZxLogger,
};
use vx_zx::sys::{
    ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_PEER_CLOSED,
    ZX_ERR_SHOULD_WAIT, ZX_HANDLE_INVALID, ZX_OBJ_TYPE_IOB, ZX_OK, ZX_TIME_INFINITE, ZxHandle,
    ZxHandleDisposition, ZxHandleInfo, ZxInstantBoot, ZxIobWriteOptions, ZxIovec, ZxRights,
    ZxSignals, ZxStatus, ZxTime,
};
use vx_zx::{Channel, Iob, Rights, Status};

#[derive(Default)]
struct MockChannelMsg {
    bytes: Vec<u8>,
    handles: Vec<(ZxHandle, u32, u32)>,
}

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live_handles: BTreeSet<ZxHandle>,
    iob_handles: BTreeSet<ZxHandle>,
    channel_peer: BTreeMap<ZxHandle, ZxHandle>,
    startup_handles: BTreeMap<u32, ZxHandle>,
    ns_dirs: BTreeMap<String, ZxHandle>,
    channel_rx: BTreeMap<ZxHandle, VecDeque<MockChannelMsg>>,
    channel_wait_signals: BTreeMap<ZxHandle, VecDeque<ZxSignals>>,
    channel_wait_deliver: BTreeMap<ZxHandle, VecDeque<MockChannelMsg>>,
    wait_one_calls: usize,
    channel_peer_closed: BTreeSet<ZxHandle>,
    svc_opened: Vec<(ZxHandle, String, ZxHandle)>,
    iob_writes: Vec<(ZxHandle, ZxIobWriteOptions, u32, Vec<u8>)>,
    boot_now: ZxInstantBoot,
}

impl MockKernel {
    fn alloc_handle(&mut self) -> ZxHandle {
        if self.next_handle == 0 {
            self.next_handle = 100;
        }
        let h = self.next_handle;
        self.next_handle += 1;
        self.live_handles.insert(h);
        h
    }

    fn alloc_iob_handle(&mut self) -> ZxHandle {
        let h = self.alloc_handle();
        self.iob_handles.insert(h);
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
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_handle_replace(
    handle: ZxHandle,
    _rights: ZxRights,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle), "replace dead handle {handle}");
        unsafe { *out = handle };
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
        k.channel_peer.insert(h0, h1);
        k.channel_peer.insert(h1, h0);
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
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) };
        let hs = if num_handles == 0 {
            &[]
        } else {
            unsafe { core::slice::from_raw_parts(handles, num_handles as usize) }
        };
        if let Some(&peer) = k.channel_peer.get(&handle) {
            let transferred: Vec<(ZxHandle, u32, u32)> = hs
                .iter()
                .map(|&h| {
                    let ty = if k.iob_handles.contains(&h) { ZX_OBJ_TYPE_IOB } else { 0 };
                    (h, ty, Rights::VMO_DEFAULT.bits() as ZxRights)
                })
                .collect();
            k.channel_rx
                .entry(peer)
                .or_default()
                .push_back(MockChannelMsg { bytes: data.to_vec(), handles: transferred });
        } else if data.len() >= 64 && hs.len() == 1 {
            // Record `Directory.Open` service connections (path starts at byte 64).
            let path_len = u64::from_le_bytes(data[16..24].try_into().unwrap()) as usize;
            let path = core::str::from_utf8(&data[64..64 + path_len]).unwrap_or("").to_string();
            k.svc_opened.push((handle, path, hs[0]));
            // Peer server end was transferred; remove from caller's live set.
            k.live_handles.remove(&hs[0]);
            k.channel_peer.remove(&hs[0]);
        }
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
        let data = unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) };
        let hs = if num_handles == 0 {
            &mut []
        } else {
            unsafe { core::slice::from_raw_parts_mut(handles, num_handles as usize) }
        };
        if let Some(&peer) = k.channel_peer.get(&handle) {
            let transferred: Vec<(ZxHandle, u32, u32)> = hs
                .iter_mut()
                .map(|d| {
                    d.result = ZX_OK;
                    let ty = if d.type_ != 0 {
                        d.type_
                    } else if k.iob_handles.contains(&d.handle) {
                        ZX_OBJ_TYPE_IOB
                    } else {
                        0
                    };
                    let rights = if d.rights != 0 && d.rights != Rights::SAME_RIGHTS.bits() {
                        d.rights
                    } else {
                        Rights::VMO_DEFAULT.bits() as ZxRights
                    };
                    (d.handle, ty, rights)
                })
                .collect();
            k.channel_rx
                .entry(peer)
                .or_default()
                .push_back(MockChannelMsg { bytes: data.to_vec(), handles: transferred });
        } else if data.len() >= 64 && hs.len() == 1 {
            hs[0].result = ZX_OK;
            let path_len = u64::from_le_bytes(data[16..24].try_into().unwrap()) as usize;
            let path = core::str::from_utf8(&data[64..64 + path_len]).unwrap_or("").to_string();
            k.svc_opened.push((handle, path, hs[0].handle));
            k.live_handles.remove(&hs[0].handle);
            k.channel_peer.remove(&hs[0].handle);
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_channel_read_etc(
    handle: ZxHandle,
    _options: u32,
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
        let Some(front) = queue.front() else {
            return if k.channel_peer_closed.contains(&handle) {
                ZX_ERR_PEER_CLOSED
            } else {
                ZX_ERR_SHOULD_WAIT
            };
        };
        if front.bytes.len() > num_bytes as usize || front.handles.len() > num_handles as usize {
            unsafe {
                *actual_bytes = front.bytes.len() as u32;
                *actual_handles = front.handles.len() as u32;
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        let msg = queue.pop_front().unwrap();
        unsafe {
            core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
            for (i, (h, ty, rights)) in msg.handles.iter().enumerate() {
                *handles.add(i) = ZxHandleInfo { handle: *h, ty: *ty, rights: *rights, unused: 0 };
            }
            *actual_bytes = msg.bytes.len() as u32;
            *actual_handles = msg.handles.len() as u32;
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_object_wait_one(
    handle: ZxHandle,
    _signals: ZxSignals,
    _deadline: ZxTime,
    observed: *mut ZxSignals,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle));
        k.wait_one_calls += 1;
        if let Some(msg) = k.channel_wait_deliver.entry(handle).or_default().pop_front() {
            k.channel_rx.entry(handle).or_default().push_back(msg);
        }
        let sig = k
            .channel_wait_signals
            .entry(handle)
            .or_default()
            .pop_front()
            .unwrap_or(ZX_CHANNEL_PEER_CLOSED);
        unsafe {
            *observed = sig;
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

#[unsafe(no_mangle)]
pub unsafe extern "C" fn zx_iob_writev(
    handle: ZxHandle,
    options: ZxIobWriteOptions,
    region_index: u32,
    vectors: *const ZxIovec,
    num_vectors: usize,
) -> ZxStatus {
    with_kernel(|k| {
        assert!(k.live_handles.contains(&handle), "zx_iob_writev on unknown handle {handle}");
        let mut combined = Vec::new();
        if num_vectors > 0 && !vectors.is_null() {
            let iovs = unsafe { core::slice::from_raw_parts(vectors, num_vectors) };
            for iov in iovs {
                if iov.capacity > 0 && !iov.buffer.is_null() {
                    let bytes = unsafe { core::slice::from_raw_parts(iov.buffer, iov.capacity) };
                    combined.extend_from_slice(bytes);
                }
            }
        }
        k.iob_writes.push((handle, options, region_index, combined));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_clock_get_boot() -> ZxInstantBoot {
    with_kernel(|k| k.boot_now)
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(_port: ZxHandle, _options: u32, _key: u64) -> ZxStatus {
    ZX_OK
}

fn send_on_init_event(server: &Channel, iob: Option<Iob>, min_severity: Option<Severity>) {
    let max_ord: u64 = if min_severity.is_some() {
        2
    } else if iob.is_some() {
        1
    } else {
        0
    };
    let total = 32 + (max_ord as usize) * 8 + if min_severity.is_some() { 24 } else { 0 };
    let mut bytes = vec![0u8; total];
    assert!(write_header(&mut bytes, 0, LOG_SINK_ON_INIT_ORDINAL, true));
    bytes[16..24].copy_from_slice(&max_ord.to_le_bytes());
    bytes[24..32].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    let mut handles: Vec<ZxHandle> = Vec::new();
    if let Some(h) = iob {
        bytes[32..36].copy_from_slice(&FIDL_HANDLE_PRESENT.to_le_bytes());
        bytes[36..38].copy_from_slice(&1u16.to_le_bytes());
        bytes[38..40].copy_from_slice(&1u16.to_le_bytes());
        handles.push(h.into_raw());
    }
    if let Some(sev) = min_severity {
        bytes[40..44].copy_from_slice(&24u32.to_le_bytes());
        bytes[48..56].copy_from_slice(&1u64.to_le_bytes());
        bytes[56..64].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
        bytes[64] = sev.into_raw();
        bytes[70..72].copy_from_slice(&1u16.to_le_bytes());
    }
    let st = unsafe {
        zx_channel_write(
            server.raw_handle(),
            0,
            bytes.as_ptr(),
            bytes.len() as u32,
            handles.as_ptr(),
            handles.len() as u32,
        )
    };
    assert_eq!(st, ZX_OK);
}

// ============================================================================
// Wire-Exact FXT Structured Log Parser (Test Oracle)
// ============================================================================

#[derive(Debug, PartialEq)]
enum ParsedVal {
    I64(i64),
    U64(u64),
    Bool(bool),
    Str(String),
}

#[derive(Debug, PartialEq)]
struct ParsedRecord {
    severity: u8,
    timestamp: i64,
    args: Vec<(String, ParsedVal)>,
}

fn parse_fxt_record(bytes: &[u8]) -> ParsedRecord {
    assert!(bytes.len() >= 16 && bytes.len() % 8 == 0);
    let hdr = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
    let rec_type = (hdr & 0xF) as u8;
    let size_words = ((hdr >> 4) & 0xFFF) as usize;
    let severity = ((hdr >> 56) & 0xFF) as u8;
    assert_eq!(rec_type, 9);
    assert_eq!(size_words * 8, bytes.len());
    assert_eq!((hdr >> 16) & 0xFF_FFFF_FFFF, 0);

    let timestamp = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let mut off = 16;
    let mut args = Vec::new();
    while off < bytes.len() {
        let ahdr = u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap());
        let atype = (ahdr & 0xF) as u8;
        let awords = ((ahdr >> 4) & 0xFFF) as usize;
        let name_ref = ((ahdr >> 16) & 0xFFFF) as u16;
        let val_ref = ((ahdr >> 32) & 0xFFFF) as u16;
        assert_eq!(ahdr >> 48, 0);
        let arg_end = off + awords * 8;
        assert!(arg_end <= bytes.len());

        let name_len = if name_ref == 0 {
            0
        } else {
            assert_ne!(name_ref & 0x8000, 0);
            (name_ref & 0x7FFF) as usize
        };
        let name_padded = (name_len + 7) & !7;
        let name_start = off + 8;
        let name =
            core::str::from_utf8(&bytes[name_start..name_start + name_len]).unwrap().to_string();
        for &b in &bytes[name_start + name_len..name_start + name_padded] {
            assert_eq!(b, 0, "non-zero name padding");
        }
        let val_off = name_start + name_padded;

        let val = match atype {
            3 => {
                assert_eq!(val_ref, 0);
                assert_eq!(val_off + 8, arg_end);
                ParsedVal::I64(i64::from_le_bytes(bytes[val_off..val_off + 8].try_into().unwrap()))
            }
            4 => {
                assert_eq!(val_ref, 0);
                assert_eq!(val_off + 8, arg_end);
                ParsedVal::U64(u64::from_le_bytes(bytes[val_off..val_off + 8].try_into().unwrap()))
            }
            9 => {
                assert!(val_ref <= 1);
                assert_eq!(val_off, arg_end);
                ParsedVal::Bool(val_ref != 0)
            }
            6 => {
                let vlen = if val_ref == 0 {
                    0
                } else {
                    assert_ne!(val_ref & 0x8000, 0);
                    (val_ref & 0x7FFF) as usize
                };
                let vpadded = (vlen + 7) & !7;
                assert_eq!(val_off + vpadded, arg_end);
                let s = core::str::from_utf8(&bytes[val_off..val_off + vlen]).unwrap().to_string();
                for &b in &bytes[val_off + vlen..val_off + vpadded] {
                    assert_eq!(b, 0, "non-zero string value padding");
                }
                ParsedVal::Str(s)
            }
            other => panic!("unexpected arg type {other}"),
        };
        args.push((name, val));
        off = arg_end;
    }
    ParsedRecord { severity, timestamp, args }
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn test_iob_transport_write_and_raii_drop() {
    reset_kernel();
    let raw = with_kernel(|k| k.alloc_handle());
    {
        let iob = unsafe { Iob::from_raw(raw) };
        assert_eq!(iob.raw_handle(), raw);
        let mut transport = IobTransport::from_iob(iob);
        let mut buf = [0u8; 64];
        let mut enc = ok(RecordEncoder::begin(&mut buf, Severity::INFO, 999));
        ok(enc.message("iob test"));
        let rec = ok(enc.finish()).to_vec();
        ok(transport.write_record(&rec));

        with_kernel(|k| {
            assert_eq!(k.iob_writes.len(), 1);
            assert_eq!(k.iob_writes[0].0, raw);
            assert_eq!(k.iob_writes[0].2, 0);
            assert_eq!(k.iob_writes[0].3, rec);
        });
    }
    with_kernel(|k| assert!(k.live_handles.is_empty(), "IOB handle leaked"));
}

#[test]
fn test_logsink_on_init_unknown_flexible_severity_preserves_iob() {
    reset_kernel();
    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let iob_raw = with_kernel(|k| k.alloc_iob_handle());
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let iob = unsafe { Iob::from_raw(iob_raw) };

    // Manually encode `LogSink.OnInit` with an unknown future flexible Severity (0x35).
    send_on_init_event(&server_chan, Some(iob), Some(Severity::from_raw_allow_unknown(0x35)));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        let mut client = ok(SyslogClient::connect_at(&svc, ZX_TIME_INFINITE));
        assert!(client.logger().min_severity() == Severity::WARN);
        assert!(ok(client.log_now(Severity::WARN, "flex", "preserved")));
        with_kernel(|k| {
            assert_eq!(k.iob_writes.len(), 1);
            assert_eq!(k.iob_writes[0].0, iob_raw);
        });
    }
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty()));
}

struct VecTransport {
    records: Vec<Vec<u8>>,
    fail_next: bool,
}

impl LogTransport for VecTransport {
    fn write_record(&mut self, record: &[u8]) -> Result<(), Status> {
        if self.fail_next {
            self.fail_next = false;
            return Err(Status::NO_SPACE);
        }
        self.records.push(record.to_vec());
        Ok(())
    }
}

#[test]
fn test_logger_filtering_and_dropped_count() {
    let transport = VecTransport { records: Vec::new(), fail_next: false };
    let mut logger =
        Logger::with_interest(transport, Interest { min_severity: Some(Severity::WARN) }, 10, 20);

    // Filtered out (Info < Warn):
    assert!(logger.log(Severity::INFO, 1, Some("t"), "ignored") == Ok(false));
    assert_eq!(logger.transport().records.len(), 0);
    assert_eq!(logger.dropped_count(), 0);

    // Fail once -> increments dropped count:
    logger.transport_mut().fail_next = true;
    assert!(logger.log(Severity::WARN, 2, Some("t"), "dropped msg") == Err(Status::NO_SPACE));
    assert_eq!(logger.dropped_count(), 1);

    // Succeed -> reports `num_dropped = 1` and resets dropped count to 0:
    assert!(
        logger.emit_with(Severity::ERROR, 3, Some("t"), "recovered", |e| e.arg_i64("code", -5))
            == Ok(true)
    );
    assert_eq!(logger.dropped_count(), 0);
    assert_eq!(logger.transport().records.len(), 1);

    let parsed = parse_fxt_record(&logger.transport().records[0]);
    assert_eq!(parsed.severity, Severity::ERROR.into_raw());
    assert_eq!(parsed.timestamp, 3);
    assert_eq!(
        parsed.args,
        vec![
            ("pid".into(), ParsedVal::U64(10)),
            ("tid".into(), ParsedVal::U64(20)),
            ("num_dropped".into(), ParsedVal::U64(1)),
            ("tag".into(), ParsedVal::Str("t".into())),
            ("message".into(), ParsedVal::Str("recovered".into())),
            ("code".into(), ParsedVal::I64(-5)),
        ]
    );

    // `set_min_severity` normalizes unknown values, and `RecordEncoder::file_line` rolls back on overflow.
    logger.set_min_severity(Severity::from_raw_allow_unknown(0x35));
    assert!(logger.min_severity() == Severity::WARN);
    // 16B header + 24B "file"="a.rs" = 40B; 24B "line" doesn't fit in 48B, so neither is kept.
    let mut tiny = AlignedBuf::<48>::uninit();
    let mut enc = ok(RecordEncoder::begin(tiny.as_zeroed_mut(), Severity::INFO, 99));
    assert!(enc.file_line("a.rs", 7) == Err(Status::BUFFER_TOO_SMALL));
    let finished = ok(enc.finish());
    assert!(parse_fxt_record(finished).args.is_empty());
}

#[test]
fn test_logsink_on_init_decode_and_wait() {
    reset_kernel();
    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let iob_raw = with_kernel(|k| k.alloc_iob_handle());
    let svc_raw = with_kernel(|k| k.alloc_handle());

    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
        k.channel_wait_signals.entry(chan_raw).or_default().push_back(ZX_CHANNEL_READABLE);
    });
    // Deliver `OnInit` lazily inside `zx_object_wait_one` so the real
    // `SHOULD_WAIT -> zx_object_wait_one -> read` wait loop executes.
    let iob = unsafe { Iob::from_raw(iob_raw) };
    send_on_init_event(&server_chan, Some(iob), Some(Severity::DEBUG));
    with_kernel(|k| {
        let msg = k.channel_rx.entry(chan_raw).or_default().pop_front().expect("queued OnInit");
        k.channel_wait_deliver.entry(chan_raw).or_default().push_back(msg);
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        let mut client = ok(SyslogClient::connect_at(&svc, ZX_TIME_INFINITE));
        assert!(client.logger().min_severity() == Severity::DEBUG);
        assert!(ok(client.log_now(Severity::DEBUG, "dbg", "hello")));
        with_kernel(|k| {
            assert_eq!(k.wait_one_calls, 1);
            assert_eq!(k.iob_writes.len(), 1);
            assert_eq!(k.iob_writes[0].0, iob_raw);
        });
    }
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked after OnInit"));
}

#[test]
fn test_logsink_on_init_malformed_and_epitaph_zero_handle_leaks() {
    reset_kernel();
    let chan_raw = with_kernel(|k| k.alloc_handle());
    let stray = with_kernel(|k| k.alloc_iob_handle());
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let mut bad_buf = AlignedBuf::<64>::uninit();
    let b = bad_buf.as_zeroed_mut();
    // Wrong ordinal -> INVALID_ARGS, must close `stray`!
    assert!(write_header(b, 0, fidl_fuchsia_logger::LOG_SINK_ON_INIT_ORDINAL ^ 1, true));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
        k.channel_rx.entry(chan_raw).or_default().push_back(MockChannelMsg {
            bytes: b[..32].to_vec(),
            handles: vec![(stray, ZX_OBJ_TYPE_IOB, 0)],
        });
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        assert!(SyslogClient::connect_at(&svc, 0).err() == Some(Status::INVALID_ARGS));
    }
    with_kernel(|k| assert!(k.live_handles.is_empty(), "stray handle leaked on error"));

    // Epitaph test:
    let chan2 = with_kernel(|k| k.alloc_handle());
    let svc2 = with_kernel(|k| k.alloc_handle());
    let mut epi_buf = AlignedBuf::<32>::uninit();
    let eb = epi_buf.as_zeroed_mut();
    assert!(write_header(eb, 0, FIDL_ORDINAL_EPITAPH, false));
    eb[16..20].copy_from_slice(&Status::UNAVAILABLE.into_raw().to_le_bytes());
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan2);
        k.channel_rx
            .entry(chan2)
            .or_default()
            .push_back(MockChannelMsg { bytes: eb[..24].to_vec(), handles: vec![] });
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc2) });
        assert!(SyslogClient::connect_at(&svc, 0).err() == Some(Status::UNAVAILABLE));
    }
    with_kernel(|k| assert!(k.live_handles.is_empty()));

    // Epitaph carrying Status::SHOULD_WAIT must propagate verbatim (not treated as empty queue).
    let chan3 = with_kernel(|k| k.alloc_handle());
    let svc3 = with_kernel(|k| k.alloc_handle());
    eb[16..20].copy_from_slice(&Status::SHOULD_WAIT.into_raw().to_le_bytes());
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan3);
        k.channel_rx
            .entry(chan3)
            .or_default()
            .push_back(MockChannelMsg { bytes: eb[..24].to_vec(), handles: vec![] });
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc3) });
        assert!(SyslogClient::connect_at(&svc, 0).err() == Some(Status::SHOULD_WAIT));
    }
    with_kernel(|k| assert!(k.live_handles.is_empty()));
}

#[test]
fn test_logsink_connect_fallback_to_svc_and_peer_closed() {
    reset_kernel();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        // No PA_LOG_SINK -> opens `fuchsia.logger.LogSink` on `svc`, then waits
        // and observes PEER_CLOSED cleanly with zero handle leaks.
        assert!(SyslogClient::connect_at(&svc, 0).err() == Some(Status::PEER_CLOSED));
        with_kernel(|k| {
            assert_eq!(k.svc_opened.len(), 1);
            assert_eq!(k.svc_opened[0].0, svc_raw);
            assert_eq!(k.svc_opened[0].1, "fuchsia.logger.LogSink");
        });
    }
    with_kernel(|k| assert!(k.live_handles.is_empty(), "fallback leaked handles"));
}

#[test]
fn test_logsink_empty_on_init_returns_not_found_zero_leaks() {
    reset_kernel();
    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let svc_raw = with_kernel(|k| k.alloc_handle());
    send_on_init_event(&server_chan, None, Some(Severity::INFO));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
    });
    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        assert!(SyslogClient::connect_at(&svc, 0).err() == Some(Status::NOT_FOUND));
    }
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty()));
}

#[test]
fn test_zx_iob_writev_transport_and_syslog_client_end_to_end() {
    reset_kernel();
    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let iob_raw = with_kernel(|k| {
        k.boot_now = 777_000_000;
        k.alloc_iob_handle()
    });
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let iob = unsafe { Iob::from_raw(iob_raw) };

    send_on_init_event(&server_chan, Some(iob), Some(Severity::INFO));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
    });

    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        let mut client = ok(SyslogClient::connect_at(&svc, ZX_TIME_INFINITE));
        assert!(ok(client.log_now(Severity::DEBUG, "boot", "filtered")) == false);
        assert!(ok(client.log_now(Severity::INFO, "boot", "zx46 live")) == true);

        // Also test standalone IobTransport directly.
        let direct_raw = with_kernel(|k| k.alloc_handle());
        let mut direct = IobTransport::from_iob(unsafe { Iob::from_raw(direct_raw) });
        let mut rec_buf = [0u8; 64];
        let mut enc = ok(RecordEncoder::begin(&mut rec_buf, Severity::WARN, 888));
        ok(enc.message("direct"));
        let rec = ok(enc.finish());
        ok(direct.write_record(rec));

        with_kernel(|k| {
            assert_eq!(k.iob_writes.len(), 2);
            assert_eq!(k.iob_writes[0].0, iob_raw);
            assert_eq!(k.iob_writes[0].1, 0);
            assert_eq!(k.iob_writes[0].2, 0);
            let parsed = parse_fxt_record(&k.iob_writes[0].3);
            assert_eq!(parsed.severity, Severity::INFO.into_raw());
            assert_eq!(parsed.timestamp, 777_000_000);
            assert!(
                parsed.args.iter().any(|(k, v)| k == "tag" && *v == ParsedVal::Str("boot".into()))
            );
            assert!(
                parsed
                    .args
                    .iter()
                    .any(|(k, v)| k == "message" && *v == ParsedVal::Str("zx46 live".into()))
            );
            assert_eq!(k.iob_writes[1].0, direct_raw);
            assert_eq!(k.iob_writes[1].3.as_slice(), rec);
        });
    }
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked after SyslogClient drop"));
}

#[test]
fn test_repr_c_layout_and_size_invariants() {
    assert_eq!(core::mem::size_of::<IobTransport>(), 4);
    assert_eq!(core::mem::align_of::<IobTransport>(), 4);
    assert_eq!(core::mem::size_of::<ZxLogger>(), 32);
    assert_eq!(core::mem::align_of::<ZxLogger>(), 8);
    assert_eq!(core::mem::size_of::<Option<ZxLogger>>(), 40);
    assert_eq!(core::mem::size_of::<SyslogClient>(), 40);
    assert_eq!(core::mem::align_of::<SyslogClient>(), 8);
    assert_eq!(core::mem::size_of::<Option<SyslogClient>>(), 48);
    assert_eq!(core::mem::align_of::<Option<SyslogClient>>(), 8);
}

#[test]
fn test_syslog_client_empty_connect_in_place_accessors_and_drop() {
    reset_kernel();
    let mut client = SyslogClient::empty();
    assert!(!client.is_connected());
    assert!(client.min_severity() == Severity::INFO);
    assert_eq!(client.dropped_count(), 0);
    assert!(ok(client.log_now(Severity::ERROR, "empty", "ignored")) == false);
    // Idempotent teardown on an already-empty client closes zero handles.
    client.init_empty();
    client.init_empty();
    assert!(!client.is_connected());

    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let iob_raw = with_kernel(|k| {
        k.boot_now = 555_000_000;
        k.alloc_iob_handle()
    });
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let iob = unsafe { Iob::from_raw(iob_raw) };
    send_on_init_event(&server_chan, Some(iob), Some(Severity::WARN));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
    });

    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        ok(client.connect_in_place(&svc, ZX_TIME_INFINITE));
        assert!(client.is_connected());
        assert!(client.min_severity() == Severity::WARN);
        assert!(ok(client.log_now(Severity::INFO, "t", "filtered")) == false);

        client.set_min_severity(Severity::DEBUG);
        assert!(client.min_severity() == Severity::DEBUG);
        assert!(ok(client.log_now(Severity::DEBUG, "t", "emitted")) == true);
        assert_eq!(client.dropped_count(), 0);

        with_kernel(|k| {
            assert_eq!(k.iob_writes.len(), 1);
            assert_eq!(k.iob_writes[0].0, iob_raw);
        });

        // Explicit in-place teardown closes both `LogSink` and `Iob` handles immediately.
        client.init_empty();
        assert!(!client.is_connected());
        assert!(ok(client.log_now(Severity::ERROR, "t", "after drop")) == false);
        // Second call + scope-exit `Drop` are clean no-ops (no double-close).
        client.init_empty();
        with_kernel(|k| {
            assert!(!k.live_handles.contains(&chan_raw));
            assert!(!k.live_handles.contains(&iob_raw));
        });
    }
    drop(client);
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked after drop"));
}

#[test]
fn test_syslog_client_slot_helpers_lifecycle() {
    reset_kernel();
    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let iob_raw = with_kernel(|k| k.alloc_iob_handle());
    let svc_raw = with_kernel(|k| k.alloc_handle());
    let iob = unsafe { Iob::from_raw(iob_raw) };
    send_on_init_event(&server_chan, Some(iob), Some(Severity::INFO));
    with_kernel(|k| {
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
    });

    {
        let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
        let mut slot: Option<SyslogClient> = None;
        SyslogClient::init_empty_slot(&mut slot);
        assert!(!SyslogClient::is_connected_slot(&slot));

        ok(SyslogClient::connect_at_into(&svc, ZX_TIME_INFINITE, &mut slot));
        assert!(SyslogClient::is_connected_slot(&slot));

        slot = None;
        assert!(!SyslogClient::is_connected_slot(&slot));
        // Second call is an idempotent no-op.
        SyslogClient::init_empty_slot(&mut slot);
        with_kernel(|k| {
            assert!(!k.live_handles.contains(&chan_raw));
            assert!(!k.live_handles.contains(&iob_raw));
        });
    }
    drop(server_chan);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked after clearing slot"));
}

#[test]
fn test_syslog_client_async_handshake_and_errors() {
    reset_kernel();
    assert_eq!(SyslogClient::SLOTS, 1);

    let (client_chan, server_chan) = ok(Channel::create());
    let chan_raw = client_chan.into_raw();
    let svc_raw = with_kernel(|k| {
        k.boot_now = 777_000_000;
        k.startup_handles.insert(StartupHandleInfo::new(HandleType::LogSink, 0).as_raw(), chan_raw);
        k.alloc_handle()
    });
    // SAFETY: `svc_raw` was just allocated by the mock kernel and is not owned elsewhere.
    let svc = IncomingSvc::from_channel(unsafe { Channel::from_raw(svc_raw) });
    let mut client = SyslogClient::empty();

    let log_sink = ok(client.start_connect_at(&svc));
    assert!(!client.is_connected());
    assert!(!ok(client.log_now(Severity::ERROR, "t", "before init")));
    // Spurious wakeup before `OnInit` arrives returns `Ok(false)` without connecting.
    assert!(!ok(client.handle_log_sink_event(&log_sink)));
    assert!(!client.is_connected());

    // Deliver `OnInit` without a buffer -> `Err(NOT_FOUND)`.
    send_on_init_event(&server_chan, None, Some(Severity::INFO));
    assert!(matches!(client.handle_log_sink_event(&log_sink), Err(st) if st == Status::NOT_FOUND));
    assert!(!client.is_connected());

    // Deliver `OnInit` with an IOB -> installs logger and enables `log_now`.
    let iob_raw = with_kernel(|k| k.alloc_iob_handle());
    // SAFETY: `iob_raw` was just allocated by the mock kernel and is transferred into `OnInit`.
    send_on_init_event(&server_chan, Some(unsafe { Iob::from_raw(iob_raw) }), Some(Severity::WARN));
    assert!(ok(client.handle_log_sink_event(&log_sink)));
    assert!(client.is_connected());
    assert!(client.min_severity() == Severity::WARN);
    assert!(!ok(client.log_now(Severity::INFO, "t", "filtered")));
    assert!(ok(client.log_now(Severity::WARN, "t", "delivered")));
    with_kernel(|k| {
        assert_eq!(k.iob_writes.len(), 1);
        assert_eq!(k.iob_writes[0].0, iob_raw);
    });

    // Unexpected event once already connected returns `Err(BAD_STATE)`.
    assert!(matches!(client.handle_log_sink_event(&log_sink), Err(st) if st == Status::BAD_STATE));

    drop(log_sink);
    drop(client);
    drop(server_chan);
    drop(svc);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "handles leaked after async handshake"));
}
