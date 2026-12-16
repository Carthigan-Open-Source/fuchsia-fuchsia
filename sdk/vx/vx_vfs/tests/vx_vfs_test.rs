// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Native host unit tests for `//sdk/vx/vx_vfs` covering canonical path
//! validation, channel rights enforcement, `fuchsia.io/Directory.Open`
//! decoding (`decode_open`), and `read_open` RAII handle hygiene.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use fidl_fuchsia_io::{DIRECTORY_OPEN_ORDINAL, Flags, MAX_NAME_LENGTH, MAX_PATH_LENGTH};
use vx_fidl_wire::{FIDL_ALLOC_PRESENT, FIDL_HANDLE_PRESENT, FIDL_HEADER_SIZE, write_header};
use vx_vfs::{
    ReadOpen, ReadOpenStatus, VfsOpen, check_channel_rights, decode_open, is_valid_canonical_path,
    read_open, read_open_into,
};
use vx_zx::sys::{
    ZX_ERR_BAD_HANDLE, ZX_ERR_PEER_CLOSED, ZX_ERR_SHOULD_WAIT, ZX_HANDLE_INVALID, ZX_OK, ZxHandle,
    ZxHandleInfo, ZxStatus,
};
use vx_zx::{
    Channel, HandleInfo, NullableHandle, ObjectType, Rights, Status, ZX_CHANNEL_READ_MAY_DISCARD,
};

const REQUIRED_CHANNEL_RIGHTS: Rights = Rights::READ.union(Rights::WRITE).union(Rights::WAIT);

#[derive(Clone)]
struct QueuedMsg {
    bytes: Vec<u8>,
    handles: Vec<ZxHandleInfo>,
}

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live: BTreeMap<ZxHandle, bool>,
    closed: Vec<ZxHandle>,
    queued_reads: BTreeMap<ZxHandle, VecDeque<Result<QueuedMsg, ZxStatus>>>,
}

impl MockKernel {
    fn reset(&mut self) {
        *self = Self::default();
        self.next_handle = 100;
    }

    fn alloc(&mut self) -> ZxHandle {
        let h = self.next_handle;
        self.next_handle += 1;
        self.live.insert(h, true);
        h
    }

    fn close_raw(&mut self, handle: ZxHandle) -> ZxStatus {
        if handle == ZX_HANDLE_INVALID {
            return ZX_OK;
        }
        self.closed.push(handle);
        match self.live.remove(&handle) {
            Some(_) => ZX_OK,
            None => ZX_ERR_BAD_HANDLE,
        }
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
    _rights: u32,
    out: *mut ZxHandle,
) -> ZxStatus {
    with_kernel(|k| {
        if k.live.remove(&handle).is_none() {
            return ZX_ERR_BAD_HANDLE;
        }
        let new_h = k.alloc();
        if !out.is_null() {
            unsafe { *out = new_h };
        }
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
        if !k.live.contains_key(&handle) {
            return ZX_ERR_BAD_HANDLE;
        }
        let Some(entry) = k.queued_reads.get_mut(&handle).and_then(VecDeque::pop_front) else {
            return ZX_ERR_SHOULD_WAIT;
        };
        let msg = match entry {
            Ok(m) => m,
            Err(st) => return st,
        };
        if !actual_bytes.is_null() {
            unsafe { *actual_bytes = msg.bytes.len() as u32 };
        }
        if !actual_handles.is_null() {
            unsafe { *actual_handles = msg.handles.len() as u32 };
        }
        if msg.bytes.len() > num_bytes as usize || msg.handles.len() > num_handles as usize {
            if (options & ZX_CHANNEL_READ_MAY_DISCARD) != 0 {
                for h in msg.handles {
                    if h.handle != handle {
                        k.close_raw(h.handle);
                    }
                }
            }
            return Status::BUFFER_TOO_SMALL.into_raw();
        }
        if !msg.bytes.is_empty() && !bytes.is_null() {
            unsafe { core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len()) };
        }
        if !msg.handles.is_empty() && !handles.is_null() {
            unsafe {
                core::ptr::copy_nonoverlapping(msg.handles.as_ptr(), handles, msg.handles.len());
            }
        }
        ZX_OK
    })
}

fn encode_directory_open(path: &[u8], flags: u64, ordinal: u64, handle_present: u32) -> Vec<u8> {
    let padded_path = (path.len() + 7) & !7;
    let total = FIDL_HEADER_SIZE + 48 + padded_path;
    let mut buf = vec![0u8; total];
    assert!(write_header(&mut buf, 0, ordinal, true));

    let body = &mut buf[FIDL_HEADER_SIZE..FIDL_HEADER_SIZE + 48];
    body[0..8].copy_from_slice(&(path.len() as u64).to_le_bytes());
    body[8..16].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    body[16..24].copy_from_slice(&flags.to_le_bytes());
    body[24..32].copy_from_slice(&0u64.to_le_bytes());
    body[32..40].copy_from_slice(&FIDL_ALLOC_PRESENT.to_le_bytes());
    body[40..44].copy_from_slice(&handle_present.to_le_bytes());
    body[44..48].copy_from_slice(&0u32.to_le_bytes());

    buf[FIDL_HEADER_SIZE + 48..FIDL_HEADER_SIZE + 48 + path.len()].copy_from_slice(path);
    buf
}

fn make_handle_info(raw: ZxHandle, object_type: ObjectType, rights: Rights) -> HandleInfo {
    let handle = unsafe { NullableHandle::from_raw(raw) };
    HandleInfo::new(handle, object_type, rights)
}

#[test]
fn canonical_path_accepts_valid_paths() {
    assert!(is_valid_canonical_path(b"a"));
    assert!(is_valid_canonical_path(b"svc/fuchsia.examples.Echo"));
    assert!(is_valid_canonical_path(b"a/b/c/d"));
    assert!(is_valid_canonical_path(b".hidden"));
    assert!(is_valid_canonical_path(b"..hidden"));
    assert!(is_valid_canonical_path(b"..."));
    assert!(is_valid_canonical_path(b"svc/a.b/c..d/..."));
    assert!(is_valid_canonical_path("svc/héllo/日本語".as_bytes()));

    let max_seg = vec![b'x'; MAX_NAME_LENGTH as usize];
    assert!(is_valid_canonical_path(&max_seg));

    let mut max_path = Vec::with_capacity(MAX_PATH_LENGTH as usize);
    while max_path.len() < MAX_PATH_LENGTH as usize {
        if !max_path.is_empty() {
            max_path.push(b'/');
        }
        let rem = MAX_PATH_LENGTH as usize - max_path.len();
        let seg = rem.min(MAX_NAME_LENGTH as usize);
        max_path.extend(std::iter::repeat_n(b'a', seg));
    }
    assert_eq!(max_path.len(), MAX_PATH_LENGTH as usize);
    assert!(is_valid_canonical_path(&max_path));
}

#[test]
fn canonical_path_rejects_invalid_paths() {
    for bad in [
        &b""[..],
        b"/",
        b"/svc/foo",
        b"svc/foo/",
        b"svc//foo",
        b".",
        b"..",
        b"./foo",
        b"../foo",
        b"svc/.",
        b"svc/..",
        b"svc/./foo",
        b"svc/../foo",
        b"\0",
        b"svc/foo\0bar",
    ] {
        assert!(!is_valid_canonical_path(bad), "expected invalid path: {:?}", bad);
    }

    let long_seg = vec![b'x'; MAX_NAME_LENGTH as usize + 1];
    assert!(!is_valid_canonical_path(&long_seg));

    let mut over_max = Vec::with_capacity(MAX_PATH_LENGTH as usize + 1);
    while over_max.len() < MAX_PATH_LENGTH as usize + 1 {
        if !over_max.is_empty() {
            over_max.push(b'/');
        }
        let rem = (MAX_PATH_LENGTH as usize + 1) - over_max.len();
        let seg = rem.min(MAX_NAME_LENGTH as usize);
        over_max.extend(std::iter::repeat_n(b'b', seg));
    }
    assert!(!is_valid_canonical_path(&over_max));

    assert!(!is_valid_canonical_path(&[0xff]));
    assert!(!is_valid_canonical_path(&[b's', b'v', b'c', b'/', 0xc0, 0xaf]));
    assert!(!is_valid_canonical_path(&[b'a', 0xe2, 0x82]));
    assert!(!is_valid_canonical_path(&[0xed, 0xa0, 0x80]));
}

#[test]
fn check_channel_rights_enforces_type_and_bitmask() {
    assert!(check_channel_rights(
        ObjectType::CHANNEL,
        REQUIRED_CHANNEL_RIGHTS,
        REQUIRED_CHANNEL_RIGHTS,
    ));
    assert!(check_channel_rights(
        ObjectType::CHANNEL,
        REQUIRED_CHANNEL_RIGHTS.union(Rights::TRANSFER).union(Rights::DUPLICATE),
        REQUIRED_CHANNEL_RIGHTS,
    ));
    assert!(check_channel_rights(ObjectType::CHANNEL, Rights::NONE, Rights::NONE));

    for missing in [
        Rights::READ.union(Rights::WRITE),
        Rights::READ.union(Rights::WAIT),
        Rights::WRITE.union(Rights::WAIT),
    ] {
        assert!(!check_channel_rights(ObjectType::CHANNEL, missing, REQUIRED_CHANNEL_RIGHTS));
    }

    for ty in [
        ObjectType::NONE,
        ObjectType::VMO,
        ObjectType::PORT,
        ObjectType::EVENTPAIR,
        ObjectType::SOCKET,
    ] {
        assert!(!check_channel_rights(ty, REQUIRED_CHANNEL_RIGHTS, REQUIRED_CHANNEL_RIGHTS));
        assert!(!check_channel_rights(ty, Rights::NONE, Rights::NONE));
    }
}

#[test]
fn decode_open_valid_request_transfers_handle_ownership() {
    with_kernel(|k| k.reset());
    let raw = with_kernel(|k| k.alloc());
    let msg = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    let rights = REQUIRED_CHANNEL_RIGHTS.union(Rights::TRANSFER);
    let mut handles = [make_handle_info(raw, ObjectType::CHANNEL, rights)];

    {
        let open = decode_open(&msg, &mut handles, REQUIRED_CHANNEL_RIGHTS)
            .expect("valid Directory.Open must decode");
        assert_eq!(open.path(), b"svc/fuchsia.examples.Echo");
        assert!(open.flags() == Flags::PROTOCOL_SERVICE);
        assert_eq!(open.object().raw_handle(), raw);
        assert!(open.rights() == rights);
        assert!(with_kernel(|k| k.live.contains_key(&raw)));
    }
    assert!(handles[0].is_invalid(), "handle must be moved out of HandleInfo");

    drop(handles);
    with_kernel(|k| {
        assert!(k.live.is_empty());
        assert_eq!(k.closed, vec![raw]);
    });
}

#[test]
fn decode_open_rejects_bad_handle_counts_types_and_rights_without_leaking() {
    with_kernel(|k| k.reset());
    let msg = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        0,
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );

    let mut empty: [HandleInfo; 0] = [];
    assert!(decode_open(&msg, &mut empty, REQUIRED_CHANNEL_RIGHTS).is_none());

    let h1 = with_kernel(|k| k.alloc());
    let h2 = with_kernel(|k| k.alloc());
    {
        let mut two = [
            make_handle_info(h1, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS),
            make_handle_info(h2, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS),
        ];
        assert!(decode_open(&msg, &mut two, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| {
        assert!(k.live.is_empty());
        assert_eq!(k.closed, vec![h1, h2]);
    });

    with_kernel(|k| k.reset());
    let h_vmo = with_kernel(|k| k.alloc());
    {
        let mut handles = [make_handle_info(h_vmo, ObjectType::VMO, REQUIRED_CHANNEL_RIGHTS)];
        assert!(decode_open(&msg, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| assert!(k.live.is_empty()));

    with_kernel(|k| k.reset());
    let h_ro = with_kernel(|k| k.alloc());
    {
        let mut handles = [make_handle_info(h_ro, ObjectType::CHANNEL, Rights::READ)];
        assert!(decode_open(&msg, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| assert!(k.live.is_empty()));
}

#[test]
fn decode_open_rejects_send_representation_bad_paths_and_malformed_wire() {
    with_kernel(|k| k.reset());
    let h_repr = with_kernel(|k| k.alloc());
    let msg_repr = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::FLAG_SEND_REPRESENTATION.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    {
        let mut handles = [make_handle_info(h_repr, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS)];
        assert!(decode_open(&msg_repr, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| assert!(k.live.is_empty()));

    for bad_path in [&b""[..], b"/svc/Echo", b"svc/../Echo", b"svc/a//b"] {
        with_kernel(|k| k.reset());
        let h = with_kernel(|k| k.alloc());
        let msg = encode_directory_open(bad_path, 0, DIRECTORY_OPEN_ORDINAL, FIDL_HANDLE_PRESENT);
        {
            let mut handles = [make_handle_info(h, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS)];
            assert!(decode_open(&msg, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
        }
        with_kernel(|k| assert!(k.live.is_empty()));
    }

    with_kernel(|k| k.reset());
    let h_ord = with_kernel(|k| k.alloc());
    let msg_ord = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        0,
        DIRECTORY_OPEN_ORDINAL ^ 1,
        FIDL_HANDLE_PRESENT,
    );
    {
        let mut handles = [make_handle_info(h_ord, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS)];
        assert!(decode_open(&msg_ord, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| assert!(k.live.is_empty()));

    with_kernel(|k| k.reset());
    let h_trunc = with_kernel(|k| k.alloc());
    {
        let mut handles = [make_handle_info(h_trunc, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS)];
        #[repr(C, align(8))]
        struct Aligned8([u8; 8]);
        let aligned_trunc = Aligned8([0u8; 8]);
        assert!(decode_open(&aligned_trunc.0, &mut handles, REQUIRED_CHANNEL_RIGHTS).is_none());
    }
    with_kernel(|k| assert!(k.live.is_empty()));

    with_kernel(|k| k.reset());
    let msg_valid = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        0,
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    let mut invalid_handles =
        [make_handle_info(ZX_HANDLE_INVALID, ObjectType::CHANNEL, REQUIRED_CHANNEL_RIGHTS)];
    assert!(decode_open(&msg_valid, &mut invalid_handles, REQUIRED_CHANNEL_RIGHTS).is_none());
}

#[test]
fn read_open_handles_valid_retry_errors_and_forged_self_alias() {
    #[repr(C, align(8))]
    struct Aligned([u8; 256]);
    let mut buf = Aligned([0u8; 256]);

    with_kernel(|k| k.reset());

    // Invalid handle -> Closed(BAD_HANDLE).
    match read_open(&Channel::invalid(), &mut buf.0, REQUIRED_CHANNEL_RIGHTS) {
        ReadOpen::Closed(st) => assert!(st == Status::BAD_HANDLE),
        _ => panic!("expected Closed(BAD_HANDLE)"),
    }

    let h_dir = with_kernel(|k| k.alloc());
    let dir = unsafe { Channel::from_raw(h_dir) };

    // Unaligned `msg_buf` -> Closed(INVALID_ARGS) without popping queued message.
    let h_keep = with_kernel(|k| k.alloc());
    let msg_keep = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: msg_keep.clone(),
            handles: vec![ZxHandleInfo {
                handle: h_keep,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                unused: 0,
            }],
        }));
    });
    match read_open(&dir, &mut buf.0[1..], REQUIRED_CHANNEL_RIGHTS) {
        ReadOpen::Closed(st) => assert!(st == Status::INVALID_ARGS),
        _ => panic!("expected Closed(INVALID_ARGS)"),
    }
    with_kernel(|k| {
        assert_eq!(k.queued_reads.get(&h_dir).map(VecDeque::len), Some(1));
        assert!(k.live.contains_key(&h_keep));
    });
    // Now read with aligned buffer -> succeeds and yields `h_keep`.
    match read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS) {
        ReadOpen::Opened(open) => assert_eq!(open.object_raw_handle(), h_keep),
        _ => panic!("expected Opened after aligned retry"),
    }
    with_kernel(|k| assert!(!k.live.contains_key(&h_keep)));

    // 0 handles on Open -> Closed(INVALID_ARGS); 2 handles -> discarded (`BUFFER_TOO_SMALL`) -> Closed(BUFFER_TOO_SMALL), both closed.
    with_kernel(|k| {
        k.queued_reads
            .entry(h_dir)
            .or_default()
            .push_back(Ok(QueuedMsg { bytes: msg_keep.clone(), handles: vec![] }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::INVALID_ARGS
    ));
    let h_a = with_kernel(|k| k.alloc());
    let h_b = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: msg_keep,
            handles: vec![
                ZxHandleInfo {
                    handle: h_a,
                    ty: ObjectType::CHANNEL.into_raw(),
                    rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                    unused: 0,
                },
                ZxHandleInfo {
                    handle: h_b,
                    ty: ObjectType::CHANNEL.into_raw(),
                    rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                    unused: 0,
                },
            ],
        }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::BUFFER_TOO_SMALL
    ));
    with_kernel(|k| {
        assert!(!k.live.contains_key(&h_a));
        assert!(!k.live.contains_key(&h_b));
    });

    // Non-Open two-way request (e.g. Query/GetAttributes/ReadDirents) -> Closed(NOT_SUPPORTED)
    // so callers close the directory instead of hanging the client.
    let mut query_msg = vec![0u8; 16];
    query_msg[0..4].copy_from_slice(&1u32.to_le_bytes()); // non-zero txid
    query_msg[8..16].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
    with_kernel(|k| {
        k.queued_reads
            .entry(h_dir)
            .or_default()
            .push_back(Ok(QueuedMsg { bytes: query_msg, handles: vec![] }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::NOT_SUPPORTED
    ));

    // One-way (txid == 0) non-Open ordinal -> Closed(NOT_SUPPORTED) (pins the ordinal check).
    let mut one_way_other = vec![0u8; 16];
    one_way_other[8..16].copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
    with_kernel(|k| {
        k.queued_reads
            .entry(h_dir)
            .or_default()
            .push_back(Ok(QueuedMsg { bytes: one_way_other, handles: vec![] }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::NOT_SUPPORTED
    ));

    // Two-way (txid != 0) with DIRECTORY_OPEN_ORDINAL -> Closed(NOT_SUPPORTED), handle closed
    // (pins the txid == 0 check).
    let h_twoway = with_kernel(|k| k.alloc());
    let mut two_way_open = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    two_way_open[0..4].copy_from_slice(&1u32.to_le_bytes());
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: two_way_open,
            handles: vec![ZxHandleInfo {
                handle: h_twoway,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                unused: 0,
            }],
        }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::NOT_SUPPORTED
    ));
    with_kernel(|k| assert!(!k.live.contains_key(&h_twoway)));

    // Empty queue -> SHOULD_WAIT -> Retry.
    assert!(matches!(read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS), ReadOpen::Retry));

    // Valid open -> Opened.
    let h_obj = with_kernel(|k| k.alloc());
    let msg = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: msg.clone(),
            handles: vec![ZxHandleInfo {
                handle: h_obj,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                unused: 0,
            }],
        }));
    });
    match read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS) {
        ReadOpen::Opened(open) => {
            assert_eq!(open.path(), b"svc/fuchsia.examples.Echo");
            assert!(open.flags() == Flags::PROTOCOL_SERVICE);
            assert_eq!(open.object_raw_handle(), h_obj);
        }
        _ => panic!("expected Opened"),
    }
    with_kernel(|k| assert!(!k.live.contains_key(&h_obj)));

    // Oversized message -> BUFFER_TOO_SMALL discarded -> Closed(BUFFER_TOO_SMALL), handle closed.
    let h_big = with_kernel(|k| k.alloc());
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: msg,
            handles: vec![ZxHandleInfo {
                handle: h_big,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                unused: 0,
            }],
        }));
    });
    assert!(matches!(
        read_open(&dir, &mut buf.0[..16], REQUIRED_CHANNEL_RIGHTS),
        ReadOpen::Closed(st) if st == Status::BUFFER_TOO_SMALL
    ));
    with_kernel(|k| assert!(!k.live.contains_key(&h_big)));

    // Forged self-alias -> Retry without closing `dir`.
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Ok(QueuedMsg {
            bytes: vec![0u8; 64],
            handles: vec![ZxHandleInfo {
                handle: h_dir,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: REQUIRED_CHANNEL_RIGHTS.bits(),
                unused: 0,
            }],
        }));
    });
    assert!(matches!(read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS), ReadOpen::Retry));
    with_kernel(|k| assert!(k.live.contains_key(&h_dir)));

    // PEER_CLOSED -> Closed(PEER_CLOSED).
    with_kernel(|k| {
        k.queued_reads.entry(h_dir).or_default().push_back(Err(ZX_ERR_PEER_CLOSED));
    });
    match read_open(&dir, &mut buf.0, REQUIRED_CHANNEL_RIGHTS) {
        ReadOpen::Closed(st) => assert!(st == Status::PEER_CLOSED),
        _ => panic!("expected Closed(PEER_CLOSED)"),
    }

    drop(dir);
    with_kernel(|k| assert!(k.live.is_empty()));
}

#[test]
fn vfs_open_opaque_layout_accessors_and_drop_are_leak_free() {
    assert_eq!(core::mem::size_of::<VfsOpen<'_>>(), 32);
    assert_eq!(core::mem::align_of::<VfsOpen<'_>>(), 8);
    assert_eq!(core::mem::size_of::<Option<VfsOpen<'_>>>(), 32);

    with_kernel(|k| k.reset());
    let mut empty = VfsOpen::empty();
    assert!(empty.path().is_empty());
    assert!(empty.flags() == Flags::EMPTY);
    assert!(empty.rights() == Rights::NONE);
    assert!(empty.object().is_invalid());
    assert_eq!(empty.object_raw_handle(), ZX_HANDLE_INVALID);
    empty.init_empty();
    empty.init_empty();
    drop(empty);
    with_kernel(|k| assert!(k.live.is_empty() && k.closed.is_empty()));

    let raw1 = with_kernel(|k| k.alloc());
    let msg = encode_directory_open(
        b"svc/fuchsia.examples.Echo",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    let rights = REQUIRED_CHANNEL_RIGHTS.union(Rights::TRANSFER);
    let mut handles1 = [make_handle_info(raw1, ObjectType::CHANNEL, rights)];
    {
        let mut open = decode_open(&msg, &mut handles1, REQUIRED_CHANNEL_RIGHTS).unwrap();
        assert!(open.flags() == Flags::PROTOCOL_SERVICE);
        open.init_empty();
        assert!(open.flags() == Flags::EMPTY);
        open.init_empty();
    }
    drop(handles1);
    with_kernel(|k| assert!(k.live.is_empty() && k.closed == vec![raw1]));

    with_kernel(|k| k.reset());
    let raw2 = with_kernel(|k| k.alloc());
    let mut handles2 = [make_handle_info(raw2, ObjectType::CHANNEL, rights)];
    {
        let mut open = decode_open(&msg, &mut handles2, REQUIRED_CHANNEL_RIGHTS).unwrap();
        let taken = open.take_object();
        assert_eq!(taken.raw_handle(), raw2);
        drop(open);
        assert!(with_kernel(|k| k.live.contains_key(&raw2)));
        drop(taken);
    }
    drop(handles2);
    with_kernel(|k| assert!(k.live.is_empty() && k.closed == vec![raw2]));

    with_kernel(|k| k.reset());
    let raw3 = with_kernel(|k| k.alloc());
    let mut handles3 = [make_handle_info(raw3, ObjectType::CHANNEL, rights)];
    {
        let open = decode_open(&msg, &mut handles3, REQUIRED_CHANNEL_RIGHTS).unwrap();
        let ch = open.into_object();
        assert_eq!(ch.raw_handle(), raw3);
        drop(ch);
    }
    drop(handles3);
    with_kernel(|k| assert!(k.live.is_empty() && k.closed == vec![raw3]));
}

#[test]
fn read_open_into_populates_opened_and_resets_stale_out_on_retry_and_closed() {
    with_kernel(|k| k.reset());
    let h_dir = with_kernel(|k| k.alloc());
    let dir = Channel::from(unsafe { NullableHandle::from_raw(h_dir) });

    #[repr(C, align(8))]
    struct Aligned256([u8; 256]);
    let mut buf1 = Aligned256([0u8; 256]);
    let mut buf2 = Aligned256([0u8; 256]);
    let mut buf3 = Aligned256([0u8; 256]);
    let mut buf4 = Aligned256([0u8; 256]);

    let h_obj1 = with_kernel(|k| k.alloc());
    let h_obj2 = with_kernel(|k| k.alloc());
    let rights = REQUIRED_CHANNEL_RIGHTS.union(Rights::TRANSFER);
    let msg1 = encode_directory_open(
        b"svc/first.Protocol",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    let msg2 = encode_directory_open(
        b"svc/second.Protocol",
        Flags::PROTOCOL_SERVICE.bits(),
        DIRECTORY_OPEN_ORDINAL,
        FIDL_HANDLE_PRESENT,
    );
    with_kernel(|k| {
        let q = k.queued_reads.entry(h_dir).or_default();
        q.push_back(Ok(QueuedMsg {
            bytes: msg1,
            handles: vec![ZxHandleInfo {
                handle: h_obj1,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: rights.bits(),
                unused: 0,
            }],
        }));
        q.push_back(Err(ZX_ERR_SHOULD_WAIT));
        q.push_back(Ok(QueuedMsg {
            bytes: msg2,
            handles: vec![ZxHandleInfo {
                handle: h_obj2,
                ty: ObjectType::CHANNEL.into_raw(),
                rights: rights.bits(),
                unused: 0,
            }],
        }));
        q.push_back(Err(ZX_ERR_PEER_CLOSED));
    });

    {
        let mut out = VfsOpen::empty();
        assert!(
            read_open_into(&dir, &mut buf1.0, REQUIRED_CHANNEL_RIGHTS, &mut out)
                == ReadOpenStatus::Opened
        );
        assert_eq!(out.path(), b"svc/first.Protocol");
        assert!(out.flags() == Flags::PROTOCOL_SERVICE);
        assert!(out.rights() == rights);
        assert_eq!(out.object_raw_handle(), h_obj1);

        // Retry resets stale `out` and closes `h_obj1`.
        assert!(
            read_open_into(&dir, &mut buf2.0, REQUIRED_CHANNEL_RIGHTS, &mut out)
                == ReadOpenStatus::Retry
        );
        assert!(out.path().is_empty());
        assert!(out.flags() == Flags::EMPTY);
        assert!(out.rights() == Rights::NONE);
        assert!(out.object().is_invalid());
        with_kernel(|k| assert!(!k.live.contains_key(&h_obj1)));

        // Re-populate `out`, then verify Closed resets stale `out` and closes `h_obj2`.
        assert!(
            read_open_into(&dir, &mut buf3.0, REQUIRED_CHANNEL_RIGHTS, &mut out)
                == ReadOpenStatus::Opened
        );
        assert_eq!(out.path(), b"svc/second.Protocol");
        assert_eq!(out.object_raw_handle(), h_obj2);

        assert!(
            read_open_into(&dir, &mut buf4.0, REQUIRED_CHANNEL_RIGHTS, &mut out)
                == ReadOpenStatus::Closed(Status::PEER_CLOSED)
        );
        assert!(out.path().is_empty());
        assert!(out.flags() == Flags::EMPTY);
        assert!(out.rights() == Rights::NONE);
        assert!(out.object().is_invalid());
        with_kernel(|k| assert!(!k.live.contains_key(&h_obj2)));
    }

    drop(dir);
    with_kernel(|k| {
        assert!(k.live.is_empty());
        assert_eq!(k.closed, vec![h_obj1, h_obj2, h_dir]);
    });
}
