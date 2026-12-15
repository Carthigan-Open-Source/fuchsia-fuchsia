// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host compilation and literal FIDL v2 wire-byte test for the `Server` codegen facet
//! (`Types` + `CodingTable` + `Server` compiled as `#![no_std]` `#![forbid(unsafe_code)]`
//! `#![deny(warnings)]` in `fidl_server_fixture`):
//! 1. Request field extraction from literal padded wire bytes and `zx_handle_replace`
//!    handle rights attenuation (`ZX_RIGHTS_BASIC`).
//! 2. `Responder` (`send`, `send_ok`, `send_err`) and `EventSender` (`send_on_ready`,
//!    `send_on_notice`) wire encoding verified byte-for-byte against literal FIDL v2 bytes.
//! 3. RFC-0138 `open` / `ajar` / `closed` unknown-method handling (handle closing via
//!    `zx_handle_close` and exact 32-byte `FrameworkErr::UnknownMethod` reply on `OpenSvc`).

#![deny(warnings)]

use core::cell::RefCell;

use fidl_server_fixture::{
    AjarSvcEventSender, AjarSvcMarker, AjarSvcRequest, ClosedSvcEventSender, ClosedSvcMarker,
    ClosedSvcRequest, OpenSvcFlexEchoResponder, OpenSvcMarker, OpenSvcRequest,
    decode_ajar_svc_request, decode_closed_svc_request, decode_open_svc_request,
};
use vx_fidl::{AlignedBuf, FidlProtocol, ProtocolOpenness};
use vx_zx::{Event, HandleInfo, HandleRef, NullableHandle, ObjectType, Rights, Signals, Status};

#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedDisp {
    operation: u32,
    handle: u32,
    object_type: u32,
    rights: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedWrite {
    channel: u32,
    bytes: Vec<u8>,
    handles: Vec<CapturedDisp>,
}

std::thread_local! {
    static CLOSED_HANDLES: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static REPLACED_HANDLES: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    static WRITTEN_MSGS: RefCell<Vec<CapturedWrite>> = const { RefCell::new(Vec::new()) };
    static MOCK_READ_QUEUE: RefCell<Option<(Vec<u8>, Vec<vx_types::ZxHandleInfo>)>> =
        const { RefCell::new(None) };
}

fn reset_mock_state() {
    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());
    REPLACED_HANDLES.with(|r| r.borrow_mut().clear());
    WRITTEN_MSGS.with(|w| w.borrow_mut().clear());
    MOCK_READ_QUEUE.with(|q| *q.borrow_mut() = None);
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(h: u32) -> i32 {
    if h != 0 {
        CLOSED_HANDLES.with(|c| c.borrow_mut().push(h));
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_replace(h: u32, rights: u32, out: *mut u32) -> i32 {
    REPLACED_HANDLES.with(|r| r.borrow_mut().push((h, rights)));
    if !out.is_null() {
        // SAFETY: Host stub writes attenuated handle ID to valid caller out-pointer.
        unsafe {
            *out = h | 0x1000_0000;
        }
    }
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write(
    chan: u32,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *const u32,
    num_handles: u32,
) -> i32 {
    let msg = if num_bytes == 0 || bytes.is_null() {
        Vec::new()
    } else {
        // SAFETY: `bytes` is readable for `num_bytes` bytes during the syscall.
        unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize).to_vec() }
    };
    let hs = if num_handles == 0 || handles.is_null() {
        Vec::new()
    } else {
        // SAFETY: `handles` is readable for `num_handles` handle words during the syscall.
        let slice = unsafe { core::slice::from_raw_parts(handles, num_handles as usize) };
        slice
            .iter()
            .map(|&h| CapturedDisp {
                operation: vx_types::ZX_HANDLE_OP_MOVE,
                handle: h,
                object_type: vx_types::ZX_OBJ_TYPE_NONE,
                rights: vx_types::ZX_RIGHT_SAME_RIGHTS,
            })
            .collect()
    };
    WRITTEN_MSGS
        .with(|w| w.borrow_mut().push(CapturedWrite { channel: chan, bytes: msg, handles: hs }));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write_etc(
    chan: u32,
    _options: u32,
    bytes: *const u8,
    num_bytes: u32,
    handles: *mut vx_types::ZxHandleDisposition,
    num_handles: u32,
) -> i32 {
    let msg = if num_bytes == 0 || bytes.is_null() {
        Vec::new()
    } else {
        // SAFETY: `bytes` is readable for `num_bytes` bytes during the syscall.
        unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize).to_vec() }
    };
    let hs = if num_handles == 0 || handles.is_null() {
        Vec::new()
    } else {
        // SAFETY: `handles` is readable for `num_handles` `ZxHandleDisposition` entries.
        let slice = unsafe { core::slice::from_raw_parts(handles, num_handles as usize) };
        slice
            .iter()
            .map(|d| CapturedDisp {
                operation: d.operation,
                handle: d.handle,
                object_type: d.type_,
                rights: d.rights,
            })
            .collect()
    };
    WRITTEN_MSGS
        .with(|w| w.borrow_mut().push(CapturedWrite { channel: chan, bytes: msg, handles: hs }));
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_read_etc(
    _chan: u32,
    options: u32,
    bytes: *mut u8,
    handles: *mut vx_types::ZxHandleInfo,
    num_bytes: u32,
    num_handles: u32,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
) -> i32 {
    MOCK_READ_QUEUE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some((ref msg, ref hs)) = *slot else {
            return vx_types::ZX_ERR_SHOULD_WAIT;
        };
        // SAFETY: Out-pointers provided by `Channel::read_etc_uninit` are valid when non-null.
        unsafe {
            if !actual_bytes.is_null() {
                *actual_bytes = msg.len() as u32;
            }
            if !actual_handles.is_null() {
                *actual_handles = hs.len() as u32;
            }
        }
        if msg.len() > num_bytes as usize || hs.len() > num_handles as usize {
            if (options & vx_zx::ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                if let Some((_, dropped_hs)) = slot.take() {
                    for hi in dropped_hs {
                        let _ = zx_handle_close(hi.handle);
                    }
                }
            }
            return vx_types::ZX_ERR_BUFFER_TOO_SMALL;
        }
        let (msg, hs) = slot.take().expect("queued message");
        // SAFETY: `bytes` and `handles` have capacity `>= msg.len()` and `>= hs.len()`.
        unsafe {
            if !msg.is_empty() && !bytes.is_null() {
                core::ptr::copy_nonoverlapping(msg.as_ptr(), bytes, msg.len());
            }
            if !hs.is_empty() && !handles.is_null() {
                core::ptr::copy_nonoverlapping(hs.as_ptr(), handles, hs.len());
            }
        }
        0
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_call(
    _h: u32,
    _o: u32,
    _d: i64,
    _a: *const vx_types::ZxChannelCallArgs,
    _ab: *mut u32,
    _ah: *mut u32,
) -> i32 {
    vx_types::ZX_ERR_TIMED_OUT
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_one(_h: u32, _s: u32, _d: i64, _obs: *mut u32) -> i32 {
    vx_types::ZX_ERR_TIMED_OUT
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_object_wait_async(_h: u32, _p: u32, _k: u64, _s: u32, _o: u32) -> i32 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_port_wait(_p: u32, _d: i64, _pkt: *mut vx_types::ZxPortPacket) -> i32 {
    vx_types::ZX_ERR_TIMED_OUT
}

fn aligned_msg<'a, const CAP: usize>(buf: &'a mut AlignedBuf<CAP>, raw: &[u8]) -> &'a [u8] {
    let slice = buf.as_zeroed_mut();
    slice[..raw.len()].copy_from_slice(raw);
    &slice[..raw.len()]
}

fn mock_chan_ref(raw: u32) -> HandleRef<'static> {
    // SAFETY: Mock raw handle value is never closed by `Unowned`/`HandleRef`.
    unsafe { HandleRef::from_raw_handle(raw) }
}

fn unwrap_status<T>(r: Result<T, Status>) -> T {
    match r {
        Ok(v) => v,
        Err(st) => panic!("unexpected status: {}", st.into_raw()),
    }
}

const PACKET_ACTION_CLOSE: u32 = 0;
const PACKET_ACTION_REARM: u32 = 1;

#[test]
fn request_field_extraction_and_handle_rights_attenuation() {
    reset_mock_state();

    // Literal 56-byte `ClosedSvc.NotifyPadded(tag: u8, count: u32, label: string:32, token: Event<BASIC>)`
    // request:
    // - [0..16]: txid = 0, at_rest = [0x02, 0x00], dynamic = 0x00, magic = 0x01,
    //            ordinal = 0x1010_0000_0000_0001 LE
    // - [16..20]: tag = 0x5a + 3 zero inter-field padding bytes
    // - [20..24]: count = 0x1234_5678 LE
    // - [24..40]: label = "curry" (len = 5u64 LE, FIDL_ALLOC_PRESENT)
    // - [40..48]: token = FIDL_HANDLE_PRESENT + 4 zero tail-padding bytes
    // - [48..56]: OOL UTF-8 "curry" + 3 zero padding bytes
    const NOTIFY_PADDED_WIRE: [u8; 56] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0x5a, 0x00, 0x00, 0x00, //
        0x78, 0x56, 0x34, 0x12, //
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
        b'c', b'u', b'r', b'r', b'y', 0x00, 0x00, 0x00, //
    ];

    let mut abuf: AlignedBuf<64> = AlignedBuf::uninit();
    let msg = aligned_msg(&mut abuf, &NOTIFY_PADDED_WIRE);
    // Incoming handle carries `Rights::EVENT_DEFAULT` (`BASIC | SIGNAL`), which is broader than
    // the schema's `Rights::BASIC` (`0x0000_c003`) and must be attenuated via `zx_handle_replace`.
    let mut handles = [HandleInfo::new(
        // SAFETY: Synthetic test handle ID owned by this `HandleInfo` slot.
        unsafe { NullableHandle::from_raw(0x1111) },
        ObjectType::EVENT,
        Rights::EVENT_DEFAULT,
    )];
    let req = decode_closed_svc_request(mock_chan_ref(0x900), msg, &mut handles)
        .expect("decode_closed_svc_request should accept valid padded NotifyPadded wire bytes");
    match req {
        ClosedSvcRequest::NotifyPadded { txid, tag, count, label, token } => {
            assert_eq!(txid, 0);
            assert_eq!(tag, 0x5a);
            assert_eq!(count, 0x1234_5678);
            assert_eq!(label, "curry");
            assert_eq!(
                REPLACED_HANDLES.with(|r| r.borrow().clone()),
                vec![(0x1111, vx_types::ZX_RIGHTS_BASIC)]
            );
            assert_eq!(token.raw_handle(), 0x1000_1111);
            drop(token);
        }
        _ => panic!("expected ClosedSvcRequest::NotifyPadded"),
    }
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x1000_1111]);

    // Non-zero inter-field padding byte (offset 17) must be rejected.
    reset_mock_state();
    let mut bad_pad_wire = NOTIFY_PADDED_WIRE;
    bad_pad_wire[17] = 0x01;
    let bad_pad_msg = aligned_msg(&mut abuf, &bad_pad_wire);
    let mut bad_pad_handles = [HandleInfo::new(
        // SAFETY: Synthetic test handle ID.
        unsafe { NullableHandle::from_raw(0x1112) },
        ObjectType::EVENT,
        Rights::EVENT_DEFAULT,
    )];
    assert!(
        decode_closed_svc_request(mock_chan_ref(0x900), bad_pad_msg, &mut bad_pad_handles)
            .is_none()
    );

    // Insufficient incoming rights (`Rights::TRANSFER` missing `DUPLICATE | WAIT | INSPECT`)
    // must be rejected.
    reset_mock_state();
    let msg = aligned_msg(&mut abuf, &NOTIFY_PADDED_WIRE);
    let mut low_rights_handles = [HandleInfo::new(
        // SAFETY: Synthetic test handle ID.
        unsafe { NullableHandle::from_raw(0x1113) },
        ObjectType::EVENT,
        Rights::TRANSFER,
    )];
    assert!(
        decode_closed_svc_request(mock_chan_ref(0x900), msg, &mut low_rights_handles).is_none()
    );
    assert!(REPLACED_HANDLES.with(|r| r.borrow().is_empty()));

    // Verify `OpenSvc::FlexFire(val: u32, opt_tok: Event<BASIC>?)` with present attenuated handle.
    reset_mock_state();
    const OPEN_FLEX_FIRE_WIRE: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x30, //
        0xef, 0xbe, 0xad, 0xde, 0xff, 0xff, 0xff, 0xff, //
    ];
    let open_msg = aligned_msg(&mut abuf, &OPEN_FLEX_FIRE_WIRE);
    let mut open_handles = [HandleInfo::new(
        // SAFETY: Synthetic test handle ID.
        unsafe { NullableHandle::from_raw(0x1114) },
        ObjectType::EVENT,
        Rights::EVENT_DEFAULT,
    )];
    match decode_open_svc_request(mock_chan_ref(0x900), open_msg, &mut open_handles)
        .expect("decode FlexFire")
    {
        OpenSvcRequest::FlexFire { txid, val, opt_tok } => {
            assert_eq!(txid, 0);
            assert_eq!(val, 0xdead_beef);
            let tok = opt_tok.expect("expected Some(Event)");
            assert_eq!(tok.raw_handle(), 0x1000_1114);
            assert_eq!(
                REPLACED_HANDLES.with(|r| r.borrow().clone()),
                vec![(0x1114, vx_types::ZX_RIGHTS_BASIC)]
            );
        }
        _ => panic!("expected OpenSvcRequest::FlexFire"),
    }

    // Verify `AjarSvc::FlexPoke(val: u32)` against literal 24-byte wire request.
    const AJAR_FLEX_POKE_WIRE: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x20, //
        0x44, 0x33, 0x22, 0x11, 0x00, 0x00, 0x00, 0x00, //
    ];
    let ajar_msg = aligned_msg(&mut abuf, &AJAR_FLEX_POKE_WIRE);
    let mut empty_handles: [HandleInfo; 0] = [];
    match decode_ajar_svc_request(mock_chan_ref(0x900), ajar_msg, &mut empty_handles)
        .expect("decode FlexPoke")
    {
        AjarSvcRequest::FlexPoke { txid, val } => {
            assert_eq!(txid, 0);
            assert_eq!(val, 0x1122_3344);
        }
        _ => panic!("expected AjarSvcRequest::FlexPoke"),
    }
}

#[test]
fn responder_and_event_sender_literal_wire_encoding() {
    reset_mock_state();
    let mut abuf: AlignedBuf<64> = AlignedBuf::uninit();

    // 1. Decode `ClosedSvc.FetchPair(key = 0xaabb_ccdd)` (`txid = 0x19`) and verify `responder.send`.
    const FETCH_PAIR_REQ_WIRE: [u8; 24] = [
        0x19, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0xdd, 0xcc, 0xbb, 0xaa, 0x00, 0x00, 0x00, 0x00, //
    ];
    let req_msg = aligned_msg(&mut abuf, &FETCH_PAIR_REQ_WIRE);
    let mut no_handles: [HandleInfo; 0] = [];
    match decode_closed_svc_request(mock_chan_ref(0x901), req_msg, &mut no_handles)
        .expect("decode FetchPair")
    {
        ClosedSvcRequest::FetchPair { txid, key, responder } => {
            assert_eq!(txid, 0x19);
            assert_eq!(key, 0xaabb_ccdd);
            assert_eq!(responder.txid(), 0x19);
            unwrap_status(responder.send(0x4321, "ok!"));
        }
        _ => panic!("expected ClosedSvcRequest::FetchPair"),
    }

    const EXPECTED_FETCH_PAIR_REPLY: [u8; 48] = [
        0x19, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0x21, 0x43, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        b'o', b'k', b'!', 0x00, 0x00, 0x00, 0x00, 0x00, //
    ];
    let writes = WRITTEN_MSGS.with(|w| w.borrow().clone());
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].channel, 0x901);
    assert_eq!(writes[0].bytes.as_slice(), &EXPECTED_FETCH_PAIR_REPLY);
    assert!(writes[0].handles.is_empty());

    // 2. Decode `ClosedSvc.ApplyConfig(mode = 0x0007)` (`txid = 0x2a`) and verify `send_ok` & `send_err`.
    reset_mock_state();
    const APPLY_CFG_REQ_WIRE: [u8; 24] = [
        0x2a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    ];
    let apply_msg = aligned_msg(&mut abuf, &APPLY_CFG_REQ_WIRE);
    match decode_closed_svc_request(mock_chan_ref(0x901), apply_msg, &mut no_handles)
        .expect("decode ApplyConfig")
    {
        ClosedSvcRequest::ApplyConfig { txid, mode, responder } => {
            assert_eq!(txid, 0x2a);
            assert_eq!(mode, 7);
            unwrap_status(responder.send_ok(0x0102_0304_0506_0708, 0x7f));
            unwrap_status(responder.send_err(0xdead_beef));
            // Send `OnReady(0x00c0_ffee, "ready")` through `responder.control_handle()`.
            unwrap_status(responder.control_handle().send_on_ready(0x00c0_ffee, "ready"));
        }
        _ => panic!("expected ClosedSvcRequest::ApplyConfig"),
    }

    const EXPECTED_APPLY_OK_REPLY: [u8; 48] = [
        0x2a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 1 (Ok)
        0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // OOL envelope: 16B, 0 handles, flags=0
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, // applied = 0x0102_0304_0506_0708 LE
        0x7f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // tag = 0x7f + 7 zero pad bytes
    ];
    const EXPECTED_APPLY_ERR_REPLY: [u8; 32] = [
        0x2a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 2 (Err)
        0xef, 0xbe, 0xad, 0xde, 0x00, 0x00, 0x01,
        0x00, // inline 0xdead_beef, 0 handles, flags=1
    ];
    const EXPECTED_ON_READY_EVENT: [u8; 48] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 0, strict event
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x10, // CLOSED_SVC_ON_READY_ORDINAL
        0xee, 0xff, 0xc0, 0x00, 0x00, 0x00, 0x00,
        0x00, // code = 0x00c0_ffee + 4 zero pad bytes
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // message.len = 5
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        b'r', b'e', b'a', b'd', b'y', 0x00, 0x00, 0x00, // "ready" + 3 zero pad bytes
    ];

    let writes = WRITTEN_MSGS.with(|w| w.borrow().clone());
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[0].bytes.as_slice(), &EXPECTED_APPLY_OK_REPLY);
    assert_eq!(writes[1].bytes.as_slice(), &EXPECTED_APPLY_ERR_REPLY);
    assert_eq!(writes[2].bytes.as_slice(), &EXPECTED_ON_READY_EVENT);

    // 3. Direct `ClosedSvcEventSender`, flexible `AjarSvcEventSender::send_on_notice`, and
    //    flexible `OpenSvcFlexEchoResponder` (`dynamic_flags = 0x80`).
    reset_mock_state();
    let closed_ev: ClosedSvcEventSender<'_> =
        <ClosedSvcMarker as FidlProtocol>::control_handle(mock_chan_ref(0x901));
    unwrap_status(closed_ev.send_on_ready(0x00c0_ffee, "ready"));

    let ajar_ev: AjarSvcEventSender<'_> =
        <AjarSvcMarker as FidlProtocol>::control_handle(mock_chan_ref(0x901));
    let out_evt = Event::from(
        // SAFETY: Synthetic test handle ID consumed by `zx_channel_write_etc`.
        unsafe { NullableHandle::from_raw(0x4455) },
    );
    unwrap_status(ajar_ev.send_on_notice(0x7788_99aa, out_evt));

    let flex_resp = OpenSvcFlexEchoResponder::new(mock_chan_ref(0x901), 0x33);
    unwrap_status(flex_resp.send_ok(0x9988_7766));
    unwrap_status(flex_resp.send_err(Status::ACCESS_DENIED));

    const EXPECTED_ON_NOTICE_EVENT: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, // txid = 0, flexible (0x80)
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x20, // AJAR_SVC_ON_NOTICE_ORDINAL
        0xaa, 0x99, 0x88, 0x77, 0xff, 0xff, 0xff,
        0xff, // val = 0x7788_99aa, evt = FIDL_HANDLE_PRESENT
    ];
    const EXPECTED_FLEX_ECHO_OK: [u8; 32] = [
        0x33, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, // txid = 0x33, flexible (0x80)
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x30, // OPEN_SVC_FLEX_ECHO_ORDINAL
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 1
        0x66, 0x77, 0x88, 0x99, 0x00, 0x00, 0x01, 0x00, // inline 0x9988_7766, flags = 1
    ];
    const EXPECTED_FLEX_ECHO_ERR: [u8; 32] = [
        0x33, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, // txid = 0x33, flexible (0x80)
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x30, 0x30, // OPEN_SVC_FLEX_ECHO_ORDINAL
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 2
        0xe2, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, // ZX_ERR_ACCESS_DENIED (-30i32) LE
    ];

    let writes = WRITTEN_MSGS.with(|w| w.borrow().clone());
    assert_eq!(writes.len(), 4);
    assert_eq!(writes[0].bytes.as_slice(), &EXPECTED_ON_READY_EVENT);
    assert_eq!(writes[1].bytes.as_slice(), &EXPECTED_ON_NOTICE_EVENT);
    assert_eq!(writes[1].handles.len(), 1);
    assert_eq!(writes[1].handles[0].operation, vx_types::ZX_HANDLE_OP_MOVE);
    assert_eq!(writes[1].handles[0].handle, 0x4455);
    assert_eq!(writes[1].handles[0].object_type, vx_types::ZX_OBJ_TYPE_EVENT);
    assert_eq!(writes[1].handles[0].rights, vx_types::ZX_RIGHTS_BASIC);
    assert_eq!(writes[2].bytes.as_slice(), &EXPECTED_FLEX_ECHO_OK);
    assert_eq!(writes[3].bytes.as_slice(), &EXPECTED_FLEX_ECHO_ERR);
}

#[test]
fn rfc0138_open_ajar_closed_unknown_method_handling() {
    assert!(<ClosedSvcMarker as FidlProtocol>::OPENNESS == ProtocolOpenness::Closed);
    assert!(<AjarSvcMarker as FidlProtocol>::OPENNESS == ProtocolOpenness::Ajar);
    assert!(<OpenSvcMarker as FidlProtocol>::OPENNESS == ProtocolOpenness::Open);

    let mut abuf: AlignedBuf<64> = AlignedBuf::uninit();

    // Unknown flexible two-way request:
    // txid = 0x42, at_rest = [0x02, 0x00], dynamic_flags = 0x80, magic = 0x01,
    // unknown ordinal = 0x7123_4567_89ab_cdef, body = 8 bytes (carrying 1 incoming handle).
    const UNKNOWN_FLEX_TWOWAY_REQ: [u8; 24] = [
        0x42, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x71, //
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
    ];
    // Unknown flexible one-way request (`txid = 0`, `dynamic_flags = 0x80`).
    const UNKNOWN_FLEX_ONEWAY_REQ: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x71, //
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
    ];
    // Unknown strict one-way & two-way requests (`dynamic_flags = 0x00`).
    const UNKNOWN_STRICT_ONEWAY_REQ: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x71, //
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
    ];
    const UNKNOWN_STRICT_TWOWAY_REQ: [u8; 24] = [
        0x42, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x71, //
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
    ];

    // Exact 32-byte RFC-0138 FrameworkErr::UnknownMethod (-2i32) reply expected from `OpenSvc`.
    const EXPECTED_UNKNOWN_METHOD_REPLY: [u8; 32] = [
        0x42, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80,
        0x01, // txid = 0x42, at_rest=[2,0], dyn=0x80, magic=1
        0xef, 0xcd, 0xab, 0x89, 0x67, 0x45, 0x23, 0x71, // ordinal = 0x7123_4567_89ab_cdef
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 3 (transport_err)
        0xfe, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01,
        0x00, // inline -2i32 LE, num_handles=0, flags=1
    ];

    let mk_raw_hi = |h: u32| vx_types::ZxHandleInfo {
        handle: h,
        ty: vx_types::ZX_OBJ_TYPE_EVENT,
        rights: vx_types::ZX_RIGHT_SAME_RIGHTS,
        unused: 0,
    };

    // 1. Unknown flexible two-way call on `OpenSvc`:
    //    - `decode_open_svc_request` returns `None` (delegating to `FidlProtocol::OPENNESS_TABLE`);
    //    - `dispatch_channel_msg::<OpenSvcMarker, ...>` closes the incoming handle via
    //      `zx_handle_close`, writes the exact 32-byte `FrameworkErr::UnknownMethod` reply, and
    //      returns `PacketAction::Rearm`.
    reset_mock_state();
    {
        let unk_msg = aligned_msg(&mut abuf, &UNKNOWN_FLEX_TWOWAY_REQ);
        let mut hs = [HandleInfo::new(
            // SAFETY: Synthetic test handle ID; closed when `hs` drops.
            unsafe { NullableHandle::from_raw(0x2200) },
            ObjectType::EVENT,
            Rights::SAME_RIGHTS,
        )];
        assert!(decode_open_svc_request(mock_chan_ref(0x902), unk_msg, &mut hs).is_none());
    }
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2200]);

    reset_mock_state();
    MOCK_READ_QUEUE.with(|q| {
        *q.borrow_mut() = Some((UNKNOWN_FLEX_TWOWAY_REQ.to_vec(), vec![mk_raw_hi(0x2201)]));
    });
    let mut handler_called = false;
    let action = vx_fidl::server::dispatch_channel_msg::<OpenSvcMarker, (), _>(
        mock_chan_ref(0x902),
        Signals::CHANNEL_READABLE,
        &mut (),
        &mut |_, _, _| {
            handler_called = true;
            Ok(())
        },
    ) as u32;
    assert!(!handler_called);
    assert_eq!(action, PACKET_ACTION_REARM);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2201]);
    let writes = WRITTEN_MSGS.with(|w| w.borrow().clone());
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].bytes.as_slice(), &EXPECTED_UNKNOWN_METHOD_REPLY);
    assert!(writes[0].handles.is_empty());

    // 2. Unknown flexible one-way call (`txid = 0`, `dynamic_flags = 0x80`) with incoming handle
    //    on `OpenSvc` and `AjarSvc`: closes incoming handles, returns `Rearm`, writes 0 bytes!
    reset_mock_state();
    MOCK_READ_QUEUE.with(|q| {
        *q.borrow_mut() = Some((UNKNOWN_FLEX_ONEWAY_REQ.to_vec(), vec![mk_raw_hi(0x2202)]));
    });
    let action = vx_fidl::server::dispatch_channel_msg::<OpenSvcMarker, (), _>(
        mock_chan_ref(0x902),
        Signals::CHANNEL_READABLE,
        &mut (),
        &mut |_, _, _| panic!("handler must not run for unknown ordinal"),
    ) as u32;
    assert_eq!(action, PACKET_ACTION_REARM);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2202]);
    assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));

    reset_mock_state();
    MOCK_READ_QUEUE.with(|q| {
        *q.borrow_mut() = Some((UNKNOWN_FLEX_ONEWAY_REQ.to_vec(), vec![mk_raw_hi(0x2203)]));
    });
    let action = vx_fidl::server::dispatch_channel_msg::<AjarSvcMarker, (), _>(
        mock_chan_ref(0x902),
        Signals::CHANNEL_READABLE,
        &mut (),
        &mut |_, _, _| panic!("handler must not run for unknown ordinal"),
    ) as u32;
    assert_eq!(action, PACKET_ACTION_REARM);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2203]);
    assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));

    // 3. Unknown flexible two-way call on `AjarSvc`, unknown strict calls (`dynamic_flags = 0x00`)
    //    on `OpenSvc`/`AjarSvc`, and any unknown ordinal on `ClosedSvc`:
    //    - `decode_*_request` returns `None`,
    //    - `dispatch_channel_msg` closes incoming handles, returns `Close`, and writes 0 bytes!
    reset_mock_state();
    {
        let unk_msg = aligned_msg(&mut abuf, &UNKNOWN_FLEX_TWOWAY_REQ);
        let mut empty_hs: [HandleInfo; 0] = [];
        assert!(decode_ajar_svc_request(mock_chan_ref(0x902), unk_msg, &mut empty_hs).is_none());
        assert!(decode_closed_svc_request(mock_chan_ref(0x902), unk_msg, &mut empty_hs).is_none());
    }

    // Unknown flexible two-way on `AjarSvc` -> closes handle 0x2204, Close, 0 reply bytes.
    reset_mock_state();
    MOCK_READ_QUEUE.with(|q| {
        *q.borrow_mut() = Some((UNKNOWN_FLEX_TWOWAY_REQ.to_vec(), vec![mk_raw_hi(0x2204)]));
    });
    let action = vx_fidl::server::dispatch_channel_msg::<AjarSvcMarker, (), _>(
        mock_chan_ref(0x902),
        Signals::CHANNEL_READABLE,
        &mut (),
        &mut |_, _, _| panic!("handler must not run"),
    ) as u32;
    assert_eq!(action, PACKET_ACTION_CLOSE);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2204]);
    assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));

    // Unknown strict one-way & two-way on `OpenSvc` -> closes handles, Close, 0 reply bytes.
    for (req_bytes, h_id) in
        [(&UNKNOWN_STRICT_ONEWAY_REQ, 0x2205), (&UNKNOWN_STRICT_TWOWAY_REQ, 0x2206)]
    {
        reset_mock_state();
        MOCK_READ_QUEUE.with(|q| {
            *q.borrow_mut() = Some((req_bytes.to_vec(), vec![mk_raw_hi(h_id)]));
        });
        let action = vx_fidl::server::dispatch_channel_msg::<OpenSvcMarker, (), _>(
            mock_chan_ref(0x902),
            Signals::CHANNEL_READABLE,
            &mut (),
            &mut |_, _, _| panic!("handler must not run"),
        ) as u32;
        assert_eq!(action, PACKET_ACTION_CLOSE);
        assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![h_id]);
        assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));
    }

    // Unknown strict one-way on `AjarSvc` -> closes handle 0x2207, Close, 0 reply bytes.
    reset_mock_state();
    MOCK_READ_QUEUE.with(|q| {
        *q.borrow_mut() = Some((UNKNOWN_STRICT_ONEWAY_REQ.to_vec(), vec![mk_raw_hi(0x2207)]));
    });
    let action = vx_fidl::server::dispatch_channel_msg::<AjarSvcMarker, (), _>(
        mock_chan_ref(0x902),
        Signals::CHANNEL_READABLE,
        &mut (),
        &mut |_, _, _| panic!("handler must not run"),
    ) as u32;
    assert_eq!(action, PACKET_ACTION_CLOSE);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x2207]);
    assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));

    // Unknown flexible one-way & flexible two-way on `ClosedSvc` -> closes handles, Close, 0 reply bytes.
    for (req_bytes, h_id) in
        [(&UNKNOWN_FLEX_ONEWAY_REQ, 0x2208), (&UNKNOWN_FLEX_TWOWAY_REQ, 0x2209)]
    {
        reset_mock_state();
        MOCK_READ_QUEUE.with(|q| {
            *q.borrow_mut() = Some((req_bytes.to_vec(), vec![mk_raw_hi(h_id)]));
        });
        let action = vx_fidl::server::dispatch_channel_msg::<ClosedSvcMarker, (), _>(
            mock_chan_ref(0x902),
            Signals::CHANNEL_READABLE,
            &mut (),
            &mut |_, _, _| panic!("handler must not run"),
        ) as u32;
        assert_eq!(action, PACKET_ACTION_CLOSE);
        assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![h_id]);
        assert!(WRITTEN_MSGS.with(|w| w.borrow().is_empty()));
    }
}
