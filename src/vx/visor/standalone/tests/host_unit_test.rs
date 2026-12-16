// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Comprehensive host unit & end-to-end integration tests for
//! `//src/vx/visor/standalone` + `//sdk/vx/vx_runtime` +
//! `//src/vx/visor/heap` + `//src/vx/visor/abi`.
//!
//! Mocks Zircon channel, VMO, VMAR (including `zx_vmar_allocate`,
//! `zx_vmar_destroy`, `zx_handle_duplicate`), and `zx_process_exit` syscalls
//! with strict handle/mapping leak detection to prove `HandleLinear` teardown.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ptr::null_mut;

use visor_abi::{
    FiberId, ProgramId, TenantId, VisorContext, VisorMode, current_context, set_current_context,
};
use visor_heap::{__vx_alloc, __vx_dealloc, __vx_hash_seed};
use visor_standalone::abi_exports::teardown_current_standalone;
use visor_standalone::{
    __vx_exit, __vx_take_namespace_dir, __vx_take_startup_handle, BOOTSTRAP_BUF_CAP,
    GUARDED_SHADOW_CALL_STACK_BYTES, MAX_NS_ENTRIES, RelocError, StandaloneConfig, StandaloneError,
    StandaloneRuntime, find_relro_range, runtime_region_bytes,
};
use vx_processargs::{
    PA_DIRECTORY_REQUEST, PA_LIFECYCLE, PA_NS_DIR, PA_USER0, PA_VMAR_ROOT, PA_VMO_COMPONENT_CONFIG,
    ZX_PROCARGS_HEADER_SIZE, ZX_PROCARGS_PROTOCOL, ZX_PROCARGS_VERSION, pa_hnd,
};
use vx_runtime::{HandleInfo, HandleType, take_namespace_dir, take_startup_handle};
use vx_types::{
    ZX_ERR_BAD_HANDLE, ZX_ERR_BAD_STATE, ZX_ERR_BUFFER_TOO_SMALL, ZX_ERR_INVALID_ARGS,
    ZX_ERR_NO_MEMORY, ZX_ERR_SHOULD_WAIT, ZX_HANDLE_INVALID, ZX_OK, ZX_VM_CAN_MAP_SPECIFIC,
    ZX_VM_COMPACT, ZX_VM_PERM_READ, ZX_VM_SPECIFIC, ZxHandle, ZxRights, ZxStatus, ZxVaddr,
    ZxVmOption,
};
use vx_zx::{Channel, NullableHandle, Vmar};

// ---------------------------------------------------------------------------
// Mock Zircon Kernel with Strict Handle & VMAR Leak Accounting
// ---------------------------------------------------------------------------

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum MockObjKind {
    Generic,
    Channel,
    Vmo(u64),
    /// VMAR object with unique kernel object ID (shared across duplicates).
    Vmar(u32),
}

struct BackingRegion {
    vmar_obj_id: u32,
    raw_base: usize,
    total_len: usize,
    layout: Layout,
    live_pages: BTreeSet<usize>,
}

struct QueuedChannelMsg {
    bytes: Vec<u8>,
    handles: Vec<ZxHandle>,
}

struct ChildVmarBacking {
    parent_vmar_id: u32,
    raw_base: usize,
    total_len: usize,
    layout: Layout,
    mapped: bool,
}

struct MockKernel {
    page_size: u32,
    next_handle: ZxHandle,
    next_vmar_obj_id: u32,
    live_handles: BTreeMap<ZxHandle, MockObjKind>,
    destroyed_vmars: BTreeSet<u32>,
    allocated_sub_vmars: BTreeSet<u32>,
    child_vmar_backings: BTreeMap<u32, ChildVmarBacking>,
    channel_msgs: BTreeMap<ZxHandle, QueuedChannelMsg>,
    live_regions: Vec<BackingRegion>,
    protect_calls: Vec<(u32, ZxVmOption, usize, usize)>,
    fail_vmar_allocate: bool,
    fail_handle_duplicate: bool,
    fail_vmo_create: bool,
    fail_vmar_protect: bool,
}

impl Default for MockKernel {
    fn default() -> Self {
        Self {
            page_size: 4096,
            next_handle: 100,
            next_vmar_obj_id: 1,
            live_handles: BTreeMap::new(),
            destroyed_vmars: BTreeSet::new(),
            allocated_sub_vmars: BTreeSet::new(),
            child_vmar_backings: BTreeMap::new(),
            channel_msgs: BTreeMap::new(),
            live_regions: Vec::new(),
            protect_calls: Vec::new(),
            fail_vmar_allocate: false,
            fail_handle_duplicate: false,
            fail_vmo_create: false,
            fail_vmar_protect: false,
        }
    }
}

impl MockKernel {
    fn reset(&mut self, page_size: u32) {
        for reg in self.live_regions.drain(..) {
            unsafe { dealloc(reg.raw_base as *mut u8, reg.layout) };
        }
        for (_, child) in core::mem::take(&mut self.child_vmar_backings) {
            if !child.mapped {
                unsafe { dealloc(child.raw_base as *mut u8, child.layout) };
            }
        }
        *self = Self::default();
        self.page_size = page_size;
    }

    fn mint(&mut self, kind: MockObjKind) -> ZxHandle {
        let h = self.next_handle;
        self.next_handle += 1;
        self.live_handles.insert(h, kind);
        h
    }

    fn mint_vmar(&mut self) -> (ZxHandle, u32) {
        let id = self.next_vmar_obj_id;
        self.next_vmar_obj_id += 1;
        let h = self.mint(MockObjKind::Vmar(id));
        (h, id)
    }

    fn assert_zero_leaks(&self) {
        assert!(self.live_handles.is_empty(), "leaked kernel handles: {:?}", self.live_handles);
        assert!(
            self.live_regions.is_empty(),
            "leaked VMAR mappings: {} region(s)",
            self.live_regions.len()
        );
        for sub_id in &self.allocated_sub_vmars {
            assert!(
                self.destroyed_vmars.contains(sub_id),
                "allocated compact sub-VMAR {sub_id} was never destroyed via zx_vmar_destroy"
            );
        }
    }
}

thread_local! {
    static KERNEL: RefCell<MockKernel> = RefCell::new(MockKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockKernel) -> R) -> R {
    KERNEL.with(|k| f(&mut k.borrow_mut()))
}

struct FlsGuard;

impl Drop for FlsGuard {
    fn drop(&mut self) {
        unsafe { set_current_context(null_mut()) };
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_system_get_page_size() -> u32 {
    with_kernel(|k| k.page_size)
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if handle == ZX_HANDLE_INVALID {
            return ZX_OK;
        }
        let removed = k.live_handles.remove(&handle);
        assert!(removed.is_some(), "double-close or unknown handle {handle}");
        if let Some(msg) = k.channel_msgs.remove(&handle) {
            // Closing a channel discards queued unread handles.
            for h in msg.handles {
                k.live_handles.remove(&h);
            }
        }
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
        if k.fail_handle_duplicate {
            return ZX_ERR_NO_MEMORY;
        }
        let Some(&kind) = k.live_handles.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let dup = k.mint(kind);
        unsafe { *out = dup };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_channel_read(
    handle: ZxHandle,
    _options: u32,
    bytes: *mut u8,
    handles: *mut ZxHandle,
    num_bytes: u32,
    num_handles: u32,
    actual_bytes: *mut u32,
    actual_handles: *mut u32,
) -> ZxStatus {
    with_kernel(|k| {
        if !matches!(k.live_handles.get(&handle), Some(MockObjKind::Channel)) {
            return ZX_ERR_BAD_HANDLE;
        }
        let Some(msg) = k.channel_msgs.remove(&handle) else {
            return ZX_ERR_SHOULD_WAIT;
        };
        if msg.bytes.len() > num_bytes as usize || msg.handles.len() > num_handles as usize {
            unsafe {
                if !actual_bytes.is_null() {
                    *actual_bytes = msg.bytes.len() as u32;
                }
                if !actual_handles.is_null() {
                    *actual_handles = msg.handles.len() as u32;
                }
            }
            // Re-queue so channel close cleans up handles.
            k.channel_msgs.insert(handle, msg);
            return ZX_ERR_BUFFER_TOO_SMALL;
        }
        unsafe {
            if !msg.bytes.is_empty() {
                core::ptr::copy_nonoverlapping(msg.bytes.as_ptr(), bytes, msg.bytes.len());
            }
            if !msg.handles.is_empty() {
                core::ptr::copy_nonoverlapping(msg.handles.as_ptr(), handles, msg.handles.len());
            }
            if !actual_bytes.is_null() {
                *actual_bytes = msg.bytes.len() as u32;
            }
            if !actual_handles.is_null() {
                *actual_handles = msg.handles.len() as u32;
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmo_create(size: u64, _options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if k.fail_vmo_create {
            return ZX_ERR_NO_MEMORY;
        }
        let h = k.mint(MockObjKind::Vmo(size));
        unsafe { *out = h };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_allocate(
    parent_vmar: ZxHandle,
    options: ZxVmOption,
    _offset: usize,
    size: usize,
    child_vmar: *mut ZxHandle,
    child_addr: *mut ZxVaddr,
) -> ZxStatus {
    with_kernel(|k| {
        if k.fail_vmar_allocate {
            return ZX_ERR_NO_MEMORY;
        }
        let Some(&MockObjKind::Vmar(parent_id)) = k.live_handles.get(&parent_vmar) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if k.destroyed_vmars.contains(&parent_id) {
            return ZX_ERR_BAD_STATE;
        }
        if size == 0 {
            return ZX_ERR_INVALID_ARGS;
        }
        let (h, id) = k.mint_vmar();
        if (options & ZX_VM_COMPACT) != 0 {
            k.allocated_sub_vmars.insert(id);
            unsafe {
                *child_vmar = h;
                *child_addr = 0x1000_0000 + (id as usize) * 0x1000_0000;
            }
            return ZX_OK;
        }
        let ps = k.page_size as usize;
        if ps == 0 || !ps.is_power_of_two() || (size & (ps - 1)) != 0 {
            k.live_handles.remove(&h);
            return ZX_ERR_INVALID_ARGS;
        }
        let layout = Layout::from_size_align(size, ps).expect("valid layout");
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            k.live_handles.remove(&h);
            return ZX_ERR_NO_MEMORY;
        }
        let raw_base = ptr as usize;
        k.child_vmar_backings.insert(
            id,
            ChildVmarBacking {
                parent_vmar_id: parent_id,
                raw_base,
                total_len: size,
                layout,
                mapped: false,
            },
        );
        unsafe {
            *child_vmar = h;
            *child_addr = raw_base;
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_map(
    handle: ZxHandle,
    options: ZxVmOption,
    vmar_offset: usize,
    vmo_handle: ZxHandle,
    vmo_offset: u64,
    len: usize,
    mapped_addr: *mut ZxVaddr,
) -> ZxStatus {
    with_kernel(|k| {
        let Some(&MockObjKind::Vmar(vmar_id)) = k.live_handles.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if k.destroyed_vmars.contains(&vmar_id) {
            return ZX_ERR_BAD_STATE;
        }
        let Some(&MockObjKind::Vmo(vmo_size)) = k.live_handles.get(&vmo_handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let ps = k.page_size as usize;
        if ps == 0 || !ps.is_power_of_two() || len == 0 || (len & (ps - 1)) != 0 {
            return ZX_ERR_INVALID_ARGS;
        }
        if vmo_offset.saturating_add(len as u64) > vmo_size {
            return ZX_ERR_INVALID_ARGS;
        }
        if let Some(child) = k.child_vmar_backings.get_mut(&vmar_id) {
            if (options & ZX_VM_SPECIFIC) == 0 || vmar_offset.saturating_add(len) > child.total_len
            {
                return ZX_ERR_INVALID_ARGS;
            }
            let raw_base = child.raw_base;
            let total_len = child.total_len;
            let layout = child.layout;
            let parent_vmar_id = child.parent_vmar_id;
            child.mapped = true;
            let mut live_pages = BTreeSet::new();
            let mut off = 0usize;
            while off < total_len {
                live_pages.insert(raw_base + off);
                off += ps;
            }
            k.live_regions.push(BackingRegion {
                vmar_obj_id: parent_vmar_id,
                raw_base,
                total_len,
                layout,
                live_pages,
            });
            unsafe { *mapped_addr = raw_base + vmar_offset };
            return ZX_OK;
        }
        let _ = ZX_VM_CAN_MAP_SPECIFIC;
        let layout = Layout::from_size_align(len, ps).expect("valid layout");
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return ZX_ERR_NO_MEMORY;
        }
        let raw_base = ptr as usize;
        let mut live_pages = BTreeSet::new();
        let mut off = 0usize;
        while off < len {
            live_pages.insert(raw_base + off);
            off += ps;
        }
        k.live_regions.push(BackingRegion {
            vmar_obj_id: vmar_id,
            raw_base,
            total_len: len,
            layout,
            live_pages,
        });
        unsafe { *mapped_addr = raw_base };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_unmap(handle: ZxHandle, addr: ZxVaddr, len: usize) -> ZxStatus {
    with_kernel(|k| {
        let Some(&MockObjKind::Vmar(vmar_id)) = k.live_handles.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let ps = k.page_size as usize;
        if ps == 0
            || !ps.is_power_of_two()
            || len == 0
            || (addr & (ps - 1)) != 0
            || (len & (ps - 1)) != 0
        {
            return ZX_ERR_INVALID_ARGS;
        }
        let Some(pos) = k.live_regions.iter().position(|r| {
            r.vmar_obj_id == vmar_id && addr >= r.raw_base && addr + len <= r.raw_base + r.total_len
        }) else {
            return ZX_ERR_INVALID_ARGS;
        };
        let mut off = 0usize;
        while off < len {
            if !k.live_regions[pos].live_pages.remove(&(addr + off)) {
                return ZX_ERR_INVALID_ARGS;
            }
            off += ps;
        }
        if k.live_regions[pos].live_pages.is_empty() {
            let reg = k.live_regions.remove(pos);
            unsafe { dealloc(reg.raw_base as *mut u8, reg.layout) };
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_destroy(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        let Some(&MockObjKind::Vmar(vmar_id)) = k.live_handles.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        k.destroyed_vmars.insert(vmar_id);
        if let Some(child) = k.child_vmar_backings.remove(&vmar_id) {
            if !child.mapped {
                unsafe { dealloc(child.raw_base as *mut u8, child.layout) };
            }
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_protect(
    handle: ZxHandle,
    options: ZxVmOption,
    addr: ZxVaddr,
    len: usize,
) -> ZxStatus {
    with_kernel(|k| {
        if k.fail_vmar_protect {
            return ZX_ERR_NO_MEMORY;
        }
        let Some(&MockObjKind::Vmar(vmar_id)) = k.live_handles.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if k.destroyed_vmars.contains(&vmar_id) {
            return ZX_ERR_BAD_STATE;
        }
        let ps = k.page_size as usize;
        if ps == 0
            || !ps.is_power_of_two()
            || len == 0
            || (addr & (ps - 1)) != 0
            || (len & (ps - 1)) != 0
        {
            return ZX_ERR_INVALID_ARGS;
        }
        k.protect_calls.push((vmar_id, options, addr, len));
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_cprng_draw(buffer: *mut u8, buffer_size: usize) {
    // SAFETY: Caller provides a valid writable slice of `buffer_size` bytes.
    let slice = unsafe { core::slice::from_raw_parts_mut(buffer, buffer_size) };
    for (idx, b) in slice.iter_mut().enumerate() {
        *b = 0xA5u8.wrapping_add(idx as u8);
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_process_exit(retcode: i64) -> ! {
    // Verify `HandleLinear` teardown invariant right at the kernel exit boundary!
    assert!(current_context().is_null(), "tpidr_el0 must be cleared before zx_process_exit");
    with_kernel(|k| k.assert_zero_leaks());
    std::process::exit(retcode as i32)
}

// ---------------------------------------------------------------------------
// Test Helpers: Building Realistic `zx_proc_args_t` Bootstrap Messages
// ---------------------------------------------------------------------------

fn build_procargs_bytes(handle_infos: &[u32], names: &[&str]) -> Vec<u8> {
    let hi_off = ZX_PROCARGS_HEADER_SIZE as usize;
    let names_off = hi_off + handle_infos.len() * 4;
    let mut bytes = vec![0u8; hi_off];
    bytes[0..4].copy_from_slice(&ZX_PROCARGS_PROTOCOL.to_le_bytes());
    bytes[4..8].copy_from_slice(&ZX_PROCARGS_VERSION.to_le_bytes());
    bytes[8..12].copy_from_slice(&(hi_off as u32).to_le_bytes());
    // args_off, args_num, environ_off, environ_num stay 0
    if !names.is_empty() {
        bytes[28..32].copy_from_slice(&(names_off as u32).to_le_bytes());
        bytes[32..36].copy_from_slice(&(names.len() as u32).to_le_bytes());
    }
    for &info in handle_infos {
        bytes.extend_from_slice(&info.to_le_bytes());
    }
    for name in names {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
    }
    bytes
}

fn queue_bootstrap_channel(bytes: Vec<u8>, handles: Vec<ZxHandle>) -> Channel {
    let raw = with_kernel(|k| {
        let ch = k.mint(MockObjKind::Channel);
        k.channel_msgs.insert(ch, QueuedChannelMsg { bytes, handles });
        ch
    });
    unsafe { Channel::from_raw(raw) }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn test_full_standalone_bootstrap_fls_heap_and_teardown() {
    let _fls = FlsGuard;
    with_kernel(|k| k.reset(4096));

    let (vmar_root, dir_req, lifecycle, cfg_vmo, user0, svc_ch, pkg_ch, data_ch) =
        with_kernel(|k| {
            let (vmar, _) = k.mint_vmar();
            (
                vmar,
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Vmo(4096)),
                k.mint(MockObjKind::Generic),
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
            )
        });

    let infos = [
        pa_hnd(PA_VMAR_ROOT, 0),
        pa_hnd(PA_DIRECTORY_REQUEST, 0),
        pa_hnd(PA_LIFECYCLE, 0),
        pa_hnd(PA_VMO_COMPONENT_CONFIG, 0),
        pa_hnd(PA_USER0, 5),
        pa_hnd(PA_NS_DIR, 0),
        pa_hnd(PA_NS_DIR, 1),
        pa_hnd(PA_NS_DIR, 2),
    ];
    let msg = build_procargs_bytes(&infos, &["/svc", "/pkg", "/data"]);
    let boot = queue_bootstrap_channel(
        msg,
        vec![vmar_root, dir_req, lifecycle, cfg_vmo, user0, svc_ch, pkg_ch, data_ch],
    );

    let cfg = StandaloneConfig {
        heap_vmar_bytes: 4 * 1024 * 1024,
        heap_quota_bytes: 2 * 1024 * 1024,
        hash_seed: 0xDEAD_BEEF_CAFE_BABEu64,
    };

    let mut rt = Box::new(StandaloneRuntime::empty());
    rt.init_from_bootstrap(boot, cfg).expect("init_from_bootstrap");
    assert!(rt.is_initialized());
    assert_eq!(rt.context().mode(), VisorMode::StandaloneRoot);
    assert_eq!(rt.context().tenant_id(), TenantId::HOST);
    assert_eq!(rt.context().hash_seed(), 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(rt.startup().live_handle_count(), 7);
    assert_eq!(rt.startup().ns_count(), 3);
    assert!(rt.startup().has_owned_heap_vmar());

    // `PA_VMAR_ROOT` was closed immediately after allocating the compact sub-VMAR.
    with_kernel(|k| assert!(!k.live_handles.contains_key(&vmar_root)));

    unsafe { rt.install_fls() }.expect("install_fls");
    assert_eq!(__vx_hash_seed(), 0xDEAD_BEEF_CAFE_BABE);

    // Security boundary: PA_VMAR_ROOT is never exposed to `vx_runtime`.
    assert!(take_startup_handle(HandleInfo::new(HandleType::RootVmar, 0)).is_none());

    // End-to-end `vx_runtime` calls resolve through `visor_standalone`'s C-ABI exports!
    {
        let h = take_startup_handle(HandleInfo::DIRECTORY_REQUEST).expect("dir_req");
        assert_eq!(h.raw_handle(), dir_req);
        assert!(take_startup_handle(HandleInfo::DIRECTORY_REQUEST).is_none());
    }
    {
        let svc = take_namespace_dir("/svc").expect("/svc");
        assert_eq!(svc.raw_handle(), svc_ch);
        assert!(take_namespace_dir("/svc").is_none());
        // Taking the same namespace slot by PA_NS_DIR index also returns None!
        assert!(take_startup_handle(HandleInfo::ns_dir(0)).is_none());
    }
    {
        // Taking `/pkg` by PA_NS_DIR(1) index consumes the same slot as `take_namespace_dir("/pkg")`.
        let pkg = take_startup_handle(HandleInfo::ns_dir(1)).expect("PA_NS_DIR(1)");
        assert_eq!(pkg.raw_handle(), pkg_ch);
        assert!(take_namespace_dir("/pkg").is_none());
    }

    // Leave `lifecycle`, `cfg_vmo`, `user0`, and `/data` unconsumed (4 handles).
    assert_eq!(rt.startup().live_handle_count(), 4);

    // Allocate both slab and large guarded VMO blocks via `__vx_alloc` and
    // intentionally leave some allocated to test leak-free teardown.
    let small_a = unsafe { __vx_alloc(64, 8) };
    assert!(!small_a.is_null());
    let small_b = unsafe { __vx_alloc(256, 16) };
    assert!(!small_b.is_null());
    let large = unsafe { __vx_alloc(12 * 1024, 4096) };
    assert!(!large.is_null());
    unsafe { __vx_dealloc(small_a, 64, 8) };
    // Intentionally leave `small_b` and `large` unfreed!

    // Tear down via the exact FLS path used by `__vx_exit`.
    unsafe { teardown_current_standalone() };
    assert!(current_context().is_null());
    assert_eq!(rt.startup().live_handle_count(), 0);
    assert!(!rt.startup().has_owned_heap_vmar());

    // Idempotent second teardown and Drop must be safe no-ops.
    unsafe { teardown_current_standalone() };
    drop(rt);

    with_kernel(|k| k.assert_zero_leaks());
}

#[test]
fn test_vx_exit_drains_handles_destroys_heap_and_vmar_zero_leaks() {
    if std::env::var_os("VISOR_STANDALONE_TEST_EXIT_CHILD").is_some() {
        with_kernel(|k| k.reset(4096));
        let (vmar_root, dir_req, lifecycle, svc_ch, data_ch) = with_kernel(|k| {
            let (vmar, _) = k.mint_vmar();
            (
                vmar,
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
                k.mint(MockObjKind::Channel),
            )
        });
        let infos = [
            pa_hnd(PA_VMAR_ROOT, 0),
            pa_hnd(PA_DIRECTORY_REQUEST, 0),
            pa_hnd(PA_LIFECYCLE, 0),
            pa_hnd(PA_NS_DIR, 0),
            pa_hnd(PA_NS_DIR, 1),
        ];
        let msg = build_procargs_bytes(&infos, &["/svc", "/data"]);
        let boot =
            queue_bootstrap_channel(msg, vec![vmar_root, dir_req, lifecycle, svc_ch, data_ch]);

        let mut rt = Box::new(StandaloneRuntime::empty());
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT).expect("init");
        unsafe { rt.install_fls() }.expect("install");

        // Consume one handle, leave 3 unconsumed, allocate unfreed slab + large VMO.
        let taken = take_startup_handle(HandleInfo::DIRECTORY_REQUEST).expect("dir_req");
        drop(taken);
        assert!(!unsafe { __vx_alloc(128, 8) }.is_null());
        assert!(!unsafe { __vx_alloc(16 * 1024, 4096) }.is_null());

        // `__vx_exit` drains all 3 remaining handles, destroys heap + compact
        // sub-VMAR, clears `tpidr_el0`, and calls mocked `zx_process_exit(42)`,
        // which asserts zero kernel handle/mapping leaks and exits with 42!
        __vx_exit(42);
    }

    let exe = std::env::current_exe().expect("current_exe");
    let output = std::process::Command::new(exe)
        .env("VISOR_STANDALONE_TEST_EXIT_CHILD", "1")
        .arg("--exact")
        .arg("test_vx_exit_drains_handles_destroys_heap_and_vmar_zero_leaks")
        .arg("--nocapture")
        .output()
        .expect("spawn child test");
    assert_eq!(
        output.status.code(),
        Some(42),
        "child __vx_exit(42) failed: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn test_guarded_region_runtime_4k_and_16k_pages() {
    let _fls = FlsGuard;
    for page_size in [4096u32, 16384u32] {
        with_kernel(|k| k.reset(page_size));
        let expected_len = runtime_region_bytes(page_size as usize).expect("region bytes");
        assert_eq!(expected_len % (page_size as usize), 0);
        assert!(expected_len >= core::mem::size_of::<StandaloneRuntime>());

        let (outer_vmar_raw, outer_vmar_id) = with_kernel(|k| k.mint_vmar());
        let outer_vmar = unsafe { Vmar::from_raw(outer_vmar_raw) };

        let mut rt_ptr: *mut StandaloneRuntime = null_mut();
        let mut region_len: usize = 0;
        StandaloneRuntime::alloc_in_guarded_region(&outer_vmar, &mut rt_ptr, &mut region_len)
            .expect("alloc_in_guarded_region");
        assert!(!rt_ptr.is_null());
        assert_eq!(region_len, expected_len);

        let (vmar_root, dir_req) = with_kernel(|k| {
            let (v, _) = k.mint_vmar();
            (v, k.mint(MockObjKind::Channel))
        });
        let msg =
            build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
        let boot = queue_bootstrap_channel(msg, vec![vmar_root, dir_req]);

        unsafe {
            (*rt_ptr)
                .init_from_bootstrap(boot, StandaloneConfig::DEFAULT)
                .expect("init in guarded region");
            (*rt_ptr).install_fls().expect("install_fls");
        }
        let blk = unsafe { __vx_alloc(512, 16) };
        assert!(!blk.is_null());
        assert_eq!(
            take_startup_handle(HandleInfo::DIRECTORY_REQUEST).map(|h| h.raw_handle()),
            Some(dir_req)
        );

        unsafe {
            StandaloneRuntime::free_guarded_region(&outer_vmar, rt_ptr, region_len)
                .expect("free_guarded_region");
        }
        assert!(current_context().is_null());

        // Also verify allocating and immediately freeing an uninitialized guarded runtime.
        let mut uninit_ptr: *mut StandaloneRuntime = null_mut();
        let mut uninit_len: usize = 0;
        StandaloneRuntime::alloc_in_guarded_region(&outer_vmar, &mut uninit_ptr, &mut uninit_len)
            .expect("alloc uninit guarded region");
        unsafe {
            StandaloneRuntime::free_guarded_region(&outer_vmar, uninit_ptr, uninit_len)
                .expect("free uninit guarded region");
        }
        drop(outer_vmar);

        with_kernel(|k| {
            // `outer_vmar` was caller-owned (not allocated as a sub-VMAR), so not destroyed.
            assert!(!k.destroyed_vmars.contains(&outer_vmar_id));
            k.assert_zero_leaks();
        });
    }
}

#[test]
fn test_init_with_vmar_owned_vs_borrowed_and_manual_startup_push() {
    let _fls = FlsGuard;

    // 1. `owns_vmar = false`: teardown unmaps slabs & closes heap handle without `zx_vmar_destroy`.
    with_kernel(|k| k.reset(4096));
    let (vmar_raw, vmar_id) = with_kernel(|k| k.mint_vmar());
    let (u0_raw, svc_raw) =
        with_kernel(|k| (k.mint(MockObjKind::Generic), k.mint(MockObjKind::Channel)));
    {
        let mut rt = Box::new(StandaloneRuntime::empty());
        rt.startup_mut()
            .push_handle(pa_hnd(PA_USER0, 1), unsafe { NullableHandle::from_raw(u0_raw) })
            .expect("push_handle");
        rt.startup_mut()
            .push_namespace_dir(b"/svc", unsafe { Channel::from_raw(svc_raw) })
            .expect("push_namespace_dir");
        rt.init_with_vmar(unsafe { Vmar::from_raw(vmar_raw) }, false, StandaloneConfig::DEFAULT)
            .expect("init_with_vmar borrowed");
        assert!(!rt.startup().has_owned_heap_vmar());
        unsafe { rt.install_fls() }.expect("install");
        assert!(!unsafe { __vx_alloc(64, 8) }.is_null());
        // Drop triggers teardown cleanly!
    }
    with_kernel(|k| {
        assert!(!k.destroyed_vmars.contains(&vmar_id));
        k.assert_zero_leaks();
    });

    // 2. `owns_vmar = true`: teardown calls `zx_vmar_destroy` on the VMAR.
    with_kernel(|k| k.reset(4096));
    let (vmar_raw2, vmar_id2) = with_kernel(|k| k.mint_vmar());
    {
        let mut rt = Box::new(StandaloneRuntime::empty());
        rt.init_with_vmar(unsafe { Vmar::from_raw(vmar_raw2) }, true, StandaloneConfig::DEFAULT)
            .expect("init_with_vmar owned");
        assert!(rt.startup().has_owned_heap_vmar());
    }
    with_kernel(|k| {
        assert!(k.destroyed_vmars.contains(&vmar_id2));
        k.assert_zero_leaks();
    });
}

#[test]
fn test_non_standalone_or_null_fls_is_safe_noop() {
    let _fls = FlsGuard;
    unsafe { set_current_context(null_mut()) };
    assert_eq!(__vx_take_startup_handle(pa_hnd(PA_DIRECTORY_REQUEST, 0)), ZX_HANDLE_INVALID);
    assert_eq!(unsafe { __vx_take_namespace_dir(b"/svc".as_ptr(), 4) }, ZX_HANDLE_INVALID);
    assert_eq!(unsafe { __vx_take_namespace_dir(core::ptr::null(), 4) }, ZX_HANDLE_INVALID);
    assert_eq!(unsafe { __vx_take_namespace_dir(b"/svc".as_ptr(), 0) }, ZX_HANDLE_INVALID);
    unsafe { teardown_current_standalone() };
    assert!(current_context().is_null());

    // Foreign GuestFiber mode with non-null bogus startup pointer must NOT be dereferenced.
    let mut guest_ctx =
        VisorContext::new(VisorMode::GuestFiber, TenantId(3), ProgramId(1), FiberId(2), 0x1234);
    guest_ctx.set_startup(0xDEAD_BEE0usize as *mut u8);
    unsafe { set_current_context(&mut guest_ctx as *mut VisorContext) };
    assert_eq!(__vx_take_startup_handle(pa_hnd(PA_DIRECTORY_REQUEST, 0)), ZX_HANDLE_INVALID);
    assert_eq!(unsafe { __vx_take_namespace_dir(b"/svc".as_ptr(), 4) }, ZX_HANDLE_INVALID);
    unsafe { teardown_current_standalone() };
    // Guest context must remain untouched!
    assert_eq!(current_context(), &mut guest_ctx as *mut VisorContext);
    assert_eq!(guest_ctx.mode(), VisorMode::GuestFiber);
}

#[test]
fn test_error_paths_leak_zero_handles_and_zero_mappings() {
    let _fls = FlsGuard;

    // 1. Invalid bootstrap channel.
    with_kernel(|k| k.reset(4096));
    let mut rt = Box::new(StandaloneRuntime::empty());
    assert_eq!(
        rt.init_from_bootstrap(Channel::invalid(), StandaloneConfig::DEFAULT),
        Err(StandaloneError::BadBootstrapChannel)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 2. Bad processargs header with attached handles -> all handles closed.
    with_kernel(|k| k.reset(4096));
    let h_extra = with_kernel(|k| k.mint(MockObjKind::Generic));
    let boot = queue_bootstrap_channel(vec![0u8; 40], vec![h_extra]);
    assert_eq!(
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT),
        Err(StandaloneError::InvalidBootstrap)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 3. Unterminated namespace name string -> all handles closed.
    with_kernel(|k| k.reset(4096));
    let (vmar, ns_ch) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let mut bad_names =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_NS_DIR, 0)], &["/svc"]);
    bad_names.pop(); // Strip trailing NUL!
    let boot = queue_bootstrap_channel(bad_names, vec![vmar, ns_ch]);
    assert_eq!(
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT),
        Err(StandaloneError::InvalidBootstrap)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 4. Missing PA_VMAR_ROOT -> all parsed handles drained and closed.
    with_kernel(|k| k.reset(4096));
    let dir_req = with_kernel(|k| k.mint(MockObjKind::Channel));
    let msg = build_procargs_bytes(&[pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![dir_req]);
    assert_eq!(
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT),
        Err(StandaloneError::MissingRootVmar)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 5. `zx_vmar_allocate` failure -> PA_VMAR_ROOT + all startup handles closed.
    with_kernel(|k| {
        k.reset(4096);
        k.fail_vmar_allocate = true;
    });
    let (vmar, dir_req) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let msg =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![vmar, dir_req]);
    assert_eq!(
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT),
        Err(StandaloneError::ZirconError)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 6. `zx_handle_duplicate` failure -> fresh sub-VMAR destroyed & closed + all handles closed.
    with_kernel(|k| {
        k.reset(4096);
        k.fail_handle_duplicate = true;
    });
    let (vmar, dir_req) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let msg =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![vmar, dir_req]);
    assert_eq!(
        rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT),
        Err(StandaloneError::ZirconError)
    );
    with_kernel(|k| k.assert_zero_leaks());

    // 7. Duplicate PA_VMAR_ROOT, duplicate PA_NS_DIR(0), and out-of-range PA_NS_DIR(9)
    // are dropped cleanly with zero handle leaks!
    with_kernel(|k| k.reset(4096));
    let (vmar1, vmar2, svc1, svc2, bogus_ns) = with_kernel(|k| {
        (
            k.mint_vmar().0,
            k.mint_vmar().0,
            k.mint(MockObjKind::Channel),
            k.mint(MockObjKind::Channel),
            k.mint(MockObjKind::Channel),
        )
    });
    let msg = build_procargs_bytes(
        &[
            pa_hnd(PA_VMAR_ROOT, 0),
            pa_hnd(PA_VMAR_ROOT, 0),
            pa_hnd(PA_NS_DIR, 0),
            pa_hnd(PA_NS_DIR, 0),
            pa_hnd(PA_NS_DIR, 9),
        ],
        &["/svc"],
    );
    let boot = queue_bootstrap_channel(msg, vec![vmar1, vmar2, svc1, svc2, bogus_ns]);
    rt.init_from_bootstrap(boot, StandaloneConfig::DEFAULT)
        .expect("duplicates should be dropped cleanly");
    assert_eq!(rt.startup().live_handle_count(), 1);
    rt.teardown();
    with_kernel(|k| k.assert_zero_leaks());

    // 8. Invalid page size in `runtime_region_bytes`.
    assert_eq!(runtime_region_bytes(0), None);
    assert_eq!(runtime_region_bytes(3000), None);
    assert_eq!(runtime_region_bytes(128 * 1024), None);
}

#[test]
fn test_two_phase_bootstrap_into_guarded_region_end_to_end_and_errors() {
    let _fls = FlsGuard;

    // 1. Production two-phase `_start` path (zero external `outer_vmar`!):
    //    reads bootstrap channel, extracts `PA_VMAR_ROOT`, allocates guarded
    //    `StandaloneRuntime` region, parses remaining handles + ns entries in
    //    place, allocates compact sub-VMAR, installs FLS, and drops `PA_VMAR_ROOT`.
    with_kernel(|k| k.reset(4096));
    let (vmar_root, vmar_root_id, dir_req, lifecycle, svc_ch, pkg_ch) = with_kernel(|k| {
        let (v, vid) = k.mint_vmar();
        (
            v,
            vid,
            k.mint(MockObjKind::Channel),
            k.mint(MockObjKind::Channel),
            k.mint(MockObjKind::Channel),
            k.mint(MockObjKind::Channel),
        )
    });
    let infos = [
        pa_hnd(PA_VMAR_ROOT, 0),
        pa_hnd(PA_DIRECTORY_REQUEST, 0),
        pa_hnd(PA_LIFECYCLE, 0),
        pa_hnd(PA_NS_DIR, 0),
        pa_hnd(PA_NS_DIR, 1),
    ];
    let msg = build_procargs_bytes(&infos, &["/svc", "/pkg"]);
    let boot = queue_bootstrap_channel(msg, vec![vmar_root, dir_req, lifecycle, svc_ch, pkg_ch]);
    let cfg = StandaloneConfig {
        heap_vmar_bytes: 4 * 1024 * 1024,
        heap_quota_bytes: 2 * 1024 * 1024,
        hash_seed: 0x1122_3344_5566_7788u64,
    };

    let (rt_ptr, rt_len) = StandaloneRuntime::bootstrap(boot, cfg).expect("2-phase bootstrap");
    assert!(!rt_ptr.is_null());
    assert_eq!(rt_len, runtime_region_bytes(4096).unwrap());
    assert!(!current_context().is_null());

    // `PA_VMAR_ROOT` was closed immediately after allocating guarded region + compact VMAR.
    with_kernel(|k| assert!(!k.live_handles.contains_key(&vmar_root)));

    // Re-installing FLS while already installed must fail with `BadState` (no silent overwrite).
    assert_eq!(
        unsafe { StandaloneRuntime::install_fls_ptr(rt_ptr) },
        Err(StandaloneError::BadState)
    );

    // End-to-end FLS startup handles, namespace dirs, heap, and hash seed all work!
    assert_eq!(__vx_hash_seed(), 0x1122_3344_5566_7788u64);
    assert!(take_startup_handle(HandleInfo::new(HandleType::RootVmar, 0)).is_none());
    {
        let d = take_startup_handle(HandleInfo::DIRECTORY_REQUEST).expect("dir_req");
        assert_eq!(d.raw_handle(), dir_req);
        let svc = take_namespace_dir("/svc").expect("/svc");
        assert_eq!(svc.raw_handle(), svc_ch);
    }
    // Leave `lifecycle` and `/pkg` unconsumed + allocate unfreed slab & large VMO.
    assert!(!unsafe { __vx_alloc(128, 8) }.is_null());
    assert!(!unsafe { __vx_alloc(16 * 1024, 4096) }.is_null());

    // Teardown drains all handles, destroys heap + compact sub-VMAR, and clears `tpidr_el0`.
    unsafe { teardown_current_standalone() };
    assert!(current_context().is_null());
    with_kernel(|k| {
        // Zero kernel handles remain (`sf.kernel.handles == []`)!
        assert!(k.live_handles.is_empty(), "leaked handles: {:?}", k.live_handles);
        // All compact sub-VMARs were destroyed via `zx_vmar_destroy` and all heap
        // mappings were unmapped; only the runtime's own guarded region in the
        // process root VMAR remains mapped until `zx_process_exit`.
        for sub_id in &k.allocated_sub_vmars {
            assert!(k.destroyed_vmars.contains(sub_id));
        }
        assert_eq!(k.live_regions.len(), 1);
        assert_eq!(k.live_regions[0].vmar_obj_id, vmar_root_id);
        assert_eq!(k.live_regions[0].raw_base + 4096, rt_ptr as usize);
    });

    // 2. Error rollback paths in 2-phase `bootstrap` must leak ZERO handles AND ZERO mappings!
    // 2a. `zx_vmar_allocate` fails after guarded runtime region was allocated -> region unmapped!
    with_kernel(|k| {
        k.reset(4096);
        k.fail_vmar_allocate = true;
    });
    let (vmar, dir_req) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let msg =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![vmar, dir_req]);
    assert_eq!(StandaloneRuntime::bootstrap(boot, cfg), Err(StandaloneError::ZirconError));
    assert!(current_context().is_null());
    with_kernel(|k| k.assert_zero_leaks());

    // 2b. Unterminated namespace name fails in phase 2 -> guarded region unmapped + handles closed!
    with_kernel(|k| k.reset(4096));
    let (vmar, ns_ch) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let mut bad_names =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_NS_DIR, 0)], &["/svc"]);
    bad_names.pop();
    let boot = queue_bootstrap_channel(bad_names, vec![vmar, ns_ch]);
    assert_eq!(StandaloneRuntime::bootstrap(boot, cfg), Err(StandaloneError::InvalidBootstrap));
    assert!(current_context().is_null());
    with_kernel(|k| k.assert_zero_leaks());

    // 2c. Already-occupied `tpidr_el0` -> rejected immediately, closing bootstrap + queued handles!
    with_kernel(|k| k.reset(4096));
    let mut existing = VisorContext::EMPTY;
    unsafe { set_current_context(&mut existing as *mut VisorContext) };
    let (vmar, dir_req) = with_kernel(|k| (k.mint_vmar().0, k.mint(MockObjKind::Channel)));
    let msg =
        build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0), pa_hnd(PA_DIRECTORY_REQUEST, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![vmar, dir_req]);
    assert_eq!(StandaloneRuntime::bootstrap(boot, cfg), Err(StandaloneError::BadState));
    unsafe { set_current_context(null_mut()) };
    with_kernel(|k| k.assert_zero_leaks());
}

#[test]
fn test_large_4k_bootstrap_message_with_buf() {
    let _fls = FlsGuard;
    with_kernel(|k| k.reset(4096));

    // Build a > 2 KiB `processargs` message with args + environ + all 16 long
    // namespace paths (~1.6 KiB total names + padding), proving `BOOTSTRAP_BUF_CAP = 4096`
    // works cleanly via `init_from_bootstrap_with_buf`.
    let mut names_owned: Vec<String> = Vec::with_capacity(MAX_NS_ENTRIES);
    for i in 0..MAX_NS_ENTRIES {
        names_owned.push(format!("/svc/fuchsia.component.example.LongNamespaceMountPoint_{i:02}"));
    }
    let name_refs: Vec<&str> = names_owned.iter().map(String::as_str).collect();

    let (vmar_root, ns_handles) = with_kernel(|k| {
        let (v, _) = k.mint_vmar();
        let mut hs = Vec::with_capacity(MAX_NS_ENTRIES);
        for _ in 0..MAX_NS_ENTRIES {
            hs.push(k.mint(MockObjKind::Channel));
        }
        (v, hs)
    });

    let mut infos = vec![pa_hnd(PA_VMAR_ROOT, 0)];
    let mut handles = vec![vmar_root];
    for (idx, &h) in ns_handles.iter().enumerate() {
        infos.push(pa_hnd(PA_NS_DIR, idx as u16));
        handles.push(h);
    }

    // Pad with synthetic args/environ bytes between `handle_info` and `names`
    // so the total message exceeds 2 KiB (well above `INITIAL_BOOTSTRAP_BUF_CAP`).
    let hi_off = ZX_PROCARGS_HEADER_SIZE as usize;
    let args_off = hi_off + infos.len() * 4;
    let fake_args = vec![b'a'; 1024];
    let names_off = args_off + fake_args.len();

    let mut bytes = vec![0u8; hi_off];
    bytes[0..4].copy_from_slice(&ZX_PROCARGS_PROTOCOL.to_le_bytes());
    bytes[4..8].copy_from_slice(&ZX_PROCARGS_VERSION.to_le_bytes());
    bytes[8..12].copy_from_slice(&(hi_off as u32).to_le_bytes());
    bytes[12..16].copy_from_slice(&(args_off as u32).to_le_bytes());
    bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
    bytes[28..32].copy_from_slice(&(names_off as u32).to_le_bytes());
    bytes[32..36].copy_from_slice(&(name_refs.len() as u32).to_le_bytes());
    for &info in &infos {
        bytes.extend_from_slice(&info.to_le_bytes());
    }
    bytes.extend_from_slice(&fake_args);
    for name in &name_refs {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
    }
    assert!(bytes.len() > 2048 && bytes.len() <= BOOTSTRAP_BUF_CAP);

    let boot = queue_bootstrap_channel(bytes, handles);
    let mut scratch = vec![0u8; BOOTSTRAP_BUF_CAP];
    let mut rt = Box::new(StandaloneRuntime::empty());
    rt.init_from_bootstrap_with_buf(boot, &mut scratch, StandaloneConfig::DEFAULT)
        .expect("init_from_bootstrap_with_buf 4 KiB");
    assert_eq!(rt.startup().ns_count(), MAX_NS_ENTRIES);
    unsafe { rt.install_fls() }.expect("install_fls");

    for (idx, name) in name_refs.iter().enumerate() {
        let ch = take_namespace_dir(name).expect("namespace entry present");
        assert_eq!(ch.raw_handle(), ns_handles[idx]);
        assert!(take_namespace_dir(name).is_none());
    }

    unsafe { teardown_current_standalone() };
    drop(rt);
    with_kernel(|k| k.assert_zero_leaks());
}

#[test]
fn test_apply_self_relocs_relr_and_rela() {
    // Simulated mapped image buffer whose base address acts as `load_bias`.
    // Large enough to exercise two consecutive RELR bitmap entries (63-word stride).
    let mut image = [0usize; 160];
    // Target slots for RELR:
    // - slot 2 (offset 16): even RELR entry relocates slot 2 (0x100 -> base + 0x100)
    // - bitmap 1 (odd): bits 0 and 2 relative to slot 3 -> relocates slots 3 and 5
    // - bitmap 2 (odd, immediately following): advances by 63 words to slot 66!
    //   bits 0 and 2 relative to slot 66 -> relocates slots 66 and 68 (NOT 67/69).
    image[2] = 0x100;
    image[3] = 0x200;
    image[4] = 0x999; // untouched
    image[5] = 0x300;
    image[65] = 0x6565; // untouched
    image[66] = 0x400;
    image[67] = 0x6767; // untouched (would be hit if stride were 64!)
    image[68] = 0x500;
    image[69] = 0x6969; // untouched
    // Target slot for RELA R_AARCH64_RELATIVE (slot 8, offset 64):
    image[8] = 0xdead;

    // Place RELR table at slots 130..133 (3 entries = 24 bytes):
    // 1 base address + 2 consecutive bitmap entries.
    image[130] = 2 * core::mem::size_of::<usize>();
    image[131] = 1 | (1 << 1) | (1 << 3); // bitmap 1: slots 3 and 5
    image[132] = 1 | (1 << 1) | (1 << 3); // bitmap 2: slots 66 and 68 (3 + 63 + {0, 2})

    // Place valid RELA table at slots 140..143 (1 * 24-byte Elf64_Rela).
    image[140] = 8 * core::mem::size_of::<usize>();
    image[141] = 1027; // R_AARCH64_RELATIVE
    image[142] = 0x600;

    let load_bias = image.as_mut_ptr() as usize;
    let dyn_table: [usize; 12] = [
        36,
        130 * core::mem::size_of::<usize>(), // DT_RELR
        35,
        3 * core::mem::size_of::<usize>(), // DT_RELRSZ
        7,
        140 * core::mem::size_of::<usize>(), // DT_RELA
        8,
        24, // DT_RELASZ
        9,
        24, // DT_RELAENT
        0,
        0, // DT_NULL
    ];

    // Zero load_bias or null dynamic_ptr must fail closed.
    // SAFETY: Null dynamic pointer / zero bias are checked early and return Err.
    unsafe {
        assert_eq!(
            visor_standalone::apply_self_relocs(0, dyn_table.as_ptr()),
            Err(RelocError::ZeroLoadBias)
        );
        assert_eq!(
            visor_standalone::apply_self_relocs(load_bias, core::ptr::null()),
            Err(RelocError::NullDynamic)
        );
    }
    assert_eq!(image[2], 0x100);

    // SAFETY: `dyn_table` is valid and `DT_NULL`-terminated, and every offset
    // targets an aligned writable slot inside `image`.
    unsafe {
        assert_eq!(visor_standalone::apply_self_relocs(load_bias, dyn_table.as_ptr()), Ok(()));
    }
    assert_eq!(image[2], load_bias.wrapping_add(0x100));
    assert_eq!(image[3], load_bias.wrapping_add(0x200));
    assert_eq!(image[4], 0x999);
    assert_eq!(image[5], load_bias.wrapping_add(0x300));
    assert_eq!(image[65], 0x6565);
    assert_eq!(image[66], load_bias.wrapping_add(0x400));
    assert_eq!(image[67], 0x6767);
    assert_eq!(image[68], load_bias.wrapping_add(0x500));
    assert_eq!(image[69], 0x6969);
    assert_eq!(image[8], load_bias.wrapping_add(0x600));

    // Unexpected RELA type (R_AARCH64_ABS64) and bad DT_RELAENT must fail closed!
    image[141] = 257; // R_AARCH64_ABS64
    let load_bias = image.as_mut_ptr() as usize;
    let dyn_bad_type: [usize; 8] = [7, 140 * core::mem::size_of::<usize>(), 8, 24, 9, 24, 0, 0];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_bad_type.as_ptr()) },
        Err(RelocError::UnsupportedRelaType)
    );

    image[141] = 1027;
    let load_bias = image.as_mut_ptr() as usize;
    let dyn_bad_ent: [usize; 8] = [
        7,
        140 * core::mem::size_of::<usize>(),
        8,
        24,
        9,
        16, // invalid DT_RELAENT != 24
        0,
        0,
    ];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_bad_ent.as_ptr()) },
        Err(RelocError::InvalidRelaEnt)
    );

    // DT_RELR also encodes 2-byte-aligned (even, non-8-byte-aligned) offsets.
    // Exercise both the base address entry and a following bitmap entry.
    let relr_even_base = 90 * core::mem::size_of::<usize>() + 2;
    let relr_even_bit0 = relr_even_base + core::mem::size_of::<usize>();
    unsafe {
        let base_bytes = image.as_mut_ptr() as *mut u8;
        (base_bytes.add(relr_even_base) as *mut usize).write_unaligned(0x111);
        (base_bytes.add(relr_even_bit0) as *mut usize).write_unaligned(0x222);
    }
    image[134] = relr_even_base;
    image[135] = 1 | (1 << 1); // bitmap: bit 0 -> relr_even_base + word_size
    let load_bias = image.as_mut_ptr() as usize;
    let dyn_relr_even: [usize; 6] = [
        36,
        134 * core::mem::size_of::<usize>(), // DT_RELR
        35,
        2 * core::mem::size_of::<usize>(), // DT_RELRSZ
        0,
        0,
    ];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_relr_even.as_ptr()) },
        Ok(())
    );
    unsafe {
        let base_bytes = image.as_ptr() as *const u8;
        assert_eq!(
            (base_bytes.add(relr_even_base) as *const usize).read_unaligned(),
            load_bias.wrapping_add(0x111)
        );
        assert_eq!(
            (base_bytes.add(relr_even_bit0) as *const usize).read_unaligned(),
            load_bias.wrapping_add(0x222)
        );
    }

    // DT_REL R_AARCH64_RELATIVE supports unaligned target offsets (e.g. packed
    // structs that DT_RELR cannot encode) and fails closed on bad DT_RELENT,
    // misaligned DT_RELSZ, non-RELATIVE entries, and DT_JMPREL/DT_PLTRELSZ.
    let unaligned_byte_off_1 = 100 * core::mem::size_of::<usize>() + 3;
    let unaligned_byte_off_2 = 102 * core::mem::size_of::<usize>() + 1;
    let base_bytes = image.as_mut_ptr() as *mut u8;
    unsafe {
        (base_bytes.add(unaligned_byte_off_1) as *mut usize).write_unaligned(0x777);
        (base_bytes.add(unaligned_byte_off_2) as *mut usize).write_unaligned(0x888);
    }
    // Place two Elf64_Rel entries at slots 150..154 to also pin the 16-byte stride.
    image[150] = unaligned_byte_off_1;
    image[151] = 1027;
    image[152] = unaligned_byte_off_2;
    image[153] = 1027;
    let load_bias = image.as_mut_ptr() as usize;
    let dyn_rel: [usize; 8] = [
        17,
        150 * core::mem::size_of::<usize>(), // DT_REL
        18,
        32, // DT_RELSZ (2 * 16)
        19,
        16, // DT_RELENT
        0,
        0,
    ];
    assert_eq!(unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_rel.as_ptr()) }, Ok(()));
    let relocated_unaligned_1 = unsafe {
        ((image.as_ptr() as *const u8).add(unaligned_byte_off_1) as *const usize).read_unaligned()
    };
    let relocated_unaligned_2 = unsafe {
        ((image.as_ptr() as *const u8).add(unaligned_byte_off_2) as *const usize).read_unaligned()
    };
    assert_eq!(relocated_unaligned_1, load_bias.wrapping_add(0x777));
    assert_eq!(relocated_unaligned_2, load_bias.wrapping_add(0x888));

    image[151] = 257; // R_AARCH64_ABS64 in DT_REL -> must fail closed
    let load_bias = image.as_mut_ptr() as usize;
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_rel.as_ptr()) },
        Err(RelocError::UnsupportedRelType)
    );

    image[151] = 1027;
    let load_bias = image.as_mut_ptr() as usize;
    let dyn_bad_relent: [usize; 8] = [
        17,
        150 * core::mem::size_of::<usize>(),
        18,
        16,
        19,
        24, // invalid DT_RELENT != 16
        0,
        0,
    ];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_bad_relent.as_ptr()) },
        Err(RelocError::InvalidRelEnt)
    );

    let dyn_bad_relsz: [usize; 8] = [
        17,
        150 * core::mem::size_of::<usize>(),
        18,
        24, // misaligned DT_RELSZ % 16 != 0
        19,
        16,
        0,
        0,
    ];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_bad_relsz.as_ptr()) },
        Err(RelocError::MisalignedRelSize)
    );

    let dyn_jmprel: [usize; 4] = [23, 0x100, 0, 0];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_jmprel.as_ptr()) },
        Err(RelocError::UnsupportedJmpRel)
    );

    let dyn_pltrelsz_only: [usize; 4] = [2, 24, 0, 0];
    assert_eq!(
        unsafe { visor_standalone::apply_self_relocs(load_bias, dyn_pltrelsz_only.as_ptr()) },
        Err(RelocError::UnsupportedJmpRel)
    );
}

#[test]
fn test_bootstrap_for_entry_protects_relro_and_maps_guarded_scs() {
    let _fls = FlsGuard;
    with_kernel(|k| k.reset(4096));

    // Synthesize a page-aligned ELF64 header with a PT_GNU_RELRO program header.
    let elf_layout = Layout::from_size_align(4096, 4096).unwrap();
    let elf_ptr = unsafe { alloc_zeroed(elf_layout) };
    assert!(!elf_ptr.is_null());
    let load_bias = elf_ptr as usize;
    {
        let hdr = unsafe { core::slice::from_raw_parts_mut(elf_ptr, 4096) };
        hdr[0..4].copy_from_slice(b"\x7fELF");
        hdr[4] = 2; // ELFCLASS64
        hdr[5] = 1; // ELFDATA2LSB
        hdr[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff = 64
        hdr[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize = 56
        hdr[56..58].copy_from_slice(&1u16.to_le_bytes()); // e_phnum = 1
        // Unaligned PT_GNU_RELRO end: vaddr=0x2000, memsz=0x2800 -> end rounds DOWN to 0x4000
        // (never marking writable data past p_vaddr + p_memsz read-only).
        hdr[64..68].copy_from_slice(&0x6474_e552u32.to_le_bytes());
        hdr[80..88].copy_from_slice(&0x2000u64.to_le_bytes()); // p_vaddr
        hdr[104..112].copy_from_slice(&0x2800u64.to_le_bytes()); // p_memsz
    }
    assert_eq!(unsafe { find_relro_range(load_bias, 4096) }, Some((load_bias + 0x2000, 0x2000)));

    // Unaligned PT_GNU_RELRO start rounds UP and end rounds DOWN.
    unsafe {
        let hdr = core::slice::from_raw_parts_mut(elf_ptr, 4096);
        hdr[80..88].copy_from_slice(&0x2100u64.to_le_bytes()); // p_vaddr (unaligned)
        hdr[104..112].copy_from_slice(&0x2f00u64.to_le_bytes()); // raw_end = 0x5000
    }
    assert_eq!(unsafe { find_relro_range(load_bias, 4096) }, Some((load_bias + 0x3000, 0x2000)));

    // A valid ELF64 image with no PT_GNU_RELRO segment (as emitted by lld under
    // `-z relro` for zero-relocation release builds) succeeds as a no-op, while
    // invalid ELF headers or arguments fail closed with `Status::INVALID_ARGS`.
    unsafe {
        let hdr = core::slice::from_raw_parts_mut(elf_ptr, 4096);
        hdr[56..58].copy_from_slice(&0u16.to_le_bytes()); // e_phnum = 0
    }
    assert_eq!(unsafe { find_relro_range(load_bias, 4096) }, None);
    let (tmp_vmar_h, _) = with_kernel(|k| k.mint_vmar());
    let tmp_vmar = unsafe { Vmar::from_raw(tmp_vmar_h) };
    assert!(unsafe { visor_standalone::protect_relro(&tmp_vmar, load_bias, 4096) }.is_ok());
    with_kernel(|k| assert!(k.protect_calls.is_empty()));
    assert!(
        unsafe { visor_standalone::protect_relro(&tmp_vmar, 0, 4096) }
            == Err(vx_zx::Status::INVALID_ARGS)
    );
    assert!(
        unsafe { visor_standalone::protect_relro(&tmp_vmar, load_bias, 3000) }
            == Err(vx_zx::Status::INVALID_ARGS)
    );
    unsafe {
        let hdr = core::slice::from_raw_parts_mut(elf_ptr, 4096);
        hdr[0] = 0; // corrupt ELF magic
    }
    assert!(
        unsafe { visor_standalone::protect_relro(&tmp_vmar, load_bias, 4096) }
            == Err(vx_zx::Status::INVALID_ARGS)
    );
    unsafe {
        let hdr = core::slice::from_raw_parts_mut(elf_ptr, 4096);
        hdr[0] = 0x7f; // restore ELF magic
    }
    drop(tmp_vmar);

    // Restore page-aligned PT_GNU_RELRO (vaddr=0x2000, memsz=0x3000) for bootstrap_for_entry.
    unsafe {
        let hdr = core::slice::from_raw_parts_mut(elf_ptr, 4096);
        hdr[56..58].copy_from_slice(&1u16.to_le_bytes());
        hdr[80..88].copy_from_slice(&0x2000u64.to_le_bytes());
        hdr[104..112].copy_from_slice(&0x3000u64.to_le_bytes());
    }

    assert_eq!(unsafe { find_relro_range(load_bias, 4096) }, Some((load_bias + 0x2000, 0x3000)));

    let (vmar_root_h, vmar_root_id) = with_kernel(|k| k.mint_vmar());
    let msg = build_procargs_bytes(&[pa_hnd(PA_VMAR_ROOT, 0)], &[]);
    let boot = queue_bootstrap_channel(msg, vec![vmar_root_h]);

    let mut seed_bytes = [0u8; 8];
    vx_zx::cprng_draw(&mut seed_bytes);
    let mut cfg = StandaloneConfig::DEFAULT;
    cfg.hash_seed = u64::from_le_bytes(seed_bytes);

    let mut scs_base = 0usize;
    let (rt_ptr, rt_len) =
        unsafe { StandaloneRuntime::bootstrap_for_entry(boot, load_bias, cfg, &mut scs_base) }
            .expect("bootstrap_for_entry");
    assert!(!rt_ptr.is_null());
    assert!(rt_len >= runtime_region_bytes(4096).unwrap());
    assert_ne!(scs_base, 0);
    assert_eq!(scs_base % 4096, 0);
    assert_eq!(__vx_hash_seed(), cfg.hash_seed);
    assert_ne!(__vx_hash_seed(), visor_standalone::DEFAULT_HASH_SEED);

    with_kernel(|k| {
        assert_eq!(
            k.protect_calls,
            vec![(vmar_root_id, ZX_VM_PERM_READ, load_bias + 0x2000, 0x3000)]
        );
    });

    // Clean up FLS + runtime region + guarded SCS region for leak check.
    unsafe { teardown_current_standalone() };
    let vmar_root_cleanup = with_kernel(|k| {
        let h = k.mint(MockObjKind::Vmar(vmar_root_id));
        unsafe { Vmar::from_raw(h) }
    });
    unsafe {
        assert!(visor_region::free_region(&vmar_root_cleanup, rt_ptr as usize, rt_len).is_ok());
        assert!(
            visor_region::free_region(
                &vmar_root_cleanup,
                scs_base,
                GUARDED_SHADOW_CALL_STACK_BYTES
            )
            .is_ok()
        );
    }
    drop(vmar_root_cleanup);
    unsafe { dealloc(elf_ptr, elf_layout) };
    with_kernel(|k| k.assert_zero_leaks());
}
