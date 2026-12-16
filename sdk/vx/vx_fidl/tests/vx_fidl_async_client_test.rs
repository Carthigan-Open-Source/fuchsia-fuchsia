// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `vx_fidl` frame bounds, epitaph decoding,
//! `try_dispatch_channel_msg_with_buf`, and `vx_fidl_async_client` event and
//! discardable-reply helpers.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use vx_async::PacketAction;
use vx_fidl::endpoints::{ProtocolMarker, SynchronousProxy};
use vx_fidl::server::{
    UNKNOWN_DRAIN_BYTES, UNKNOWN_DRAIN_HANDLES, handle_unknown_request,
    try_dispatch_channel_msg_with_buf,
};
use vx_fidl::{
    AlignedBuf, EventSender, FidlProtocol, ProtocolOpenness, Responder, check_rx_bounds,
    check_tx_bounds, decode_epitaph,
};
use vx_fidl_async_client::{
    AsyncClient, FIDL_EPITAPH_SIZE, FIDL_ORDINAL_EPITAPH, PendingCall, PortWait, ReplyLen, Txid,
    read_event_into, validate_event_header, wait_for_event_into, wait_for_event_on_port_into,
    wait_for_reply_may_discard_into, wait_for_reply_on_port_into,
};
use vx_fidl_wire::{
    FIDL_FRAMEWORK_ERR_REPLY_SIZE, FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
    FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD, FIDL_HEADER_SIZE, write_header, write_union_inline,
};
use vx_types::{
    ZX_CHANNEL_PEER_CLOSED, ZX_CHANNEL_READABLE, ZX_ERR_ACCESS_DENIED, ZX_ERR_BUFFER_TOO_SMALL,
    ZX_ERR_PEER_CLOSED, ZX_ERR_SHOULD_WAIT, ZX_ERR_TIMED_OUT, ZX_HANDLE_INVALID,
    ZX_OBJ_TYPE_CHANNEL, ZX_OK, ZX_TIME_INFINITE, ZxHandle, ZxHandleDisposition, ZxHandleInfo,
    ZxPacketSignal, ZxPortPacket, ZxSignals, ZxStatus, ZxTime,
};
use vx_zx::{
    AsHandleRef, Channel, HandleInfo, HandleRef, Port, Status, ZX_CHANNEL_READ_MAY_DISCARD,
};

#[derive(Clone)]
struct Msg {
    bytes: Vec<u8>,
    handles: Vec<ZxHandle>,
}

#[derive(Default)]
struct MockKernel {
    next: ZxHandle,
    live: BTreeSet<ZxHandle>,
    peer_closed: BTreeSet<ZxHandle>,
    rx: BTreeMap<ZxHandle, VecDeque<Msg>>,
    tx: BTreeMap<ZxHandle, Vec<Vec<u8>>>,
    wait_one_results: VecDeque<(Result<ZxSignals, ZxStatus>, Option<(ZxHandle, Msg)>)>,
    wait_async_calls: Vec<(ZxHandle, ZxHandle, u64, ZxSignals, u32)>,
    port_wait_results: VecDeque<(Result<ZxPortPacket, ZxStatus>, Option<(ZxHandle, Msg)>)>,
    canceled_keys: Vec<(ZxHandle, u64)>,
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
        self.next = 10;
    }

    fn alloc(&mut self) -> ZxHandle {
        let h = self.next;
        self.next += 1;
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
            assert!(k.live.remove(&handle), "double close of {handle}");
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
    _handles: *mut ZxHandleDisposition,
    _num_handles: u32,
) -> ZxStatus {
    with_kernel(|k| {
        let slice = unsafe { std::slice::from_raw_parts(bytes, num_bytes as usize) };
        k.tx.entry(handle).or_default().push(slice.to_vec());
        ZX_OK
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
        let Some(front) = k.rx.get(&handle).and_then(VecDeque::front) else {
            return if k.peer_closed.contains(&handle) {
                ZX_ERR_PEER_CLOSED
            } else {
                ZX_ERR_SHOULD_WAIT
            };
        };
        unsafe {
            if !actual_bytes.is_null() {
                *actual_bytes = front.bytes.len() as u32;
            }
            if !actual_handles.is_null() {
                *actual_handles = front.handles.len() as u32;
            }
        }
        if front.bytes.len() > num_bytes as usize || front.handles.len() > num_handles as usize {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0
                && let Some(popped) = k.rx.get_mut(&handle).and_then(VecDeque::pop_front)
            {
                for h in popped.handles {
                    k.live.remove(&h);
                }
            }
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        let msg = k.rx.get_mut(&handle).unwrap().pop_front().unwrap();
        unsafe {
            std::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
            for (i, &h) in msg.handles.iter().enumerate() {
                *handles.add(i) = ZxHandleInfo {
                    handle: h,
                    ty: ZX_OBJ_TYPE_CHANNEL,
                    rights: 0xFFFF_FFFF,
                    unused: 0,
                };
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_one(
    _handle: ZxHandle,
    _signals: ZxSignals,
    _deadline: ZxTime,
    observed: *mut ZxSignals,
) -> ZxStatus {
    with_kernel(|k| match k.wait_one_results.pop_front() {
        Some((Ok(sig), deliver)) => {
            if let Some((h, msg)) = deliver {
                k.rx.entry(h).or_default().push_back(msg);
            }
            if !observed.is_null() {
                unsafe { *observed = sig };
            }
            ZX_OK
        }
        Some((Err(st), _)) => st,
        None => ZX_ERR_TIMED_OUT,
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
        k.wait_async_calls.push((handle, port, key, signals, options));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_wait(
    _port: ZxHandle,
    _deadline: ZxTime,
    packet: *mut ZxPortPacket,
) -> ZxStatus {
    with_kernel(|k| match k.port_wait_results.pop_front() {
        Some((Ok(pkt), deliver)) => {
            if let Some((h, msg)) = deliver {
                k.rx.entry(h).or_default().push_back(msg);
            }
            unsafe { *packet = pkt };
            ZX_OK
        }
        Some((Err(st), _)) => st,
        None => ZX_ERR_TIMED_OUT,
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_cancel_key(port: ZxHandle, _options: u32, key: u64) -> ZxStatus {
    with_kernel(|k| {
        k.canceled_keys.push((port, key));
        ZX_OK
    })
}

fn epitaph_bytes(raw_status: i32) -> Vec<u8> {
    let mut buf = AlignedBuf::<FIDL_EPITAPH_SIZE>::uninit();
    let s = buf.as_zeroed_mut();
    assert!(write_header(s, 0, FIDL_ORDINAL_EPITAPH, false));
    s[16..20].copy_from_slice(&raw_status.to_le_bytes());
    s.to_vec()
}

fn header_bytes(txid: u32, ordinal: u64, flexible: bool) -> Vec<u8> {
    let mut buf = AlignedBuf::<FIDL_HEADER_SIZE>::uninit();
    let s = buf.as_zeroed_mut();
    assert!(write_header(s, txid, ordinal, flexible));
    s.to_vec()
}

#[test]
fn bounds_and_epitaph_and_responder_checks() {
    let mut buf = AlignedBuf::<32>::uninit();
    let s = buf.as_zeroed_mut();
    assert!(check_rx_bounds(s, 0) == Err(Status::INVALID_ARGS));
    assert!(check_rx_bounds(s, FIDL_ORDINAL_EPITAPH) == Err(Status::INVALID_ARGS));
    assert!(check_rx_bounds(&s[1..], 7) == Err(Status::INVALID_ARGS));
    assert!(check_rx_bounds(&s[..8], 7) == Err(Status::BUFFER_TOO_SMALL));
    assert!(check_tx_bounds(s, 7, 65) == Err(Status::OUT_OF_RANGE));
    assert!(check_tx_bounds(s, 7, 0) == Ok(()));

    assert!(
        Responder::new(HandleRef::invalid(), 1, 0).send(false, s, &mut [])
            == Err(Status::INVALID_ARGS)
    );
    assert!(
        Responder::new(HandleRef::invalid(), 1, FIDL_ORDINAL_EPITAPH).send(false, s, &mut [])
            == Err(Status::INVALID_ARGS)
    );
    assert!(
        EventSender::new(HandleRef::invalid()).send(0, false, s, &mut [])
            == Err(Status::INVALID_ARGS)
    );
    assert!(
        EventSender::new(HandleRef::invalid()).send(FIDL_ORDINAL_EPITAPH, false, s, &mut [])
            == Err(Status::INVALID_ARGS)
    );

    let mut epi = AlignedBuf::<FIDL_EPITAPH_SIZE>::uninit();
    assert!(decode_epitaph(epi.as_zeroed_mut()).is_none());
    let es = epi.as_zeroed_mut();
    es.copy_from_slice(&epitaph_bytes(ZX_ERR_SHOULD_WAIT));
    assert!(decode_epitaph(es) == Some(Status::SHOULD_WAIT));
    // `validate_event_header` checks `expected_ordinal` before decoding epitaphs.
    assert!(validate_event_header(es, 0, 0) == Err(Status::INVALID_ARGS));
    assert!(validate_event_header(es, 0, FIDL_ORDINAL_EPITAPH) == Err(Status::INVALID_ARGS));
    es.copy_from_slice(&epitaph_bytes(0));
    assert!(decode_epitaph(es) == Some(Status::PEER_CLOSED));
}

#[test]
fn event_receive_handles_should_wait_epitaph_wrong_ordinal_and_port_cancel() {
    const EVT_ORD: u64 = 0x1234_5678_9abc_def0;
    with_kernel(|k| k.reset());
    let ch = unsafe { Channel::from_raw(with_kernel(|k| k.alloc())) };
    let port = unsafe { Port::from_raw(with_kernel(|k| k.alloc())) };
    let mut buf = AlignedBuf::<64>::uninit();
    let mut handles = [const { HandleInfo::invalid() }; 2];
    // Empty queue -> Ok(false) and clears stale `out_len`.
    let mut len = ReplyLen::new(99, 3);
    assert!(
        read_event_into(&ch, EVT_ORD, buf.as_zeroed_mut(), &mut handles, &mut len) == Ok(false)
    );
    assert!(len == ReplyLen::ZERO);

    // `wait_for_event_into` exercises `zx_object_wait_one` when initially empty.
    with_kernel(|k| {
        k.wait_one_results.push_back((
            Ok(ZX_CHANNEL_READABLE),
            Some((
                ch.raw_handle(),
                Msg { bytes: header_bytes(0, EVT_ORD, false), handles: vec![] },
            )),
        ));
    });
    assert!(
        wait_for_event_into(
            &ch,
            EVT_ORD,
            ZX_TIME_INFINITE,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Ok(())
    );
    assert_eq!(len.byte_len(), FIDL_HEADER_SIZE);
    with_kernel(|k| assert!(k.wait_one_results.is_empty()));

    // Epitaph carrying SHOULD_WAIT propagates as Err(SHOULD_WAIT), not Ok(false).
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: epitaph_bytes(ZX_ERR_SHOULD_WAIT), handles: vec![] });
    });
    assert!(
        wait_for_event_into(
            &ch,
            EVT_ORD,
            ZX_TIME_INFINITE,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Err(Status::SHOULD_WAIT)
    );

    // Epitaph with stray handle -> INVALID_ARGS and closes handle.
    let stray = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: epitaph_bytes(ZX_ERR_PEER_CLOSED), handles: vec![stray] });
    });
    assert!(
        read_event_into(&ch, EVT_ORD, buf.as_zeroed_mut(), &mut handles, &mut len)
            == Err(Status::INVALID_ARGS)
    );
    with_kernel(|k| assert!(!k.live.contains(&stray)));

    // Wrong ordinal -> INVALID_ARGS.
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(0, EVT_ORD ^ 1, false), handles: vec![] });
    });
    assert!(
        read_event_into(&ch, EVT_ORD, buf.as_zeroed_mut(), &mut handles, &mut len)
            == Err(Status::INVALID_ARGS)
    );

    // Port wait timeout cancels wait key via zx_port_cancel_key.
    let wait = PortWait::new(&port, 0xCAFE, 123);
    assert!(
        wait_for_event_on_port_into(
            &ch,
            &wait,
            EVT_ORD,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Err(Status::TIMED_OUT)
    );
    with_kernel(|k| assert_eq!(k.canceled_keys, vec![(port.raw_handle(), 0xCAFE)]));

    // Port wait drains queued event delivered lazily alongside PEER_CLOSED | READABLE.
    with_kernel(|k| {
        k.wait_async_calls.clear();
        let pkt = ZxPortPacket::from_signal(
            0xCAFE,
            ZX_OK,
            ZxPacketSignal {
                trigger: ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                observed: ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                count: 1,
                timestamp: 0,
                reserved1: 0,
            },
        );
        k.port_wait_results.push_back((
            Ok(pkt),
            Some((ch.raw_handle(), Msg { bytes: header_bytes(0, EVT_ORD, true), handles: vec![] })),
        ));
    });
    assert!(
        wait_for_event_on_port_into(
            &ch,
            &wait,
            EVT_ORD,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Ok(())
    );
    assert_eq!(len.byte_len(), FIDL_HEADER_SIZE);
    with_kernel(|k| {
        assert!(k.port_wait_results.is_empty());
        assert_eq!(k.wait_async_calls.len(), 1);
    });

    // `wait_for_reply_on_port_into` waits on port and skips a stale reply before matching.
    const REPLY_ORD: u64 = 0x5555;
    let pending = PendingCall::new(Txid::new(2).unwrap(), REPLY_ORD, false);
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(1, REPLY_ORD, false), handles: vec![] });
        let pkt = ZxPortPacket::from_signal(
            0xCAFE,
            ZX_OK,
            ZxPacketSignal {
                trigger: ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                observed: ZX_CHANNEL_READABLE,
                count: 1,
                timestamp: 0,
                reserved1: 0,
            },
        );
        k.port_wait_results.push_back((
            Ok(pkt),
            Some((
                ch.raw_handle(),
                Msg { bytes: header_bytes(2, REPLY_ORD, false), handles: vec![] },
            )),
        ));
    });
    assert!(
        wait_for_reply_on_port_into(
            &ch,
            &wait,
            &pending,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Ok(())
    );
    assert_eq!(len.byte_len(), FIDL_HEADER_SIZE);
    with_kernel(|k| assert!(k.port_wait_results.is_empty()));

    // Empty queue with closed peer returns PEER_CLOSED immediately.
    with_kernel(|k| {
        k.peer_closed.insert(ch.raw_handle());
    });
    assert!(
        read_event_into(&ch, EVT_ORD, buf.as_zeroed_mut(), &mut handles, &mut len)
            == Err(Status::PEER_CLOSED)
    );

    drop(port);
    drop(ch);
    with_kernel(|k| assert!(k.live.is_empty(), "leaked: {:?}", k.live));
}

#[test]
fn wait_for_reply_may_discard_drops_oversized_reply() {
    const ORD: u64 = 0x9999;
    with_kernel(|k| k.reset());
    let ch = unsafe { Channel::from_raw(with_kernel(|k| k.alloc())) };
    let stray = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: vec![0u8; 64], handles: vec![stray] });
    });
    let pending = PendingCall::new(Txid::MIN, ORD, false);
    let mut buf = AlignedBuf::<32>::uninit();
    let mut handles: [HandleInfo; 0] = [];
    let mut len = ReplyLen::ZERO;
    assert!(
        wait_for_reply_may_discard_into(
            &ch,
            &pending,
            0,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    with_kernel(|k| {
        assert!(k.rx.get(&ch.raw_handle()).is_none_or(VecDeque::is_empty));
        assert!(!k.live.contains(&stray));
    });

    // Excess handles when bytes fit are also discarded and closed.
    let excess = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(1, ORD, false), handles: vec![excess] });
    });
    len = ReplyLen::new(16, 1);
    assert!(
        wait_for_reply_may_discard_into(
            &ch,
            &pending,
            0,
            buf.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    assert!(len == ReplyLen::ZERO);
    with_kernel(|k| {
        assert!(k.rx.get(&ch.raw_handle()).is_none_or(VecDeque::is_empty));
        assert!(!k.live.contains(&excess));
    });

    // 16-byte buffer still recovers a 24-byte zero-handle epitaph verbatim instead of discarding it.
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: epitaph_bytes(ZX_ERR_ACCESS_DENIED), handles: vec![] });
    });
    let mut small = AlignedBuf::<FIDL_HEADER_SIZE>::uninit();
    assert!(
        wait_for_reply_may_discard_into(
            &ch,
            &pending,
            0,
            small.as_zeroed_mut(),
            &mut handles,
            &mut len
        ) == Err(Status::ACCESS_DENIED)
    );
    with_kernel(|k| assert!(k.rx.get(&ch.raw_handle()).is_none_or(VecDeque::is_empty)));

    drop(ch);
    with_kernel(|k| assert!(k.live.is_empty(), "leaked: {:?}", k.live));
}

struct DummySync(Channel);
impl SynchronousProxy for DummySync {
    fn from_channel(c: Channel) -> Self {
        Self(c)
    }
    fn into_channel(self) -> Channel {
        self.0
    }
    fn as_channel(&self) -> &Channel {
        &self.0
    }
}

struct DummyOpenMarker;
impl ProtocolMarker for DummyOpenMarker {
    type SynchronousProxy = DummySync;
    const DEBUG_NAME: &'static str = "test.DummyOpen";
}
impl FidlProtocol for DummyOpenMarker {
    const PROTOCOL_NAME: &'static str = "test.DummyOpen";
    const OPENNESS: ProtocolOpenness = ProtocolOpenness::Open;
    const OPENNESS_TABLE: &'static [u64] = &[2, 1, 0x1111];
    const MAX_MSG_BYTES: usize = 32;
    const MAX_HANDLES: usize = 1;
    type MsgBuf = [u64; 4];
    type HandleBuf = [HandleInfo; 1];
    type Request<'a> = ();
    type ControlHandle<'a> = ();
    fn init_handle_buf() -> Self::HandleBuf {
        [HandleInfo::invalid()]
    }
    fn handle_buf_slice(buf: &mut Self::HandleBuf) -> &mut [HandleInfo] {
        buf
    }
    fn decode<'a>(_: HandleRef<'a>, msg: &'a [u8], _: &'a mut [HandleInfo]) -> Option<()> {
        (msg.len() == 16 && u64::from_le_bytes(msg[8..16].try_into().unwrap()) == 0x1111)
            .then_some(())
    }
    fn control_handle<'a>(_: HandleRef<'a>) {}
}

#[test]
fn try_dispatch_distinguishes_empty_and_drains_oversized_unknown() {
    with_kernel(|k| k.reset());
    let ch = unsafe { Channel::from_raw(with_kernel(|k| k.alloc())) };
    let mut buf = AlignedBuf::<32>::uninit();
    let mut state = 0usize;
    let mut handler = |s: &mut usize, (), ()| -> Result<(), Status> {
        *s += 1;
        Ok(())
    };
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Ok(false)
    );

    // Oversized unknown flexible two-way request -> drained and receives FrameworkErr reply.
    let mut big = vec![0u8; 64];
    big[..16].copy_from_slice(&header_bytes(5, 0x2222, true));
    let stray = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: big, handles: vec![stray] });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Ok(true)
    );
    assert_eq!(state, 0);
    with_kernel(|k| {
        assert!(!k.live.contains(&stray));
        let sent = k.tx.get(&ch.raw_handle()).expect("FrameworkErr reply");
        assert_eq!(sent.len(), 1);
        let mut expected_buf = AlignedBuf::<FIDL_FRAMEWORK_ERR_REPLY_SIZE>::uninit();
        let expected = expected_buf.as_zeroed_mut();
        assert!(write_header(expected, 5, 0x2222, true));
        assert!(write_union_inline(
            expected,
            FIDL_HEADER_SIZE,
            FIDL_FRAMEWORK_ERR_UNION_ORDINAL,
            FIDL_FRAMEWORK_ERR_UNKNOWN_METHOD as u32,
            0,
        ));
        assert_eq!(sent[0].as_slice(), expected);
    });

    // Unaligned slice works with `handle_unknown_request`.
    let mut unaligned = [0u8; FIDL_HEADER_SIZE + 1];
    unaligned[1..].copy_from_slice(&header_bytes(0, 0x3333, true));
    assert!(
        handle_unknown_request::<DummyOpenMarker>(ch.as_handle_ref(), &unaligned[1..])
            == PacketAction::Rearm
    );

    // Oversized message exceeding `UNKNOWN_DRAIN_BYTES` returns `BUFFER_TOO_SMALL` and stays queued.
    let huge = vec![0u8; UNKNOWN_DRAIN_BYTES + 8];
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle()).or_default().push_back(Msg { bytes: huge, handles: vec![] });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    with_kernel(|k| {
        assert_eq!(k.rx.get(&ch.raw_handle()).map(VecDeque::len), Some(1));
        k.rx.clear();
    });

    // Oversized message exceeding `UNKNOWN_DRAIN_HANDLES` returns `BUFFER_TOO_SMALL`.
    let many_handles: Vec<ZxHandle> =
        (0..=UNKNOWN_DRAIN_HANDLES).map(|_| with_kernel(|k| k.alloc())).collect();
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(0, 0x2222, true), handles: many_handles.clone() });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    with_kernel(|k| {
        k.rx.clear();
        for h in many_handles {
            k.live.remove(&h);
        }
    });

    // Unknown strict, known malformed, and incoming epitaph all return `NOT_SUPPORTED`.
    for bad_msg in
        [header_bytes(0, 0x2222, false), vec![0u8; 24], epitaph_bytes(ZX_ERR_PEER_CLOSED)]
    {
        let mut msg = bad_msg;
        if msg.len() == 24 && msg[8..16] == [0u8; 8] {
            msg[..16].copy_from_slice(&header_bytes(1, 0x1111, true));
        }
        with_kernel(|k| {
            k.rx.entry(ch.raw_handle()).or_default().push_back(Msg { bytes: msg, handles: vec![] });
        });
        assert!(
            try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
                ch.as_handle_ref(),
                buf.as_uninit_bytes_mut(),
                &mut state,
                &mut handler,
            ) == Err(Status::NOT_SUPPORTED)
        );
    }

    // Handler error propagates verbatim.
    let mut failing = |_: &mut usize, (), ()| -> Result<(), Status> { Err(Status::INTERNAL) };
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(1, 0x1111, false), handles: vec![] });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyOpenMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut failing,
        ) == Err(Status::INTERNAL)
    );

    // Closed protocol returns `BUFFER_TOO_SMALL` directly on oversized input; Ajar rejects unknown flexible two-way.
    struct DummyClosedMarker;
    impl ProtocolMarker for DummyClosedMarker {
        type SynchronousProxy = DummySync;
        const DEBUG_NAME: &'static str = "test.DummyClosed";
    }
    impl FidlProtocol for DummyClosedMarker {
        const PROTOCOL_NAME: &'static str = "test.DummyClosed";
        const OPENNESS: ProtocolOpenness = ProtocolOpenness::Closed;
        const OPENNESS_TABLE: &'static [u64] = &[0, 0];
        const MAX_MSG_BYTES: usize = 32;
        const MAX_HANDLES: usize = 0;
        type MsgBuf = [u64; 4];
        type HandleBuf = [HandleInfo; 0];
        type Request<'a> = ();
        type ControlHandle<'a> = ();
        fn init_handle_buf() -> Self::HandleBuf {
            []
        }
        fn handle_buf_slice(b: &mut Self::HandleBuf) -> &mut [HandleInfo] {
            b
        }
        fn decode<'a>(_: HandleRef<'a>, _: &'a [u8], _: &'a mut [HandleInfo]) -> Option<()> {
            None
        }
        fn control_handle<'a>(_: HandleRef<'a>) {}
    }
    struct DummyAjarMarker;
    impl ProtocolMarker for DummyAjarMarker {
        type SynchronousProxy = DummySync;
        const DEBUG_NAME: &'static str = "test.DummyAjar";
    }
    impl FidlProtocol for DummyAjarMarker {
        const PROTOCOL_NAME: &'static str = "test.DummyAjar";
        const OPENNESS: ProtocolOpenness = ProtocolOpenness::Ajar;
        const OPENNESS_TABLE: &'static [u64] = &[1, 0];
        const MAX_MSG_BYTES: usize = 32;
        const MAX_HANDLES: usize = 0;
        type MsgBuf = [u64; 4];
        type HandleBuf = [HandleInfo; 0];
        type Request<'a> = ();
        type ControlHandle<'a> = ();
        fn init_handle_buf() -> Self::HandleBuf {
            []
        }
        fn handle_buf_slice(b: &mut Self::HandleBuf) -> &mut [HandleInfo] {
            b
        }
        fn decode<'a>(_: HandleRef<'a>, _: &'a [u8], _: &'a mut [HandleInfo]) -> Option<()> {
            None
        }
        fn control_handle<'a>(_: HandleRef<'a>) {}
    }
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: vec![0u8; 64], handles: vec![] });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyClosedMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    with_kernel(|k| k.rx.clear());
    with_kernel(|k| {
        k.rx.entry(ch.raw_handle())
            .or_default()
            .push_back(Msg { bytes: header_bytes(7, 0x2222, true), handles: vec![] });
    });
    assert!(
        try_dispatch_channel_msg_with_buf::<DummyAjarMarker, _, _>(
            ch.as_handle_ref(),
            buf.as_uninit_bytes_mut(),
            &mut state,
            &mut handler,
        ) == Err(Status::NOT_SUPPORTED)
    );

    drop(ch);
    with_kernel(|k| assert!(k.live.is_empty(), "leaked: {:?}", k.live));
}

#[test]
fn call_may_discard_recovers_after_timed_out_oversized_reply() {
    const BIG_ORD: u64 = 0x1111;
    const SMALL_ORD: u64 = 0x2222;
    with_kernel(|k| k.reset());
    let raw = with_kernel(|k| k.alloc());
    let mut client = AsyncClient::new(unsafe { Channel::from_raw(raw) });
    let mut req = AlignedBuf::<FIDL_HEADER_SIZE>::uninit();
    let mut req_h = [];
    let mut big_resp = AlignedBuf::<64>::uninit();
    let mut small_resp = AlignedBuf::<24>::uninit();
    let mut resp_h: [HandleInfo; 0] = [];

    // Call 1 (txid 1) times out before its 64-byte reply arrives.
    with_kernel(|k| k.wait_one_results.push_back((Err(ZX_ERR_TIMED_OUT), None)));
    assert!(
        client.call_may_discard(
            BIG_ORD,
            false,
            0,
            req.as_zeroed_mut(),
            &mut req_h,
            big_resp.as_zeroed_mut(),
            &mut resp_h,
        ) == Err(Status::TIMED_OUT)
    );

    // 1. Two stale messages (oversized late reply for txid 1 + stray event, each
    //    with a handle) arrive BEFORE call 2. `call_may_discard` loops until empty
    //    prior to sending, so call 2 (txid 2) succeeds directly.
    let stray = with_kernel(|k| k.alloc());
    let stray_ev = with_kernel(|k| k.alloc());
    let mut late = header_bytes(1, BIG_ORD, false);
    late.resize(64, 0xAB);
    let stale_event = header_bytes(0, BIG_ORD, false);
    let reply2 = header_bytes(2, SMALL_ORD, false);
    with_kernel(|k| {
        let q = k.rx.entry(raw).or_default();
        q.push_back(Msg { bytes: late.clone(), handles: vec![stray] });
        q.push_back(Msg { bytes: stale_event.clone(), handles: vec![stray_ev] });
        k.wait_one_results.push_back((
            Ok(ZX_CHANNEL_READABLE),
            Some((raw, Msg { bytes: reply2, handles: vec![] })),
        ));
    });
    let Ok(len) = client.call_may_discard(
        SMALL_ORD,
        false,
        ZX_TIME_INFINITE,
        req.as_zeroed_mut(),
        &mut req_h,
        small_resp.as_zeroed_mut(),
        &mut resp_h,
    ) else {
        panic!("call 2 must succeed directly after pre-send drain discards stale messages");
    };
    assert_eq!(len.byte_len(), FIDL_HEADER_SIZE);
    with_kernel(|k| {
        assert!(!k.live.contains(&stray));
        assert!(!k.live.contains(&stray_ev));
    });

    // 2. Oversized late reply and a stray event arrive IN FLIGHT ahead of txid 3's
    //    queued reply. Post-discard non-blocking drain loops past both and returns reply 3.
    let stray2 = with_kernel(|k| k.alloc());
    let stray2_ev = with_kernel(|k| k.alloc());
    let pending3 = PendingCall::new(Txid::new(3).unwrap(), SMALL_ORD, false);
    let reply3 = header_bytes(3, SMALL_ORD, false);
    with_kernel(|k| {
        let q = k.rx.entry(raw).or_default();
        q.push_back(Msg { bytes: late.clone(), handles: vec![stray2] });
        q.push_back(Msg { bytes: stale_event, handles: vec![stray2_ev] });
        q.push_back(Msg { bytes: reply3, handles: vec![] });
    });
    let Ok(len3) = client.wait_pending_may_discard(
        pending3,
        ZX_TIME_INFINITE,
        small_resp.as_zeroed_mut(),
        &mut resp_h,
    ) else {
        panic!("post-discard drain must recover matching reply queued behind stale messages");
    };
    assert_eq!(len3.byte_len(), FIDL_HEADER_SIZE);
    with_kernel(|k| {
        assert!(!k.live.contains(&stray2));
        assert!(!k.live.contains(&stray2_ev));
    });

    // 3. Oversized message arrives IN FLIGHT with no reply queued behind it -> returns
    //    BUFFER_TOO_SMALL immediately without blocking (since it may be our own reply).
    with_kernel(|k| {
        k.wait_one_results.push_back((
            Ok(ZX_CHANNEL_READABLE),
            Some((raw, Msg { bytes: late, handles: vec![] })),
        ));
    });
    assert!(
        client.call_may_discard(
            SMALL_ORD,
            false,
            ZX_TIME_INFINITE,
            req.as_zeroed_mut(),
            &mut req_h,
            small_resp.as_zeroed_mut(),
            &mut resp_h,
        ) == Err(Status::BUFFER_TOO_SMALL)
    );
    with_kernel(|k| assert!(k.rx.get(&raw).is_none_or(VecDeque::is_empty)));

    // 4. Queued RFC-0053 epitaph is propagated verbatim by pre-send drain without writing.
    let tx_before = with_kernel(|k| k.tx.get(&raw).map_or(0, Vec::len));
    with_kernel(|k| {
        k.rx.entry(raw)
            .or_default()
            .push_back(Msg { bytes: epitaph_bytes(ZX_ERR_ACCESS_DENIED), handles: vec![] });
    });
    assert!(
        client.call_may_discard(
            SMALL_ORD,
            false,
            ZX_TIME_INFINITE,
            req.as_zeroed_mut(),
            &mut req_h,
            small_resp.as_zeroed_mut(),
            &mut resp_h,
        ) == Err(Status::ACCESS_DENIED)
    );
    assert_eq!(with_kernel(|k| k.tx.get(&raw).map_or(0, Vec::len)), tx_before);

    drop(client);
    with_kernel(|k| assert!(k.live.is_empty(), "leaked: {:?}", k.live));
}
