// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//sdk/vx/vx_inspect` verifying Inspect VMO Format v2
//! block layout, buddy alignment, generation counter protocol, `HealthNode`,
//! `populate_health_ok_buf`, `build_health_vmo_with_buf`, and `sync_to_vmo`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

use vx_inspect::{
    HealthNode, INSPECT_VMO_SIZE, InspectState, NodeId, READONLY_VMO_RIGHTS,
    build_health_vmo_with_buf, create_bool, create_bytes, create_frozen_vmo_from_buffer,
    create_int, create_node, create_string, create_uint, create_vmo_from_buffer, init_buffer,
    init_buffer_into, populate_health_ok_buf, remove_buffer_property, set_int, set_string,
    set_uint, sync_to_vmo,
};
use vx_zx::Status;
use vx_zx::sys::{
    ZX_ERR_BAD_HANDLE, ZX_OK, ZX_PROP_VMO_CONTENT_SIZE, ZxHandle, ZxRights, ZxStatus,
};

const MOCK_BLOCK_TYPE_NODE_VALUE: u8 = 3;
const MOCK_BLOCK_TYPE_INT_VALUE: u8 = 4;
const MOCK_BLOCK_TYPE_UINT_VALUE: u8 = 5;
const MOCK_BLOCK_TYPE_BUFFER_VALUE: u8 = 7;
const MOCK_BLOCK_TYPE_EXTENT: u8 = 8;
const MOCK_BLOCK_TYPE_BOOL_VALUE: u8 = 13;
const MOCK_BLOCK_TYPE_STRING_REF: u8 = 14;
const MOCK_FUCHSIA_INSPECT_HEALTH: &str = "fuchsia.inspect.Health";
const MOCK_HEALTH_STATUS_KEY: &str = "status";
const MOCK_HEALTH_MESSAGE_KEY: &str = "message";
const MOCK_HEALTH_START_TIMESTAMP_KEY: &str = "start_timestamp_nanos";

#[derive(Default)]
struct MockKernel {
    next_handle: ZxHandle,
    live_handles: BTreeSet<ZxHandle>,
    handle_rights: BTreeMap<ZxHandle, ZxRights>,
    vmos: BTreeMap<ZxHandle, (Vec<u8>, u64)>,
    vmo_write_log: Vec<(ZxHandle, u64, usize, u64)>,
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
        k.handle_rights.insert(handle, rights);
        unsafe { *out = handle };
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
        let gen_now = u64::from_le_bytes(data[8..16].try_into().unwrap());
        k.vmo_write_log.push((handle, offset, len, gen_now));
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

fn read_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_extent_chain(buf: &[u8], mut ext: u32, total_len: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while ext != 0 && out.len() < total_len {
        let off = (ext as usize) * 16;
        let hdr = read_u64(buf, off);
        let order = (hdr & 0xF) as usize;
        let btype = ((hdr >> 8) & 0xFF) as u8;
        assert_eq!(btype, MOCK_BLOCK_TYPE_EXTENT);
        assert_eq!(ext as usize % (1 << order), 0, "misaligned EXTENT block");
        let cap = (16 << order) - 8;
        let take = cap.min(total_len - out.len());
        out.extend_from_slice(&buf[off + 8..off + 8 + take]);
        ext = ((hdr >> 16) & 0x00FF_FFFF) as u32;
    }
    assert_eq!(out.len(), total_len);
    out
}

fn read_string_ref(buf: &[u8], idx: u32) -> String {
    let off = (idx as usize) * 16;
    let hdr = read_u64(buf, off);
    let order = (hdr & 0xF) as usize;
    let btype = ((hdr >> 8) & 0xFF) as u8;
    assert_eq!(btype, MOCK_BLOCK_TYPE_STRING_REF);
    assert_eq!(idx as usize % (1 << order), 0, "misaligned STRING_REFERENCE block");
    let next_ext = ((hdr >> 16) & 0x00FF_FFFF) as u32;
    let total_len = read_u32(buf, off + 8) as usize;
    let inline_cap = (16 << order) - 12;
    let inline_take = total_len.min(inline_cap);
    let mut bytes = buf[off + 12..off + 12 + inline_take].to_vec();
    if total_len > inline_take {
        bytes.extend_from_slice(&read_extent_chain(buf, next_ext, total_len - inline_take));
    }
    String::from_utf8(bytes).unwrap()
}

fn validate_vmo_block_partition(buf: &[u8]) {
    assert_eq!(buf.len(), INSPECT_VMO_SIZE);
    assert_eq!(&buf[0..8], &[0x01, 0x02, 0x02, 0x00, 0x49, 0x4e, 0x53, 0x50]);
    assert_eq!(read_u32(buf, 16), INSPECT_VMO_SIZE as u32);
    assert_eq!(read_u64(buf, 8) & 1, 0, "generation must be even when unlocked");

    let mut idx = 0usize;
    while idx < 256 {
        let hdr = read_u64(buf, idx * 16);
        let order = (hdr & 0xF) as usize;
        assert!(order < 8, "invalid order {order} at idx {idx}");
        let span = 1usize << order;
        assert_eq!(idx % span, 0, "block {idx} misaligned for order {order}");
        assert!(idx + span <= 256, "block {idx} overflows VMO");
        idx += span;
    }
    assert_eq!(idx, 256);
}

#[derive(Debug, PartialEq)]
enum InspVal {
    Int(i64),
    Uint(u64),
    Bool(bool),
    Str(String),
}

fn collect_children(buf: &[u8], parent: u32) -> BTreeMap<String, InspVal> {
    let mut map = BTreeMap::new();
    let mut idx = 0usize;
    while idx < 256 {
        let off = idx * 16;
        let hdr = read_u64(buf, off);
        let order = (hdr & 0xF) as usize;
        let btype = ((hdr >> 8) & 0xFF) as u8;
        let p = ((hdr >> 16) & 0x00FF_FFFF) as u32;
        let name_idx = ((hdr >> 40) & 0x00FF_FFFF) as u32;
        if p == parent {
            match btype {
                MOCK_BLOCK_TYPE_INT_VALUE => {
                    map.insert(
                        read_string_ref(buf, name_idx),
                        InspVal::Int(read_u64(buf, off + 8) as i64),
                    );
                }
                MOCK_BLOCK_TYPE_UINT_VALUE => {
                    map.insert(
                        read_string_ref(buf, name_idx),
                        InspVal::Uint(read_u64(buf, off + 8)),
                    );
                }
                MOCK_BLOCK_TYPE_BOOL_VALUE => {
                    map.insert(
                        read_string_ref(buf, name_idx),
                        InspVal::Bool(read_u64(buf, off + 8) != 0),
                    );
                }
                MOCK_BLOCK_TYPE_BUFFER_VALUE => {
                    let payload = read_u64(buf, off + 8);
                    let total_len = (payload & 0xFFFF_FFFF) as usize;
                    let ext = ((payload >> 32) & 0x0FFF_FFFF) as u32;
                    let fmt = (payload >> 60) as u8;
                    assert_eq!(fmt, 0);
                    let bytes = read_extent_chain(buf, ext, total_len);
                    map.insert(
                        read_string_ref(buf, name_idx),
                        InspVal::Str(String::from_utf8(bytes).unwrap()),
                    );
                }
                _ => {}
            }
        }
        idx += 1usize << order;
    }
    map
}

fn find_first_node(buf: &[u8]) -> Option<u32> {
    let mut idx = 2usize;
    while idx < 256 {
        let hdr = read_u64(buf, idx * 16);
        let order = (hdr & 0xF) as usize;
        let btype = ((hdr >> 8) & 0xFF) as u8;
        if btype == MOCK_BLOCK_TYPE_NODE_VALUE {
            return Some(idx as u32);
        }
        idx += 1usize << order;
    }
    None
}

#[test]
fn test_nodes_properties_long_strings_and_updates() {
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));

    let stats = ok(create_node(&mut state, &mut buf, NodeId::ROOT, "stats"));
    let i_prop = ok(create_int(&mut state, &mut buf, stats, "temp_c", -42));
    let u_prop = ok(create_uint(&mut state, &mut buf, stats, "requests", 7));
    let _b_prop = ok(create_bool(&mut state, &mut buf, stats, "ready", true));

    let long_val = "A".repeat(300);
    let s_prop = ok(create_string(&mut state, &mut buf, stats, "banner", &long_val));
    validate_vmo_block_partition(&buf);

    let kids = collect_children(&buf, stats.index());
    assert_eq!(kids.get("temp_c"), Some(&InspVal::Int(-42)));
    assert_eq!(kids.get("requests"), Some(&InspVal::Uint(7)));
    assert_eq!(kids.get("ready"), Some(&InspVal::Bool(true)));
    assert_eq!(kids.get("banner"), Some(&InspVal::Str(long_val)));
    assert_eq!(read_u64(&buf, stats.index() as usize * 16 + 8), 4);

    ok(set_int(&mut state, &mut buf, i_prop, 100));
    ok(set_uint(&mut state, &mut buf, u_prop, 999));
    ok(set_string(&mut state, &mut buf, s_prop, "short"));
    validate_vmo_block_partition(&buf);

    let kids2 = collect_children(&buf, stats.index());
    assert_eq!(kids2.get("temp_c"), Some(&InspVal::Int(100)));
    assert_eq!(kids2.get("requests"), Some(&InspVal::Uint(999)));
    assert_eq!(kids2.get("banner"), Some(&InspVal::Str("short".into())));
}

#[test]
fn test_health_node_lifecycle_matches_upstream() {
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));

    let mut health = ok(HealthNode::create(&mut state, &mut buf, NodeId::ROOT, 42));
    validate_vmo_block_partition(&buf);

    let node_hdr = read_u64(&buf, health.node().index() as usize * 16);
    let name_idx = ((node_hdr >> 40) & 0x00FF_FFFF) as u32;
    assert_eq!(read_string_ref(&buf, name_idx), MOCK_FUCHSIA_INSPECT_HEALTH);

    let m0 = collect_children(&buf, health.node().index());
    assert_eq!(m0.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("STARTING_UP".into())));
    assert_eq!(m0.get(MOCK_HEALTH_START_TIMESTAMP_KEY), Some(&InspVal::Int(42)));
    assert_eq!(m0.get(MOCK_HEALTH_MESSAGE_KEY), None);

    ok(health.set_ok(&mut state, &mut buf));
    let m1 = collect_children(&buf, health.node().index());
    assert_eq!(m1.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("OK".into())));
    assert_eq!(m1.get(MOCK_HEALTH_MESSAGE_KEY), None);

    ok(health.set_unhealthy(&mut state, &mut buf, "Bad state"));
    let m2 = collect_children(&buf, health.node().index());
    assert_eq!(m2.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("UNHEALTHY".into())));
    assert_eq!(m2.get(MOCK_HEALTH_MESSAGE_KEY), Some(&InspVal::Str("Bad state".into())));

    ok(health.set_unhealthy(&mut state, &mut buf, "Another bad state"));
    let m3 = collect_children(&buf, health.node().index());
    assert_eq!(m3.get(MOCK_HEALTH_MESSAGE_KEY), Some(&InspVal::Str("Another bad state".into())));

    ok(health.set_ok(&mut state, &mut buf));
    validate_vmo_block_partition(&buf);
    let m4 = collect_children(&buf, health.node().index());
    assert_eq!(m4.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("OK".into())));
    assert_eq!(m4.get(MOCK_HEALTH_MESSAGE_KEY), None);
    assert_eq!(read_u64(&buf, health.node().index() as usize * 16 + 8), 2);
}

#[test]
fn test_populate_and_build_health_ok_vmo() {
    reset_kernel();
    let mut buf = [0x55u8; INSPECT_VMO_SIZE];
    ok(populate_health_ok_buf(&mut buf, 123_456));
    validate_vmo_block_partition(&buf);
    let h_idx = find_first_node(&buf).expect("Health node expected");
    let props = collect_children(&buf, h_idx);
    assert_eq!(props.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("OK".into())));
    assert_eq!(props.get(MOCK_HEALTH_START_TIMESTAMP_KEY), Some(&InspVal::Int(123_456)));

    let vmo = ok(build_health_vmo_with_buf(&mut buf, 654_321));
    let vmo_raw = vmo.raw_handle();
    with_kernel(|k| {
        let (vmo_bytes, csz) = &k.vmos[&vmo_raw];
        assert_eq!(*csz, INSPECT_VMO_SIZE as u64);
        validate_vmo_block_partition(vmo_bytes);
        let h_idx = find_first_node(vmo_bytes).expect("Health node expected");
        let props = collect_children(vmo_bytes, h_idx);
        assert_eq!(props.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("OK".into())));
        assert_eq!(props.get(MOCK_HEALTH_START_TIMESTAMP_KEY), Some(&InspVal::Int(654_321)));
    });
    drop(vmo);
    with_kernel(|k| assert!(k.live_handles.is_empty(), "VMO leaked"));
}

#[test]
fn test_atomic_sync_to_vmo_generation_lock_order() {
    reset_kernel();
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));
    let vmo = ok(create_vmo_from_buffer(&buf));
    let _ = ok(create_uint(&mut state, &mut buf, NodeId::ROOT, "hits", 123));
    let gen_before = read_u64(&buf, 8);
    assert_eq!(gen_before & 1, 0);

    with_kernel(|k| k.vmo_write_log.clear());
    ok(sync_to_vmo(&mut buf, &vmo));
    let gen_after = read_u64(&buf, 8);
    assert_eq!(gen_after, gen_before + 2);

    with_kernel(|k| {
        assert_eq!(k.vmo_write_log.len(), 4);
        assert_eq!(k.vmo_write_log[0].1, 8);
        assert_eq!(k.vmo_write_log[0].3, gen_before + 1);
        assert_eq!(k.vmo_write_log[1].1, 0);
        assert_eq!(k.vmo_write_log[1].3, gen_before + 1);
        assert_eq!(k.vmo_write_log[2].1, 16);
        assert_eq!(k.vmo_write_log[2].2, INSPECT_VMO_SIZE - 16);
        assert_eq!(k.vmo_write_log[2].3, gen_before + 1);
        assert_eq!(k.vmo_write_log[3].1, 8);
        assert_eq!(k.vmo_write_log[3].3, gen_before + 2);
    });
    drop(vmo);
    with_kernel(|k| assert!(k.live_handles.is_empty()));
}

#[test]
fn test_inspect_state_opaque_lifecycle_and_init_buffer_into() {
    let mut state = InspectState::empty();
    assert!(!state.is_locked());

    let mut buf = [0xAAu8; INSPECT_VMO_SIZE];
    ok(init_buffer_into(&mut buf, &mut state));
    assert!(!state.is_locked());
    validate_vmo_block_partition(&buf);

    let n = ok(create_node(&mut state, &mut buf, NodeId::ROOT, "opaque"));
    let _ = ok(create_uint(&mut state, &mut buf, n, "v", 7));
    validate_vmo_block_partition(&buf);

    state.init_empty();
    assert!(!state.is_locked());
}

#[test]
fn test_frozen_vmo_rights_block_validation_and_health_failure_atomicity() {
    reset_kernel();
    let mut buf = [0u8; INSPECT_VMO_SIZE];
    let mut state = ok(init_buffer(&mut buf));

    // Short buffer rejected with INVALID_ARGS without touching lock state.
    let mut short = [0u8; 64];
    assert!(create_int(&mut state, &mut short, NodeId::ROOT, "x", 1) == Err(Status::INVALID_ARGS));
    assert!(!state.is_locked());

    // `create_bytes`, update, remove, and double-remove (`BAD_STATE`).
    let bp = ok(create_bytes(&mut state, &mut buf, NodeId::ROOT, "raw", b"\x01\x02\x03"));
    let empty_s = ok(create_string(&mut state, &mut buf, NodeId::ROOT, "empty", ""));
    ok(remove_buffer_property(&mut state, &mut buf, bp));
    assert!(remove_buffer_property(&mut state, &mut buf, bp) == Err(Status::BAD_STATE));
    assert!(set_string(&mut state, &mut buf, bp, "stale") == Err(Status::BAD_STATE));
    ok(remove_buffer_property(&mut state, &mut buf, empty_s));

    // `HealthNode::set_starting_up` and `set_unhealthy` rollback/ordering on NO_MEMORY.
    let mut health = ok(HealthNode::create(&mut state, &mut buf, NodeId::ROOT, 42));
    ok(health.set_ok(&mut state, &mut buf));
    ok(health.set_starting_up(&mut state, &mut buf));
    ok(health.set_ok(&mut state, &mut buf));
    let huge_msg = "x".repeat(INSPECT_VMO_SIZE);
    assert!(health.set_unhealthy(&mut state, &mut buf, &huge_msg) == Err(Status::NO_MEMORY));
    let h_idx = find_first_node(&buf).expect("Health node");
    let props = collect_children(&buf, h_idx);
    assert_eq!(props.get(MOCK_HEALTH_STATUS_KEY), Some(&InspVal::Str("OK".into())));
    assert!(!props.contains_key(MOCK_HEALTH_MESSAGE_KEY));

    // `create_frozen_vmo_from_buffer` restricts handle rights to `READONLY_VMO_RIGHTS`.
    let frozen = ok(create_frozen_vmo_from_buffer(&buf));
    let frozen_raw = frozen.raw_handle();
    with_kernel(|k| {
        assert_eq!(k.handle_rights.get(&frozen_raw), Some(&READONLY_VMO_RIGHTS.bits()));
        let (bytes, _) = &k.vmos[&frozen_raw];
        assert_eq!(read_u64(bytes, 8), u64::MAX - 1);
    });
    drop(frozen);

    // Odd generation count rejected by `create_vmo_from_buffer` and `create_frozen_vmo_from_buffer`.
    buf[8..16].copy_from_slice(&3u64.to_le_bytes());
    assert!(create_vmo_from_buffer(&buf).err() == Some(Status::BAD_STATE));
    assert!(create_frozen_vmo_from_buffer(&buf).err() == Some(Status::BAD_STATE));
    with_kernel(|k| assert!(k.live_handles.is_empty()));
}
