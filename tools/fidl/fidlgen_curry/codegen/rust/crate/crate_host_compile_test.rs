// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host compilation and runtime roundtrip test for unified `fidl_<lib>` crates assembled
//! by `//tools/fidl/fidlgen_curry/codegen/rust/crate`:
//! 1. `fidl_echo` (real `echo.fidl.json`: `types + codingTable + server + asyncClient + syncClient`)
//!    compiled as a standalone `#![no_std]` `#![forbid(unsafe_code)]` `#![deny(warnings)]` crate
//!    against REAL `vx_fidl_walk`, `vx_fidl`, `vx_fidl_async_client`, `vx_fidl_codec`,
//!    `vx_fidl_wire`, `vx_async`, `vx_zx`, `vx_types`, and `vx_core`.
//! 2. `fidl_sample_unified` (all 5 facets over one-way + two-way + error-syntax + events + enum + bits).
//! 3. `fidl_decl_persist` (real `fuchsia.component.decl.fidl.json`: `types + persist`) compiled
//!    against REAL `vx_fidl_persist` + `vx_fidl_codec` + `vx_fidl_wire` + `vx_zx`.

#![deny(warnings)]

use vx_fidl::endpoints::{DiscoverableProtocolMarker, ProtocolMarker, SynchronousProxy};
use vx_fidl::{AlignedBuf, FidlProtocol};
use vx_fidl_async_client::{AsyncProtocolMarker, AsyncProxy};
use vx_zx::{HandleInfo, HandleRef, Status};

// Minimal host stubs for Zircon syscalls linked by `vx_zx` / `vx_fidl_async_client`.
#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(_h: u32) -> i32 {
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_replace(h: u32, _r: u32, out: *mut u32) -> i32 {
    if !out.is_null() {
        // SAFETY: Host stub writes replaced handle back to valid caller out-pointer.
        unsafe {
            *out = h;
        }
    }
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write(
    _h: u32,
    _o: u32,
    _b: *const u8,
    _nb: u32,
    _hs: *const u32,
    _nh: u32,
) -> i32 {
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_write_etc(
    _h: u32,
    _o: u32,
    _b: *const u8,
    _nb: u32,
    _hs: *mut vx_types::ZxHandleDisposition,
    _nh: u32,
) -> i32 {
    0
}
#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_read_etc(
    _h: u32,
    _o: u32,
    _b: *mut u8,
    _hs: *mut vx_types::ZxHandleInfo,
    _nb: u32,
    _nh: u32,
    _ab: *mut u32,
    _ah: *mut u32,
) -> i32 {
    vx_types::ZX_ERR_SHOULD_WAIT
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

fn unwrap_status<T>(r: Result<T, Status>) -> T {
    match r {
        Ok(v) => v,
        Err(st) => panic!("unexpected status: {}", st.into_raw()),
    }
}

fn assert_unified_marker_traits<M, S, A>()
where
    M: ProtocolMarker<SynchronousProxy = S>
        + DiscoverableProtocolMarker
        + FidlProtocol
        + AsyncProtocolMarker<AsyncProxy = A>,
    S: SynchronousProxy,
    A: AsyncProxy,
{
}

#[test]
fn real_fidl_echo_unified_roundtrip_with_real_vx_fidl_walk() {
    assert_unified_marker_traits::<
        fidl_echo::EchoMarker,
        fidl_echo::EchoSynchronousProxy,
        fidl_echo::EchoAsyncProxy,
    >();
    assert_eq!(
        <fidl_echo::EchoMarker as DiscoverableProtocolMarker>::PROTOCOL_NAME,
        "fidl.examples.routing.echo.Echo"
    );
    assert!(!fidl_echo::CODING_TABLE.is_empty());

    // 1. Encode EchoString request via AsyncClient facet.
    let mut buf: AlignedBuf<96> = AlignedBuf::uninit();
    let slice = buf.as_zeroed_mut();
    let n = unwrap_status(fidl_echo::EchoAsyncProxy::encode_echo_string_request_into(
        7,
        Some("hello"),
        slice,
    ));
    assert_eq!(n, 40);

    // 2. Validate via real `vx_fidl_walk::validate_transactional` through CodingTable facet
    //    AND via `wire::validate_request` self-alias.
    assert_eq!(fidl_echo::validate_request(&slice[..n], &[]), Some(7));
    assert_eq!(fidl_echo::wire::validate_request(&slice[..n], &[]), Some(7));
    assert_eq!(fidl_echo::validate_response(&slice[..n], &[]), Some(7));
    // Reject truncated / corrupt wire payload via real `vx_fidl_walk`.
    assert_eq!(fidl_echo::validate_request(&slice[..8], &[]), None);

    // 3. Decode request via Server facet (`decode_echo_request` & `decode_request` alias).
    let mut handles: [HandleInfo; 0] = [];
    let (): () = <fidl_echo::EchoMarker as FidlProtocol>::control_handle(HandleRef::invalid());
    let dummy_chan = HandleRef::invalid();
    let req =
        fidl_echo::decode_request(dummy_chan, &slice[..n], &mut handles).expect("decode_request");
    match req {
        fidl_echo::EchoRequest::EchoString { txid, value, responder } => {
            assert_eq!(txid, 7);
            assert_eq!(value, Some("hello"));
            assert_eq!(responder.txid(), 7);
        }
    }

    // 4. Decode response via AsyncClient facet (same wire shape for EchoString).
    let decoded =
        unwrap_status(fidl_echo::EchoAsyncProxy::decode_echo_string_response(&slice[..n]));
    assert_eq!(decoded, Some("hello"));
}

#[test]
fn sample_unified_all_facets_roundtrip() {
    assert_unified_marker_traits::<
        fidl_sample_unified::ServiceMarker,
        fidl_sample_unified::ServiceSynchronousProxy,
        fidl_sample_unified::ServiceAsyncProxy,
    >();
    assert_eq!(fidl_sample_unified::MAX_ITEMS, 16);

    // Encode one-way `Notify` request & decode via Server facet.
    let mut buf: AlignedBuf<128> = AlignedBuf::uninit();
    let slice = buf.as_zeroed_mut();
    let n = unwrap_status(fidl_sample_unified::ServiceAsyncProxy::encode_notify_request_into(
        "ping", slice,
    ));
    assert_eq!(fidl_sample_unified::validate_request(&slice[..n], &[]), Some(0));
    let mut handles: [HandleInfo; 0] = [];
    let control: fidl_sample_unified::ServiceEventSender<'_> =
        <fidl_sample_unified::ServiceMarker as FidlProtocol>::control_handle(HandleRef::invalid());
    let _ = control.channel();
    let dummy_chan = HandleRef::invalid();
    match fidl_sample_unified::decode_service_request(dummy_chan, &slice[..n], &mut handles)
        .expect("decode_service_request")
    {
        fidl_sample_unified::ServiceRequest::Notify { txid, msg } => {
            assert_eq!(txid, 0);
            assert_eq!(msg, "ping");
        }
        _ => panic!("expected Notify request"),
    }

    // Error-syntax response decode via AsyncClient facet using unified `ItemError` + `ServiceOpenItemResult`.
    let mut rbuf: AlignedBuf<64> = AlignedBuf::uninit();
    let rslice = rbuf.as_zeroed_mut();
    unwrap_status(vx_fidl_codec::enc::write_header(
        rslice,
        9,
        fidl_sample_unified::SERVICE_OPEN_ITEM_ORDINAL,
        false,
    ));
    assert!(vx_fidl_codec::enc::write_union_inline(rslice, 16, 2, 2, 0));
    let res: fidl_sample_unified::ServiceOpenItemResult = unwrap_status(
        fidl_sample_unified::ServiceAsyncProxy::decode_open_item_response(&rslice[..32]),
    );
    assert!(res == Err(fidl_sample_unified::ItemError::Denied));

    // Borrowing resource `.compoundVec` response + event encoding (`&'b mut [Option<BorrowedEntry<'b>>]`)
    // verifies shared `<'b>` lifetime compilation and runtime execution under `#![deny(warnings)]`.
    let mut scratch: AlignedBuf<512> = AlignedBuf::uninit();
    let label_str = "entry";
    let mut entries_ev = [Some(fidl_sample_unified::BorrowedEntry {
        label: label_str,
        h: vx_zx::Channel::from_handle(vx_zx::NullableHandle::invalid()),
    })];
    unwrap_status(control.send_on_entries_into(&mut entries_ev, scratch.as_zeroed_mut()));

    let resp = fidl_sample_unified::ServiceListEntriesResponder::new(HandleRef::invalid(), 11);
    let mut entries_ok = [Some(fidl_sample_unified::BorrowedEntry {
        label: label_str,
        h: vx_zx::Channel::from_handle(vx_zx::NullableHandle::invalid()),
    })];
    unwrap_status(resp.send_ok(&mut entries_ok, scratch.as_zeroed_mut()));
    unwrap_status(resp.send_err(fidl_sample_unified::ItemError::NotFound, scratch.as_zeroed_mut()));

    // Single-crate `protocol + persist` composition: roundtrip `ServiceConfig` via RFC-0120
    // `persist_into`, table-driven `validate_persisted` (`vx_fidl_walk::validate`), and `unpersist`!
    let cfg_val = fidl_sample_unified::ServiceConfig { retries: 5, label: "unified-persist" };
    let cfg_slice = scratch.as_zeroed_mut();
    let cfg_n = unwrap_status(fidl_sample_unified::persist_service_config(&cfg_val, cfg_slice));
    assert!(fidl_sample_unified::validate_persisted_service_config(&cfg_slice[..cfg_n]));
    let cfg_decoded =
        unwrap_status(fidl_sample_unified::unpersist_service_config(&cfg_slice[..cfg_n]));
    assert!(cfg_decoded == cfg_val);
    // Non-zero struct gap padding (offset 4..8) rejected by `vx_fidl_walk::validate`!
    cfg_slice[8 + 5] = 0xff;
    assert!(!fidl_sample_unified::validate_persisted_service_config(&cfg_slice[..cfg_n]));
}

#[test]
fn real_decl_types_plus_persist_roundtrip() {
    assert!(!fidl_decl_persist::CODING_TABLE.is_empty());
    let mut buf: AlignedBuf<128> = AlignedBuf::uninit();
    let slice = buf.as_zeroed_mut();
    let val = fidl_decl_persist::ConfigSingleValue::Uint32(42);
    let n = unwrap_status(fidl_decl_persist::persist_config_single_value(&val, slice));
    assert!(fidl_decl_persist::validate_persisted_config_single_value(&slice[..n]));
    let decoded = unwrap_status(fidl_decl_persist::unpersist_config_single_value(&slice[..n]));
    assert!(decoded == val);

    // Trailing unconsumed bytes rejected by `vx_fidl_walk::validate`.
    assert!(!fidl_decl_persist::validate_persisted_config_single_value(&slice[..n + 8]));

    // Invalid magic header rejected by real `vx_fidl_persist::validate_persist_header`.
    let mut bad: AlignedBuf<16> = AlignedBuf::uninit();
    let bad_slice = bad.as_zeroed_mut();
    assert!(
        fidl_decl_persist::unpersist_config_single_value(bad_slice) == Err(Status::INVALID_ARGS)
    );
}

#[test]
fn real_ui_activity_unified_empty_response_warning_free() {
    assert_unified_marker_traits::<
        fidl_ui_activity::ProviderMarker,
        fidl_ui_activity::ProviderSynchronousProxy,
        fidl_ui_activity::ProviderAsyncProxy,
    >();
    let mut rbuf: AlignedBuf<32> = AlignedBuf::uninit();
    let rslice = rbuf.as_zeroed_mut();
    unwrap_status(vx_fidl_codec::enc::write_header(
        rslice,
        5,
        fidl_ui_activity::LISTENER_ON_STATE_CHANGED_ORDINAL,
        false,
    ));
    unwrap_status(fidl_ui_activity::ListenerAsyncProxy::decode_on_state_changed_response(
        &rslice[..16],
    ));
}
