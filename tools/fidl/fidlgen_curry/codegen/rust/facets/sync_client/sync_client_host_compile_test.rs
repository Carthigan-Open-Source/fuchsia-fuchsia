// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host compilation and literal FIDL v2 wire-byte test for the `SyncClient` codegen facet
//! (`Types` + `CodingTable` + `SyncClient` compiled as `#![no_std]` `#![forbid(unsafe_code)]`
//! `#![deny(warnings)]` in `fidl_sync_client_fixture`):
//! 1. Outgoing one-way (`zx_channel_write_etc`) and two-way (`zx_channel_call`) request bytes
//!    and handle dispositions match literal expected FIDL v2 bytes (including multi-field padded
//!    struct `PaddedRecord`, sparse table `CfgTable`, and union `CfgUnion`).
//! 2. Response decoding from literal wire bytes in `zx_channel_call` verifies every field of
//!    multi-field structs (`PaddedRecord` + `Option<PaddedRecord>`), validated table & union
//!    wire replies, `Result::Ok` vs `Result::Err` vs `TransportErr::UnknownMethod` (`-2i32` ->
//!    `Status::NOT_SUPPORTED`), and `zx_handle_replace` rights attenuation (`ZX_RIGHTS_BASIC`).
//! 3. Malformed response bytes carrying handles trigger `SyncRespCursorGuard` /
//!    `close_handle_infos` so every returned handle is closed via `zx_handle_close` with zero
//!    handle leaks.

#![deny(warnings)]

use core::cell::RefCell;
use std::collections::HashMap;

use fidl_sync_client_fixture::{
    CfgTable, CfgUnion, ItemError, PaddedRecord, SYNC_SVC_FETCH_TWO_HANDLES_ORDINAL,
    SyncSvcFlexCheckStatusResult, SyncSvcFlexOpenResourceResult, SyncSvcMarker,
    SyncSvcSynchronousProxy, validate_reply_handles, validate_sync_svc_on_ready_event_response,
};
use vx_fidl::AlignedBuf;
use vx_fidl::endpoints::{DiscoverableProtocolMarker, ProtocolMarker, SynchronousProxy};
use vx_fidl_codec::view::DecodeCursor;
use vx_zx::{Channel, Event, HandleInfo, NullableHandle, ObjectType, Rights, Status};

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

#[derive(Clone, Debug, PartialEq, Eq)]
struct CapturedCall {
    channel: u32,
    wr_bytes: Vec<u8>,
    wr_handles: Vec<u32>,
}

std::thread_local! {
    static CLOSED_HANDLES: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
    static REPLACED_HANDLES: RefCell<Vec<(u32, u32)>> = const { RefCell::new(Vec::new()) };
    static MOCK_HANDLE_RIGHTS: RefCell<HashMap<u32, u32>> = RefCell::new(HashMap::new());
    static WRITTEN_MSGS: RefCell<Vec<CapturedWrite>> = const { RefCell::new(Vec::new()) };
    static CAPTURED_CALLS: RefCell<Vec<CapturedCall>> = const { RefCell::new(Vec::new()) };
    static MOCK_CALL_REPLY: RefCell<Option<(Vec<u8>, Vec<u32>)>> = const { RefCell::new(None) };
}

fn reset_mock_state() {
    CLOSED_HANDLES.with(|c| c.borrow_mut().clear());
    REPLACED_HANDLES.with(|r| r.borrow_mut().clear());
    MOCK_HANDLE_RIGHTS.with(|m| m.borrow_mut().clear());
    WRITTEN_MSGS.with(|w| w.borrow_mut().clear());
    CAPTURED_CALLS.with(|c| c.borrow_mut().clear());
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = None);
}

fn set_mock_handle_rights(h: u32, rights: u32) {
    MOCK_HANDLE_RIGHTS.with(|m| {
        m.borrow_mut().insert(h, rights);
    });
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
    if rights != vx_types::ZX_RIGHT_SAME_RIGHTS {
        let actual_rights =
            MOCK_HANDLE_RIGHTS.with(|m| m.borrow().get(&h).copied().unwrap_or(u32::MAX));
        if (actual_rights & rights) != rights {
            // Zircon `zx_handle_replace` always consumes/closes the source handle even on error.
            let _ = zx_handle_close(h);
            return vx_types::ZX_ERR_INVALID_ARGS;
        }
    }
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
pub extern "C" fn zx_channel_call(
    chan: u32,
    _options: u32,
    _deadline: i64,
    args_ptr: *const vx_types::ZxChannelCallArgs,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
) -> i32 {
    if args_ptr.is_null() {
        return vx_types::ZX_ERR_INVALID_ARGS;
    }
    // SAFETY: `Channel::call` passes a valid non-null `ZxChannelCallArgs` reference.
    let args = unsafe { &*args_ptr };
    let wr_bytes = if args.wr_num_bytes == 0 || args.wr_bytes.is_null() {
        Vec::new()
    } else {
        // SAFETY: `wr_bytes` is readable for `wr_num_bytes` bytes.
        unsafe { core::slice::from_raw_parts(args.wr_bytes, args.wr_num_bytes as usize).to_vec() }
    };
    let wr_handles = if args.wr_num_handles == 0 || args.wr_handles.is_null() {
        Vec::new()
    } else {
        // SAFETY: `wr_handles` is readable for `wr_num_handles` handle words.
        unsafe {
            core::slice::from_raw_parts(args.wr_handles, args.wr_num_handles as usize).to_vec()
        }
    };
    CAPTURED_CALLS.with(|c| {
        c.borrow_mut().push(CapturedCall { channel: chan, wr_bytes, wr_handles });
    });

    MOCK_CALL_REPLY.with(|cell| {
        let Some((rd_msg, rd_hs)) = cell.borrow_mut().take() else {
            return vx_types::ZX_ERR_TIMED_OUT;
        };
        if rd_msg.len() > args.rd_num_bytes as usize || rd_hs.len() > args.rd_num_handles as usize {
            for h in rd_hs {
                let _ = zx_handle_close(h);
            }
            return vx_types::ZX_ERR_BUFFER_TOO_SMALL;
        }
        // SAFETY: Caller buffers and out-pointers have capacity verified above.
        unsafe {
            if !rd_msg.is_empty() && !args.rd_bytes.is_null() {
                core::ptr::copy_nonoverlapping(rd_msg.as_ptr(), args.rd_bytes, rd_msg.len());
            }
            if !rd_hs.is_empty() && !args.rd_handles.is_null() {
                core::ptr::copy_nonoverlapping(rd_hs.as_ptr(), args.rd_handles, rd_hs.len());
            }
            if !actual_bytes.is_null() {
                *actual_bytes = rd_msg.len() as u32;
            }
            if !actual_handles.is_null() {
                *actual_handles = rd_hs.len() as u32;
            }
        }
        0
    })
}

fn unwrap_status<T>(r: Result<T, Status>) -> T {
    match r {
        Ok(v) => v,
        Err(st) => panic!("unexpected status: {}", st.into_raw()),
    }
}

fn mock_proxy(raw_chan: u32) -> SyncSvcSynchronousProxy {
    // SAFETY: Synthetic test channel handle ID.
    let chan = Channel::from(unsafe { NullableHandle::from_raw(raw_chan) });
    <SyncSvcSynchronousProxy as SynchronousProxy>::from_channel(chan)
}

#[test]
fn outgoing_oneway_and_twoway_requests_match_literal_wire_bytes() {
    assert_eq!(
        <SyncSvcMarker as DiscoverableProtocolMarker>::PROTOCOL_NAME,
        "test.sync.host.SyncSvc"
    );
    assert_eq!(<SyncSvcMarker as ProtocolMarker>::DEBUG_NAME, "test.sync.host.SyncSvc");

    reset_mock_state();
    let proxy = mock_proxy(0xa001);

    // 1. Multi-field padded one-way `NotifyMulti(tag: u8, count: u32, label: &str, evt: Event<BASIC>)`
    //    via `zx_channel_write_etc`.
    // SAFETY: Synthetic handle ID consumed by `zx_channel_write_etc`.
    let evt = Event::from(unsafe { NullableHandle::from_raw(0x3101) });
    unwrap_status(proxy.notify_multi(0x5a, 0x1234_5678, "sync!", evt));

    const EXPECTED_NOTIFY_MULTI_REQ: [u8; 56] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 0, strict
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_NOTIFY_MULTI_ORDINAL
        0x5a, 0x00, 0x00, 0x00, // tag = 0x5a + 3 zero pad bytes
        0x78, 0x56, 0x34, 0x12, // count = 0x1234_5678 LE
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // label.len = 5
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00,
        0x00, // FIDL_HANDLE_PRESENT + 4 zero pad bytes
        b's', b'y', b'n', b'c', b'!', 0x00, 0x00, 0x00, // "sync!" + 3 zero pad bytes
    ];

    let writes = WRITTEN_MSGS.with(|w| w.borrow().clone());
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].channel, 0xa001);
    assert_eq!(writes[0].bytes.as_slice(), &EXPECTED_NOTIFY_MULTI_REQ);
    assert_eq!(writes[0].handles.len(), 1);
    assert_eq!(writes[0].handles[0].operation, vx_types::ZX_HANDLE_OP_MOVE);
    assert_eq!(writes[0].handles[0].handle, 0x3101);
    assert_eq!(writes[0].handles[0].object_type, vx_types::ZX_OBJ_TYPE_EVENT);
    assert_eq!(writes[0].handles[0].rights, vx_types::ZX_RIGHTS_BASIC);

    // 2. Multi-field compound two-way `SendCompound(PaddedRecord, &CfgTable, CfgUnion) -> u32`
    //    via `zx_channel_call`.
    reset_mock_state();
    const SEND_COMPOUND_REPLY: [u8; 24] = [
        0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 1, strict
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_SEND_COMPOUND_ORDINAL
        0xbe, 0xba, 0xfe, 0xca, 0x00, 0x00, 0x00,
        0x00, // ack = 0xcafe_babe + 4 zero pad bytes
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((SEND_COMPOUND_REPLY.to_vec(), Vec::new())));

    let rec = PaddedRecord { tag: 0x33, count: 0x1122_3344, code: 0x5566, label: "rec" };
    let tbl = CfgTable { retries: Some(7), tag_str: Some("tb") };
    let choice = CfgUnion::Count64(0x0102_0304_0506_0708);
    let mut req_buf: AlignedBuf<256> = AlignedBuf::uninit();
    let ack = unwrap_status(proxy.send_compound(rec, &tbl, choice, req_buf.as_zeroed_mut()));
    assert_eq!(ack, 0xcafe_babe);

    const EXPECTED_SEND_COMPOUND_REQ: [u8; 144] = [
        // [0..16]: header (txid = 0 stamped by kernel on zx_channel_call, strict, ordinal)
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        // [16..48]: rec: PaddedRecord { tag: 0x33, count: 0x1122_3344, code: 0x5566, label: "rec" }
        0x33, 0x00, 0x00, 0x00, //
        0x44, 0x33, 0x22, 0x11, //
        0x66, 0x55, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        // [48..64]: tbl: CfgTable header (max_ordinal = 3, FIDL_ALLOC_PRESENT)
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        // [64..80]: choice: CfgUnion::Count64 (ordinal = 2, OOL 8B envelope)
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        // [80..88]: rec.label OOL "rec"
        b'r', b'e', b'c', 0x00, 0x00, 0x00, 0x00, 0x00, //
        // [88..112]: tbl envelopes 1..=3
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // ord 1: inline 7u32
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 2: absent zero envelope
        0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 3: OOL 24B string envelope
        // [112..136]: ord 3 string header ("tb", len=2) + OOL body
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        b't', b'b', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        // [136..144]: choice OOL u64 = 0x0102_0304_0506_0708 LE
        0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, //
    ];

    let calls = CAPTURED_CALLS.with(|c| c.borrow().clone());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].channel, 0xa001);
    assert_eq!(calls[0].wr_bytes.as_slice(), &EXPECTED_SEND_COMPOUND_REQ);
    assert!(calls[0].wr_handles.is_empty());

    // 3. Event wire validator emitted by `CodingTable` accepts literal `OnReadyEvent` (`txid = 0`)
    //    while `SyncSvcSynchronousProxy` cleanly omits event methods under `#![deny(warnings)]`.
    const ON_READY_EVENT_WIRE: [u8; 48] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, // txid = 0
        0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_ON_READY_EVENT_ORDINAL
        0x2a, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // code = 42 + 4 zero pad bytes
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // note.len = 2
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        b'e', b'v', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // "ev" + 6 zero pad bytes
    ];
    let mut ev_buf: AlignedBuf<64> = AlignedBuf::uninit();
    let ev_slice = ev_buf.as_zeroed_mut();
    ev_slice[..48].copy_from_slice(&ON_READY_EVENT_WIRE);
    assert_eq!(validate_sync_svc_on_ready_event_response(&ev_slice[..48], &[]), Some(0));
}

#[test]
fn literal_wire_response_decoding_structs_tables_unions_results_and_rights() {
    reset_mock_state();
    let proxy = mock_proxy(0xa002);

    // 1. Multi-field response `FetchBundle(query_id) -> (u8, u32, PaddedRecord, Option<PaddedRecord>, Event)`
    //    decoded directly from a literal 120-byte FIDL v2 buffer.
    const FETCH_BUNDLE_REPLY: [u8; 120] = [
        // [0..16]: header (txid = 3, strict, SYNC_SVC_FETCH_BUNDLE_ORDINAL)
        0x03, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        // [16..20]: lead_tag = 0xa7 + 3 zero pad bytes
        0xa7, 0x00, 0x00, 0x00, //
        // [20..24]: total = 0x1357_9bdf LE
        0xdf, 0x9b, 0x57, 0x13, //
        // [24..56]: inline rec: PaddedRecord { tag: 0x11, count: 0x2222_3333, code: 0x4455, label: "main" }
        0x11, 0x00, 0x00, 0x00, //
        0x33, 0x33, 0x22, 0x22, //
        0x55, 0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        // [56..64]: opt_rec = FIDL_ALLOC_PRESENT
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        // [64..72]: evt = FIDL_HANDLE_PRESENT + 4 zero tail-pad bytes
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, //
        // [72..80]: rec.label OOL "main"
        b'm', b'a', b'i', b'n', 0x00, 0x00, 0x00, 0x00, //
        // [80..112]: boxed opt_rec: PaddedRecord { tag: 0x66, count: 0x7777_8888, code: 0x99aa, label: "sub" }
        0x66, 0x00, 0x00, 0x00, //
        0x88, 0x88, 0x77, 0x77, //
        0xaa, 0x99, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, //
        // [112..120]: opt_rec.label OOL "sub"
        b's', b'u', b'b', 0x00, 0x00, 0x00, 0x00, 0x00, //
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FETCH_BUNDLE_REPLY.to_vec(), vec![0x6101])));

    let mut resp_buf: AlignedBuf<256> = AlignedBuf::uninit();
    let mut resp_handles = [HandleInfo::invalid(); 1];
    let (lead_tag, total, rec, opt_rec, evt) =
        unwrap_status(proxy.fetch_bundle(0x42, resp_buf.as_zeroed_mut(), &mut resp_handles));
    assert_eq!(lead_tag, 0xa7);
    assert_eq!(total, 0x1357_9bdf);
    assert_eq!(rec.tag, 0x11);
    assert_eq!(rec.count, 0x2222_3333);
    assert_eq!(rec.code, 0x4455);
    assert_eq!(rec.label, "main");
    let boxed = opt_rec.expect("expected Some(PaddedRecord)");
    assert_eq!(boxed.tag, 0x66);
    assert_eq!(boxed.count, 0x7777_8888);
    assert_eq!(boxed.code, 0x99aa);
    assert_eq!(boxed.label, "sub");
    assert_eq!(evt.raw_handle(), 0x1000_6101);
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x6101, vx_types::ZX_RIGHTS_BASIC)]
    );
    drop(evt);

    // Check outgoing `FetchBundle(0x42)` 24-byte request bytes too.
    const EXPECTED_FETCH_BUNDLE_REQ: [u8; 24] = [
        0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x42, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
    ];
    assert_eq!(
        CAPTURED_CALLS.with(|c| c.borrow()[0].wr_bytes.clone()).as_slice(),
        &EXPECTED_FETCH_BUNDLE_REQ
    );

    // 2. Table (`QueryTable`) & Union (`QueryUnion`) response validation from literal wire bytes
    //    (including skipping an unknown flexible OOL envelope at sparse ordinal 2!).
    const QUERY_TABLE_REPLY: [u8; 88] = [
        0x04, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // max_ordinal = 3
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // ord 1: retries = 9 (inline)
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 2: unknown OOL 8B envelope
        0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 3: tag_str OOL 24B envelope
        0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, 0xaa, // ord 2 unknown OOL payload
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // ord 3 string len = 3
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        b't', b'b', b'l', 0x00, 0x00, 0x00, 0x00, 0x00, // "tbl"
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((QUERY_TABLE_REPLY.to_vec(), Vec::new())));
    let enc_tbl = unwrap_status(proxy.query_table(resp_buf.as_zeroed_mut()));
    assert_eq!(enc_tbl.bytes, &QUERY_TABLE_REPLY);

    const QUERY_UNION_NOTE_REPLY: [u8; 56] = [
        0x05, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // CfgUnion::Note (ordinal 3)
        0x18, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // OOL 24B envelope
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // len = 3
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        b'u', b'n', b'i', 0x00, 0x00, 0x00, 0x00, 0x00, // "uni"
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((QUERY_UNION_NOTE_REPLY.to_vec(), Vec::new())));
    let enc_uni = unwrap_status(proxy.query_union(resp_buf.as_zeroed_mut()));
    assert_eq!(enc_uni.bytes, &QUERY_UNION_NOTE_REPLY);

    // 3. Flexible error-syntax `FlexOpenResource`: `Result::Ok`, `Result::Err`, and
    //    `TransportErr::UnknownMethod` (`ordinal = 3`, `-2i32` -> `Err(Status::NOT_SUPPORTED)`).
    const FLEX_OPEN_OK_REPLY: [u8; 88] = [
        0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, // txid = 7, flexible (0x80)
        0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_FLEX_OPEN_RESOURCE_ORDINAL
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 1 (Ok)
        0x38, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, // OOL 56B, 1 handle, flags = 0
        0x34, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // code = 0x1234 + 6 zero pad bytes
        0x7a, 0x00, 0x00, 0x00, // rec.tag = 0x7a + 3 zero pad bytes
        0x88, 0x77, 0x66, 0x55, // rec.count = 0x5566_7788 LE
        0xbc, 0x9a, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, // rec.code = 0x9abc + 6 zero pad bytes
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // rec.label.len = 2
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, // token = FIDL_HANDLE_PRESENT + 4 pad
        b'o', b'k', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // "ok"
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FLEX_OPEN_OK_REPLY.to_vec(), vec![0x6201])));
    let ok_res: SyncSvcFlexOpenResourceResult<'_> =
        unwrap_status(proxy.flex_open_resource(9, resp_buf.as_zeroed_mut(), &mut resp_handles));
    match ok_res {
        Ok((code, rec, tok)) => {
            assert_eq!(code, 0x1234);
            assert_eq!(rec.tag, 0x7a);
            assert_eq!(rec.count, 0x5566_7788);
            assert_eq!(rec.code, 0x9abc);
            assert_eq!(rec.label, "ok");
            assert_eq!(tok.raw_handle(), 0x1000_6201);
        }
        Err(_) => panic!("expected Ok((code, rec, tok))"),
    }

    const FLEX_OPEN_ERR_REPLY: [u8; 32] = [
        0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 2 (Err)
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, // ItemError::Denied (2u32) inline
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FLEX_OPEN_ERR_REPLY.to_vec(), Vec::new())));
    let app_err =
        unwrap_status(proxy.flex_open_resource(9, resp_buf.as_zeroed_mut(), &mut resp_handles));
    assert!(matches!(app_err, Err(ItemError::Denied)));

    const FLEX_OPEN_UNKNOWN_METHOD_REPLY: [u8; 32] = [
        0x07, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x06, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // union ordinal 3 (transport_err)
        0xfe, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, // -2i32 (UNKNOWN_METHOD) inline
    ];
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((FLEX_OPEN_UNKNOWN_METHOD_REPLY.to_vec(), Vec::new()));
    });
    let fw_err = proxy.flex_open_resource(9, resp_buf.as_zeroed_mut(), &mut resp_handles);
    assert!(matches!(fw_err, Err(Status::NOT_SUPPORTED)));

    // 4. Handle-free flexible error-syntax `FlexCheckStatus` (`Ok`, `Err(Status)`, `UnknownMethod`).
    const FLEX_CHECK_OK_REPLY: [u8; 32] = [
        0x08, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0x11, 0x22, 0x33, 0x44, 0x00, 0x00, 0x01, 0x00, //
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FLEX_CHECK_OK_REPLY.to_vec(), Vec::new())));
    let chk_ok: SyncSvcFlexCheckStatusResult = unwrap_status(proxy.flex_check_status(1));
    assert!(chk_ok == Ok(0x4433_2211));

    const FLEX_CHECK_ERR_REPLY: [u8; 32] = [
        0x08, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xe2, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, // ZX_ERR_ACCESS_DENIED (-30i32)
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FLEX_CHECK_ERR_REPLY.to_vec(), Vec::new())));
    let chk_err: SyncSvcFlexCheckStatusResult = unwrap_status(proxy.flex_check_status(1));
    assert!(chk_err == Err(Status::ACCESS_DENIED));

    const FLEX_CHECK_UNK_REPLY: [u8; 32] = [
        0x08, 0x00, 0x00, 0x00, 0x02, 0x00, 0x80, 0x01, //
        0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, //
        0xfe, 0xff, 0xff, 0xff, 0x00, 0x00, 0x01, 0x00, // -2i32
    ];
    MOCK_CALL_REPLY.with(|q| *q.borrow_mut() = Some((FLEX_CHECK_UNK_REPLY.to_vec(), Vec::new())));
    assert!(proxy.flex_check_status(1) == Err(Status::NOT_SUPPORTED));

    // 5. Verify `validate_reply_handles` + `DecodeCursor::take_handle_present_checked` invokes
    //    `zx_handle_replace` with `ZX_RIGHTS_BASIC` on `HandleInfo` with broader rights, and
    //    rejects insufficient rights (`Rights::TRANSFER`).
    reset_mock_state();
    const FETCH_TWO_HANDLES_REPLY: [u8; 24] = [
        0x09, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_FETCH_TWO_HANDLES_ORDINAL
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // raw_h = PRESENT, evt = PRESENT
    ];
    let mut h_abuf: AlignedBuf<32> = AlignedBuf::uninit();
    let h_msg = &mut h_abuf.as_zeroed_mut()[..24];
    h_msg.copy_from_slice(&FETCH_TWO_HANDLES_REPLY);
    let mut hi_pair = [
        HandleInfo::new(
            // SAFETY: Synthetic test handle ID.
            unsafe { NullableHandle::from_raw(0x9910) },
            ObjectType::VMO,
            Rights::VMO_DEFAULT,
        ),
        HandleInfo::new(
            // SAFETY: Synthetic test handle ID.
            unsafe { NullableHandle::from_raw(0x9911) },
            ObjectType::EVENT,
            Rights::EVENT_DEFAULT,
        ),
    ];
    unwrap_status(validate_reply_handles(h_msg, SYNC_SVC_FETCH_TWO_HANDLES_ORDINAL, &hi_pair));
    let mut cur = DecodeCursor::new(h_msg, &mut hi_pair, 24).expect("DecodeCursor::new");
    let h0 = cur.take_handle_present_checked(ObjectType::NONE, Rights::SAME_RIGHTS).expect("raw_h");
    let h1 =
        cur.take_handle_present_checked(ObjectType::EVENT, Rights::BASIC).expect("attenuated evt");
    assert_eq!(h0.raw_handle(), 0x9910);
    assert_eq!(h1.raw_handle(), 0x1000_9911);
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x9911, vx_types::ZX_RIGHTS_BASIC)]
    );
}

#[test]
fn malformed_response_with_handles_triggers_sync_resp_cursor_guard_with_zero_leaks() {
    reset_mock_state();
    let proxy = mock_proxy(0xa003);

    const VALID_TWO_HANDLES_WIRE: [u8; 24] = [
        0x0a, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_FETCH_TWO_HANDLES_ORDINAL
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // both handles present
    ];

    // Case 1: Happy path confirms both handles decode when valid.
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((VALID_TWO_HANDLES_WIRE.to_vec(), vec![0x5001, 0x5002]));
    });
    let (h_raw, h_evt) = unwrap_status(proxy.fetch_two_handles());
    assert_eq!(h_raw.raw_handle(), 0x5001);
    assert_eq!(h_evt.raw_handle(), 0x1000_5002);
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x5002, vx_types::ZX_RIGHTS_BASIC)]
    );
    drop(h_raw);
    drop(h_evt);
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x5001, 0x1000_5002]);

    // Case 2: Post-validation `SyncRespCursorGuard` early-return failure!
    // Wire bytes pass `validate_reply_handles`, `SyncRespCursorGuard` wraps `[0, 0x77cc]`,
    // field 0 (`Handle::try_from` on `ZX_HANDLE_INVALID`) returns `Err(Status::INVALID_ARGS)`,
    // and `SyncRespCursorGuard::drop` closes the unconsumed second handle `0x77cc`!
    reset_mock_state();
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((VALID_TWO_HANDLES_WIRE.to_vec(), vec![0, 0x77cc]));
    });
    let err = proxy.fetch_two_handles();
    assert!(matches!(err, Err(Status::INVALID_ARGS)));
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x77cc]);

    // Case 3: Malformed wire bytes (corrupt handle presence marker `0x1234_5678` at offset 20)
    // carrying two live handles `[0x88aa, 0x88bb]` fail `validate_reply_handles` and close EVERY
    // returned handle via `zx_handle_close` with zero leaks!
    reset_mock_state();
    let mut bad_wire = VALID_TWO_HANDLES_WIRE;
    bad_wire[20..24].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((bad_wire.to_vec(), vec![0x88aa, 0x88bb]));
    });
    let err = proxy.fetch_two_handles();
    assert!(matches!(err, Err(Status::INVALID_ARGS)));
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x88aa, 0x88bb]);
}

#[test]
fn sync_reply_insufficient_rights_refused_by_replace_closes_all_handles() {
    reset_mock_state();
    let proxy = mock_proxy(0xa004);

    // Case 1: Two-handle reply `FetchTwoHandles` where handle 0 (`raw_h`, `SAME_RIGHTS`) succeeds
    // and handle 1 (`evt`, requiring `ZX_RIGHTS_BASIC`) only has `ZX_RIGHT_TRANSFER`.
    // `zx_handle_replace` rejects handle 1 (closing `0x7402`), the proxy returns
    // `Err(Status::INVALID_ARGS)`, and the already-decoded handle 0 (`0x7401`) drops cleanly.
    const VALID_TWO_HANDLES_WIRE: [u8; 24] = [
        0x0b, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_FETCH_TWO_HANDLES_ORDINAL
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // both handles present
    ];
    set_mock_handle_rights(0x7402, vx_types::ZX_RIGHT_TRANSFER);
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((VALID_TWO_HANDLES_WIRE.to_vec(), vec![0x7401, 0x7402]));
    });
    let err = proxy.fetch_two_handles();
    assert!(matches!(err, Err(Status::INVALID_ARGS)));
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x7402, vx_types::ZX_RIGHTS_BASIC)]
    );
    let mut closed = CLOSED_HANDLES.with(|c| c.borrow().clone());
    closed.sort();
    assert_eq!(closed, vec![0x7401, 0x7402]);

    // Case 2: Multi-field `FetchBundle` reply whose `Event<BASIC>` lacks `ZX_RIGHTS_BASIC`.
    // `zx_handle_replace` returns `ZX_ERR_INVALID_ARGS`, closing the handle with zero leaks.
    reset_mock_state();
    const FETCH_BUNDLE_SHORT_REPLY: [u8; 80] = [
        0x0c, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x01, //
        0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x40, // SYNC_SVC_FETCH_BUNDLE_ORDINAL
        0x01, 0x00, 0x00, 0x00, // lead_tag = 1
        0x02, 0x00, 0x00, 0x00, // total = 2
        0x03, 0x00, 0x00, 0x00, // rec.tag = 3
        0x04, 0x00, 0x00, 0x00, // rec.count = 4
        0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // rec.code = 5
        0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // rec.label.len = 2
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, // FIDL_ALLOC_PRESENT
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // opt_rec = absent
        0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, // evt = present
        b'h', b'i', 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // "hi"
    ];
    set_mock_handle_rights(0x7501, vx_types::ZX_RIGHT_TRANSFER);
    MOCK_CALL_REPLY.with(|q| {
        *q.borrow_mut() = Some((FETCH_BUNDLE_SHORT_REPLY.to_vec(), vec![0x7501]));
    });
    let mut resp_buf: AlignedBuf<128> = AlignedBuf::uninit();
    let mut resp_handles = [HandleInfo::invalid(); 1];
    let err = proxy.fetch_bundle(1, resp_buf.as_zeroed_mut(), &mut resp_handles);
    assert!(matches!(err, Err(Status::INVALID_ARGS)));
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x7501, vx_types::ZX_RIGHTS_BASIC)]
    );
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x7501]);

    // Case 3: Direct `DecodeCursor::take_handle_present_checked` failure via `zx_handle_replace`
    // when a second unconsumed handle sits behind it in the reply slice, ensuring both the
    // refused handle and the unconsumed trailing handle are closed cleanly.
    reset_mock_state();
    set_mock_handle_rights(0x7601, vx_types::ZX_RIGHT_TRANSFER);
    let mut hi_pair = [
        HandleInfo::new(
            // SAFETY: Synthetic test handle ID.
            unsafe { NullableHandle::from_raw(0x7601) },
            ObjectType::EVENT,
            Rights::from_bits_retain(0x7fff_ffff),
        ),
        HandleInfo::new(
            // SAFETY: Synthetic test handle ID.
            unsafe { NullableHandle::from_raw(0x7602) },
            ObjectType::EVENT,
            Rights::from_bits_retain(0x7fff_ffff),
        ),
    ];
    let mut h_abuf: AlignedBuf<32> = AlignedBuf::uninit();
    let h_msg = &mut h_abuf.as_zeroed_mut()[..24];
    h_msg.copy_from_slice(&VALID_TWO_HANDLES_WIRE);
    {
        let mut cur = DecodeCursor::new(h_msg, &mut hi_pair, 24).expect("DecodeCursor::new");
        assert!(cur.take_handle_present_checked(ObjectType::EVENT, Rights::BASIC).is_none());
        let (_, remaining) = cur.into_parts();
        vx_fidl::server::close_handle_infos(remaining);
    }
    assert_eq!(
        REPLACED_HANDLES.with(|r| r.borrow().clone()),
        vec![(0x7601, vx_types::ZX_RIGHTS_BASIC)]
    );
    assert_eq!(CLOSED_HANDLES.with(|c| c.borrow().clone()), vec![0x7601, 0x7602]);
}
