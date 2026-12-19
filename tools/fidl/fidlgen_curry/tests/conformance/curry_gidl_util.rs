// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared host + Fuchsia runtime helpers for `rust_curry` GIDL conformance tests.
//!
//! On host (`#[cfg(not(target_os = "fuchsia"))]`), this crate supplies
//! thread-local `MockKernel` C-ABI Zircon syscall stubs tracking handle
//! liveness, KOIDs, exact `zx_handle_replace` rights-attenuation calls, and
//! `zx_channel_write` vs `zx_channel_write_etc` payloads and dispositions.
//!
//! On Fuchsia (`#[cfg(target_os = "fuchsia")]`), it uses real `vx_zx`
//! channels and events, kernel `zx_channel_write_etc` / `zx_channel_read_etc`,
//! and `zx_object_get_info` (`ZX_INFO_HANDLE_VALID` / `ZX_INFO_HANDLE_BASIC`).

use vx_types::{ZX_HANDLE_INVALID, ZX_HANDLE_OP_MOVE, ZxHandle};
use vx_zx::{
    AsHandleRef, Channel, Handle, HandleDisposition, HandleInfo, NullableHandle, ObjectType, Rights,
};

/// `ZX_OBJ_TYPE_NONE`.
pub const ZX_OBJ_TYPE_NONE: u32 = 0;
/// `ZX_OBJ_TYPE_CHANNEL`.
pub const ZX_OBJ_TYPE_CHANNEL: u32 = 4;
/// `ZX_OBJ_TYPE_EVENT`.
pub const ZX_OBJ_TYPE_EVENT: u32 = 5;

/// `ZX_RIGHT_TRANSFER`.
pub const ZX_RIGHT_TRANSFER: u32 = 0x0002;
/// `ZX_RIGHT_SAME_RIGHTS`.
pub const ZX_RIGHT_SAME_RIGHTS: u32 = 0x8000_0000;
/// `ZX_DEFAULT_CHANNEL_RIGHTS`.
pub const ZX_DEFAULT_CHANNEL_RIGHTS: u32 = 0xf00e;
/// `ZX_DEFAULT_EVENT_RIGHTS`.
pub const ZX_DEFAULT_EVENT_RIGHTS: u32 = 0xd003;

/// Canonical RFC-0120 FIDL v2 `WireMetadata` header.
pub const RFC0120_V2_HEADER: [u8; 8] = [0x00, 0x01, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00];

/// 8-byte-aligned heap-backed byte buffer for FIDL wire messages and scratch.
pub struct AlignedBytes {
    words: Vec<u64>,
    len: usize,
}

impl AlignedBytes {
    /// Allocate a zero-filled 8-byte-aligned buffer of `len` bytes.
    pub fn zeroed(len: usize) -> Self {
        let nwords = len.div_ceil(8).max(1);
        Self { words: vec![0u64; nwords], len }
    }

    /// Copy `bytes` into a fresh 8-byte-aligned buffer.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut out = Self::zeroed(bytes.len());
        out.as_mut_slice().copy_from_slice(bytes);
        out
    }

    /// Build a FIDL v2 transactional message (`16`-byte header + `body`).
    pub fn from_v2_msg(txid: u32, dyn_flags: u8, ordinal: u64, body: &[u8]) -> Self {
        let mut out = Self::zeroed(16 + body.len());
        let s = out.as_mut_slice();
        s[0..4].copy_from_slice(&txid.to_le_bytes());
        s[4] = 0x02; // at-rest flags: v2 wire format
        s[5] = 0x00;
        s[6] = dyn_flags;
        s[7] = 0x01; // magic number
        s[8..16].copy_from_slice(&ordinal.to_le_bytes());
        s[16..].copy_from_slice(body);
        out
    }

    /// Build an RFC-0120 persisted message with the canonical v2 header.
    pub fn from_persisted(body: &[u8]) -> Self {
        Self::from_persisted_with_header(RFC0120_V2_HEADER, body)
    }

    /// Build an RFC-0120 persisted message with an explicit 8-byte header.
    pub fn from_persisted_with_header(header: [u8; 8], body: &[u8]) -> Self {
        let mut out = Self::zeroed(8 + body.len());
        let s = out.as_mut_slice();
        s[0..8].copy_from_slice(&header);
        s[8..].copy_from_slice(body);
        out
    }

    /// Borrow the initialized byte prefix.
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `words` is valid for `words.len() * 8 >= len` initialized bytes.
        unsafe { core::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.len) }
    }

    /// Mutably borrow the initialized byte prefix.
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `words` is uniquely borrowed and valid for `words.len() * 8 >= len` bytes.
        unsafe { core::slice::from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

/// Decode a lowercase/uppercase hexadecimal string into raw bytes.
pub fn decode_hex(hex: &str) -> Vec<u8> {
    let bytes = hex.as_bytes();
    assert_eq!(bytes.len() % 2, 0, "hex string must have even length");
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_nibble(bytes[i]);
        let lo = hex_nibble(bytes[i + 1]);
        out.push((hi << 4) | lo);
        i += 2;
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("invalid hex byte {b:#x}"),
    }
}

/// Construct a `String` from raw UTF-8 bytes encoded as hex.
pub fn decode_hex_str(hex: &str) -> String {
    String::from_utf8(decode_hex(hex)).expect("valid UTF-8 in GIDL string")
}

/// Input handle specification matching a GIDL `handle_def`.
#[derive(Copy, Clone, Debug)]
pub struct HandleSpec {
    pub obj_type: u32,
    pub rights: u32,
}

/// Metadata recorded when creating a test handle.
#[derive(Copy, Clone, Debug)]
pub struct HandleRecord {
    pub raw: ZxHandle,
    pub koid: u64,
    pub obj_type: u32,
    pub rights: u32,
}

/// Resolve `ZX_RIGHT_SAME_RIGHTS` to the default rights of `obj_type`.
pub const fn resolve_default_rights(obj_type: u32, rights: u32) -> u32 {
    if rights != ZX_RIGHT_SAME_RIGHTS {
        return rights;
    }
    match obj_type {
        ZX_OBJ_TYPE_CHANNEL => ZX_DEFAULT_CHANNEL_RIGHTS,
        ZX_OBJ_TYPE_EVENT => ZX_DEFAULT_EVENT_RIGHTS,
        _ => rights,
    }
}

/// Allocate `n` invalid `HandleDisposition<'static>` slots.
pub fn invalid_handle_dispositions(n: usize) -> Vec<HandleDisposition<'static>> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push(HandleDisposition::move_handle(
            NullableHandle::invalid(),
            ObjectType::NONE,
            Rights::SAME_RIGHTS,
        ));
    }
    out
}

/// Wrap `rec.raw` as an owned `HandleInfo` (caller must ensure single ownership).
pub fn select_handle_infos(defs: &[HandleRecord], indices: &[usize]) -> Vec<HandleInfo> {
    indices
        .iter()
        .map(|&i| {
            let d = defs[i];
            // SAFETY: GIDL tests transfer each handle definition at most once per run.
            let h = unsafe { NullableHandle::from_raw(d.raw) };
            HandleInfo::new(h, ObjectType::from_raw(d.obj_type), Rights::from_bits_retain(d.rights))
        })
        .collect()
}

/// Close any remaining valid handles in `infos`.
pub fn close_handle_infos(infos: &mut [HandleInfo]) {
    vx_fidl::server::close_handle_infos(infos);
}

/// Close handle definitions whose indices are still valid (e.g. handles defined
/// in `handle_defs` but unused by a specific test invocation).
pub fn close_unused_defs(defs: &[HandleRecord], used_indices: &[usize]) {
    for (i, d) in defs.iter().enumerate() {
        if !used_indices.contains(&i) && d.raw != ZX_HANDLE_INVALID {
            // SAFETY: `d.raw` was created by `create_handles` and not transferred.
            drop(unsafe { NullableHandle::from_raw(d.raw) });
        }
    }
}

/// Take ownership of `rec.raw` as a `NullableHandle`.
pub fn take_nullable(rec: &HandleRecord) -> NullableHandle {
    // SAFETY: Caller transfers ownership of `rec.raw` exactly once.
    unsafe { NullableHandle::from_raw(rec.raw) }
}

/// Take ownership of `rec.raw` as a non-null `Handle`.
pub fn take_handle(rec: &HandleRecord) -> Handle {
    // SAFETY: Caller transfers ownership of non-zero `rec.raw` exactly once.
    unsafe { Handle::from_raw(rec.raw).expect("expected non-null handle") }
}

/// Take ownership of `rec.raw` as a typed `vx_zx` handle or endpoint wrapper.
pub fn take_typed<T: From<NullableHandle>>(rec: &HandleRecord) -> T {
    T::from(take_nullable(rec))
}

/// Extract the raw handle number from any `AsHandleRef`.
pub fn raw_of<T: AsHandleRef + ?Sized>(h: &T) -> ZxHandle {
    h.as_handle_ref().raw_handle()
}

/// Which channel-write syscall was observed on host.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WriteKind {
    Write,
    WriteEtc,
}

/// Verify a decoded handle matches `expected` (by KOID, object type, and rights)
/// and record its raw value in `seen_raws` for post-drop closure verification.
pub fn assert_handle_eq(
    raw: ZxHandle,
    expected: &HandleRecord,
    expected_type: u32,
    expected_rights: u32,
    seen_raws: &mut Vec<ZxHandle>,
    ctx: &str,
) {
    assert_ne!(raw, ZX_HANDLE_INVALID, "{ctx}: expected valid handle, got invalid");
    let (koid, obj_type, rights) = basic_info(raw, ctx);
    assert_eq!(koid, expected.koid, "{ctx}: handle KOID mismatch");
    if expected_type != ZX_OBJ_TYPE_NONE {
        assert_eq!(obj_type, expected_type, "{ctx}: handle object type mismatch");
    }
    if expected_rights != ZX_RIGHT_SAME_RIGHTS {
        assert_eq!(rights, expected_rights, "{ctx}: handle rights mismatch");
    }
    seen_raws.push(raw);
}

/// Assert every non-zero handle in `raws` has been closed.
pub fn assert_closed(raws: &[ZxHandle], ctx: &str) {
    for &raw in raws {
        if raw != ZX_HANDLE_INVALID {
            assert!(!is_handle_valid(raw), "{ctx}: handle {raw:#x} is still open");
        }
    }
}

/// Assert encoded pre-syscall `HandleDisposition`s match `expected`.
pub fn assert_dispositions_eq(
    defs: &[HandleRecord],
    got: &[HandleDisposition<'_>],
    expected: &[(usize, u32, u32)],
    ctx: &str,
) {
    assert_eq!(got.len(), expected.len(), "{ctx}: disposition count mismatch");
    for (i, (g, &(idx, want_obj, want_rights))) in got.iter().zip(expected.iter()).enumerate() {
        assert_eq!(g.operation(), ZX_HANDLE_OP_MOVE, "{ctx}: disp[{i}] op mismatch");
        let (koid, _, _) = basic_info(g.raw_handle(), ctx);
        assert_eq!(koid, defs[idx].koid, "{ctx}: disp[{i}] KOID mismatch");
        assert_eq!(g.object_type().into_raw(), want_obj, "{ctx}: disp[{i}] obj_type mismatch");
        assert_eq!(g.rights().bits(), want_rights, "{ctx}: disp[{i}] rights mismatch");
    }
}

/// Assert that sending a message on `defs` with `expected` dispositions can
/// succeed through the target platform's `zx_channel_write_etc` (always true on
/// the host mock; on Fuchsia requires `ZX_RIGHT_TRANSFER`, compatible type, and
/// superset rights).
pub fn is_kernel_writable(defs: &[HandleRecord], expected: &[(usize, u32, u32)]) -> bool {
    #[cfg(not(target_os = "fuchsia"))]
    {
        let _ = (defs, expected);
        true
    }
    #[cfg(target_os = "fuchsia")]
    {
        expected.iter().all(|&(idx, want_obj, want_rights)| {
            let d = defs[idx];
            (d.rights & ZX_RIGHT_TRANSFER) != 0
                && (want_obj == ZX_OBJ_TYPE_NONE || d.obj_type == want_obj)
                && (want_rights == ZX_RIGHT_SAME_RIGHTS || (d.rights & want_rights) == want_rights)
        })
    }
}

/// Receive-side counterpart of a test channel pair.
pub struct TestPeer {
    #[cfg(target_os = "fuchsia")]
    rx: Channel,
    #[cfg(not(target_os = "fuchsia"))]
    tx_raw: ZxHandle,
}

#[cfg(not(target_os = "fuchsia"))]
mod platform {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use vx_types::{
        ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_OK, ZxHandleDisposition, ZxRights, ZxStatus,
    };

    #[derive(Copy, Clone, Debug)]
    struct HandleMeta {
        koid: u64,
        obj_type: u32,
        rights: u32,
    }

    #[derive(Clone, Debug)]
    struct CapturedDisp {
        op: u32,
        koid: u64,
        obj_type: u32,
        rights: u32,
    }

    #[derive(Clone, Debug)]
    struct CapturedWrite {
        chan: ZxHandle,
        kind: WriteKind,
        bytes: Vec<u8>,
        disps: Vec<CapturedDisp>,
    }

    struct MockKernel {
        next_handle: ZxHandle,
        next_koid: u64,
        live: BTreeMap<ZxHandle, HandleMeta>,
        replace_log: Vec<(u64, u32)>,
        writes: Vec<CapturedWrite>,
    }

    impl Default for MockKernel {
        fn default() -> Self {
            Self {
                next_handle: 0x100,
                next_koid: 1000,
                live: BTreeMap::new(),
                replace_log: Vec::new(),
                writes: Vec::new(),
            }
        }
    }

    impl MockKernel {
        fn alloc(&mut self, obj_type: u32, rights: u32) -> HandleRecord {
            let raw = self.next_handle;
            self.next_handle = self.next_handle.wrapping_add(4).max(0x100);
            let koid = self.next_koid;
            self.next_koid += 1;
            let resolved = resolve_default_rights(obj_type, rights);
            self.live.insert(raw, HandleMeta { koid, obj_type, rights: resolved });
            HandleRecord { raw, koid, obj_type, rights: resolved }
        }
    }

    thread_local! {
        static KERNEL: RefCell<MockKernel> = RefCell::new(MockKernel::default());
    }

    fn with_kernel<R>(f: impl FnOnce(&mut MockKernel) -> R) -> R {
        KERNEL.with(|k| f(&mut k.borrow_mut()))
    }

    /// Reset thread-local mock kernel state before a test.
    pub fn reset_env() {
        with_kernel(|k| *k = MockKernel::default());
    }

    /// Clear only the recorded `zx_handle_replace` calls.
    pub fn clear_replace_log() {
        with_kernel(|k| k.replace_log.clear());
    }

    /// Clear only the recorded channel writes.
    pub fn clear_write_log() {
        with_kernel(|k| k.writes.clear());
    }

    /// Create mock handles matching `specs`.
    pub fn create_handles(specs: &[HandleSpec]) -> Vec<HandleRecord> {
        with_kernel(|k| specs.iter().map(|s| k.alloc(s.obj_type, s.rights)).collect())
    }

    /// Create a mock channel pair for capturing writes.
    pub fn new_channel_pair() -> (Channel, TestPeer) {
        let rec = with_kernel(|k| k.alloc(ZX_OBJ_TYPE_CHANNEL, ZX_DEFAULT_CHANNEL_RIGHTS));
        // SAFETY: `rec.raw` is uniquely owned by the returned `Channel`.
        let tx = unsafe { Channel::from_raw(rec.raw) };
        (tx, TestPeer { tx_raw: rec.raw })
    }

    /// Check whether `raw` is currently open in the mock kernel.
    pub fn is_handle_valid(raw: ZxHandle) -> bool {
        raw != ZX_HANDLE_INVALID && with_kernel(|k| k.live.contains_key(&raw))
    }

    /// Return `(koid, obj_type, rights)` for a live mock handle.
    pub fn basic_info(raw: ZxHandle, ctx: &str) -> (u64, u32, u32) {
        with_kernel(|k| {
            let m = k.live.get(&raw).unwrap_or_else(|| panic!("{ctx}: invalid handle {raw:#x}"));
            (m.koid, m.obj_type, m.rights)
        })
    }

    /// Assert exact `zx_handle_replace` `(koid, new_rights)` calls since reset.
    pub fn assert_replace_log(defs: &[HandleRecord], expected: &[(usize, u32)], ctx: &str) {
        let want: Vec<(u64, u32)> = expected.iter().map(|&(i, r)| (defs[i].koid, r)).collect();
        let got = with_kernel(|k| k.replace_log.clone());
        assert_eq!(got, want, "{ctx}: zx_handle_replace log mismatch");
    }

    impl TestPeer {
        /// Verify that exactly one message was written matching `want_bytes` and `expected_disps`.
        pub fn assert_sent(
            &self,
            want_bytes: &[u8],
            defs: &[HandleRecord],
            expected_disps: &[(usize, u32, u32)],
            require_write_etc: bool,
            ctx: &str,
        ) {
            let writes: Vec<CapturedWrite> = with_kernel(|k| {
                let mut matched = Vec::new();
                k.writes.retain(|w| {
                    if w.chan == self.tx_raw {
                        matched.push(w.clone());
                        false
                    } else {
                        true
                    }
                });
                matched
            });
            assert_eq!(writes.len(), 1, "{ctx}: expected 1 channel write, got {}", writes.len());
            let w = &writes[0];
            if require_write_etc {
                assert_eq!(
                    w.kind,
                    WriteKind::WriteEtc,
                    "{ctx}: expected zx_channel_write_etc, got {:?}",
                    w.kind
                );
            }
            assert_eq!(w.bytes.as_slice(), want_bytes, "{ctx}: sent wire bytes mismatch");
            assert_eq!(w.disps.len(), expected_disps.len(), "{ctx}: sent handle count mismatch");
            for (i, (g, &(idx, want_obj, want_rights))) in
                w.disps.iter().zip(expected_disps.iter()).enumerate()
            {
                assert_eq!(g.op, ZX_HANDLE_OP_MOVE, "{ctx}: sent disp[{i}] op mismatch");
                assert_eq!(g.koid, defs[idx].koid, "{ctx}: sent disp[{i}] KOID mismatch");
                assert_eq!(g.obj_type, want_obj, "{ctx}: sent disp[{i}] obj_type mismatch");
                assert_eq!(g.rights, want_rights, "{ctx}: sent disp[{i}] rights mismatch");
            }
        }

        /// Assert that no message was written to this channel.
        pub fn assert_no_write(&self, ctx: &str) {
            let count = with_kernel(|k| k.writes.iter().filter(|w| w.chan == self.tx_raw).count());
            assert_eq!(count, 0, "{ctx}: expected no channel write, got {count}");
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn zx_handle_replace(
        handle: ZxHandle,
        rights: ZxRights,
        out: *mut ZxHandle,
    ) -> ZxStatus {
        with_kernel(|k| {
            let Some(meta) = k.live.remove(&handle) else {
                return ZX_ERR_INVALID_ARGS;
            };
            let new_rights = if rights == ZX_RIGHT_SAME_RIGHTS { meta.rights } else { rights };
            if rights != ZX_RIGHT_SAME_RIGHTS && (meta.rights & rights) != rights {
                return ZX_ERR_INVALID_ARGS;
            }
            let new_raw = k.next_handle;
            k.next_handle = k.next_handle.wrapping_add(4).max(0x100);
            k.live.insert(
                new_raw,
                HandleMeta { koid: meta.koid, obj_type: meta.obj_type, rights: new_rights },
            );
            k.replace_log.push((meta.koid, new_rights));
            if !out.is_null() {
                // SAFETY: Caller provides a valid writable `out` pointer.
                unsafe { *out = new_raw };
            }
            ZX_OK
        })
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
        with_kernel(|k| {
            if handle != ZX_HANDLE_INVALID {
                assert!(k.live.remove(&handle).is_some(), "double close of handle {handle:#x}");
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
            let b = if num_bytes == 0 {
                Vec::new()
            } else {
                // SAFETY: Caller provides `num_bytes` readable bytes.
                unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
            };
            let mut disps = Vec::with_capacity(num_handles as usize);
            if num_handles > 0 {
                // SAFETY: Caller provides `num_handles` readable handles.
                let hs = unsafe { core::slice::from_raw_parts(handles, num_handles as usize) };
                for &h in hs {
                    let meta = k
                        .live
                        .remove(&h)
                        .unwrap_or_else(|| panic!("zx_channel_write of invalid handle {h:#x}"));
                    disps.push(CapturedDisp {
                        op: ZX_HANDLE_OP_MOVE,
                        koid: meta.koid,
                        obj_type: ZX_OBJ_TYPE_NONE,
                        rights: ZX_RIGHT_SAME_RIGHTS,
                    });
                }
            }
            k.writes.push(CapturedWrite { chan: handle, kind: WriteKind::Write, bytes: b, disps });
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
            let b = if num_bytes == 0 {
                Vec::new()
            } else {
                // SAFETY: Caller provides `num_bytes` readable bytes.
                unsafe { core::slice::from_raw_parts(bytes, num_bytes as usize) }.to_vec()
            };
            let mut disps = Vec::with_capacity(num_handles as usize);
            if num_handles > 0 {
                // SAFETY: Caller provides `num_handles` valid `ZxHandleDisposition` entries.
                let hs = unsafe { core::slice::from_raw_parts_mut(handles, num_handles as usize) };
                for d in hs.iter_mut() {
                    let meta = k.live.remove(&d.handle).unwrap_or_else(|| {
                        panic!("zx_channel_write_etc of invalid handle {:#x}", d.handle)
                    });
                    d.result = ZX_OK;
                    disps.push(CapturedDisp {
                        op: d.operation,
                        koid: meta.koid,
                        obj_type: d.type_,
                        rights: d.rights,
                    });
                }
            }
            k.writes.push(CapturedWrite {
                chan: handle,
                kind: WriteKind::WriteEtc,
                bytes: b,
                disps,
            });
            ZX_OK
        })
    }

    #[unsafe(no_mangle)]
    pub extern "C" fn zx_channel_read() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_channel_read_etc() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_channel_call() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_object_wait_async() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_object_wait_one() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_port_wait() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_port_cancel() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_port_cancel_key() -> ZxStatus {
        ZX_ERR_NOT_SUPPORTED
    }
    #[unsafe(no_mangle)]
    pub extern "C" fn zx_clock_get_monotonic() -> i64 {
        0
    }
}

#[cfg(target_os = "fuchsia")]
mod platform {
    use super::*;
    use vx_zx::{Event, Status};

    /// No-op on Fuchsia (real kernel handles are isolated per call).
    pub fn reset_env() {}
    /// No-op on Fuchsia (kernel rights are checked via `zx_object_get_info`).
    pub fn clear_replace_log() {}
    /// No-op on Fuchsia.
    pub fn clear_write_log() {}

    /// Create real Zircon handles matching `specs`.
    pub fn create_handles(specs: &[HandleSpec]) -> Vec<HandleRecord> {
        let mut extra_channel: Option<Channel> = None;
        let mut out = Vec::with_capacity(specs.len());
        for spec in specs {
            let base: NullableHandle = match spec.obj_type {
                ZX_OBJ_TYPE_EVENT => Event::create()
                    .unwrap_or_else(|e| panic!("Event::create failed: {}", e.into_raw()))
                    .into_handle(),
                ZX_OBJ_TYPE_CHANNEL => {
                    let ch = match extra_channel.take() {
                        Some(c) => c,
                        None => {
                            let (c0, c1) = Channel::create().unwrap_or_else(|e| {
                                panic!("Channel::create failed: {}", e.into_raw())
                            });
                            extra_channel = Some(c1);
                            c0
                        }
                    };
                    ch.into_handle()
                }
                other => panic!("unsupported GIDL handle obj_type {other}"),
            };
            let handle = if spec.rights == ZX_RIGHT_SAME_RIGHTS {
                base
            } else {
                base.replace(Rights::from_bits_retain(spec.rights))
                    .unwrap_or_else(|e| panic!("Handle::replace failed: {}", e.into_raw()))
            };
            let raw = handle.into_raw();
            let (koid, obj_type, rights) = basic_info(raw, "create_handles");
            out.push(HandleRecord { raw, koid, obj_type, rights });
        }
        out
    }

    /// Create a real Zircon channel pair.
    pub fn new_channel_pair() -> (Channel, TestPeer) {
        let (tx, rx) = Channel::create()
            .unwrap_or_else(|e| panic!("Channel::create failed: {}", e.into_raw()));
        (tx, TestPeer { rx })
    }

    /// Check whether `raw` refers to a valid live Zircon handle.
    pub fn is_handle_valid(raw: ZxHandle) -> bool {
        if raw == ZX_HANDLE_INVALID {
            return false;
        }
        // SAFETY: `ZX_INFO_HANDLE_VALID` ignores the output buffer and only inspects `raw`.
        let status = unsafe {
            zx_sys::zx_object_get_info(
                raw,
                zx_types::ZX_INFO_HANDLE_VALID,
                core::ptr::null_mut(),
                0,
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        status == zx_types::ZX_OK
    }

    /// Return `(koid, obj_type, rights)` via `ZX_INFO_HANDLE_BASIC`.
    pub fn basic_info(raw: ZxHandle, ctx: &str) -> (u64, u32, u32) {
        let mut info = core::mem::MaybeUninit::<zx_types::zx_info_handle_basic_t>::zeroed();
        // SAFETY: `info` is a properly aligned writable `zx_info_handle_basic_t`.
        let status = unsafe {
            zx_sys::zx_object_get_info(
                raw,
                zx_types::ZX_INFO_HANDLE_BASIC,
                info.as_mut_ptr().cast(),
                core::mem::size_of::<zx_types::zx_info_handle_basic_t>(),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        };
        assert_eq!(
            status,
            zx_types::ZX_OK,
            "{ctx}: zx_object_get_info(ZX_INFO_HANDLE_BASIC) failed for {raw:#x}"
        );
        // SAFETY: Kernel initialized `info` on `ZX_OK`.
        let info = unsafe { info.assume_init() };
        (info.koid, info.type_, info.rights)
    }

    /// No-op on Fuchsia; `assert_handle_eq` checks final kernel-enforced rights.
    pub fn assert_replace_log(_defs: &[HandleRecord], _expected: &[(usize, u32)], _ctx: &str) {}

    impl TestPeer {
        /// Read one message from the peer channel via `read_etc` and verify bytes, KOIDs,
        /// object types, and kernel-attenuated rights.
        pub fn assert_sent(
            &self,
            want_bytes: &[u8],
            defs: &[HandleRecord],
            expected_disps: &[(usize, u32, u32)],
            _require_write_etc: bool,
            ctx: &str,
        ) {
            let mut buf = AlignedBytes::zeroed(want_bytes.len().max(64));
            let mut hinfos = Vec::with_capacity(expected_disps.len().max(1));
            for _ in 0..expected_disps.len().max(1) {
                hinfos.push(HandleInfo::invalid());
            }
            let (nb, nh) = self
                .rx
                .read_etc(buf.as_mut_slice(), &mut hinfos)
                .unwrap_or_else(|e| panic!("{ctx}: peer read_etc failed: {}", e.into_raw()));
            assert_eq!(&buf.as_slice()[..nb], want_bytes, "{ctx}: peer wire bytes mismatch");
            assert_eq!(nh, expected_disps.len(), "{ctx}: peer handle count mismatch");
            for (i, (g, &(idx, want_obj, want_rights))) in
                hinfos[..nh].iter().zip(expected_disps.iter()).enumerate()
            {
                let d = defs[idx];
                let (koid, _, _) = basic_info(g.raw_handle(), ctx);
                assert_eq!(koid, d.koid, "{ctx}: peer handle[{i}] KOID mismatch");
                let eff_obj = if want_obj == ZX_OBJ_TYPE_NONE { d.obj_type } else { want_obj };
                let eff_rights =
                    if want_rights == ZX_RIGHT_SAME_RIGHTS { d.rights } else { want_rights };
                assert_eq!(
                    g.object_type().into_raw(),
                    eff_obj,
                    "{ctx}: peer handle[{i}] obj_type mismatch"
                );
                assert_eq!(
                    g.rights().bits(),
                    eff_rights,
                    "{ctx}: peer handle[{i}] rights mismatch"
                );
            }
            close_handle_infos(&mut hinfos[..nh]);
        }

        /// Assert that no message is queued on the peer channel.
        pub fn assert_no_write(&self, ctx: &str) {
            let mut buf = [0u8; 64];
            let mut hinfos = [HandleInfo::invalid()];
            match self.rx.read_etc(&mut buf, &mut hinfos) {
                Err(Status::SHOULD_WAIT) | Err(Status::PEER_CLOSED) => {}
                Err(e) => panic!("{ctx}: expected empty peer channel, got err {}", e.into_raw()),
                Ok(n) => panic!("{ctx}: expected empty peer channel, got {n:?}"),
            }
        }
    }
}

pub use platform::{
    assert_replace_log, basic_info, clear_replace_log, clear_write_log, create_handles,
    is_handle_valid, new_channel_pair, reset_env,
};
