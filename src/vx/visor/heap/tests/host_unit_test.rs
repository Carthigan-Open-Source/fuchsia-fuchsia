// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Comprehensive host unit tests for `//src/vx/visor/heap` mocking Zircon
//! VMO/VMAR/page-size syscalls with real page-aligned host backing memory,
//! strict handle/mapping leak checks, and `VisorContext` FLS integration.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ptr::{NonNull, null_mut};

use visor_abi::{FiberId, ProgramId, TenantId, VisorContext, VisorMode, set_current_context};
use visor_heap::{
    __vx_alloc, __vx_dealloc, __vx_hash_seed, FALLBACK_HASH_SEED, Heap, HeapError,
    MAX_LARGE_ALLOCS, MAX_SLABS, MAX_TENANTS, class_block_size, size_to_class,
};
use visor_region::MAX_PAGE_SIZE;
use vx_types::{
    ZX_ERR_BAD_HANDLE, ZX_ERR_INVALID_ARGS, ZX_ERR_NO_MEMORY, ZX_OK, ZX_VM_SPECIFIC, ZxHandle,
    ZxStatus, ZxVaddr, ZxVmOption,
};
use vx_zx::{Handle, Vmar};

struct BackingRegion {
    vmar: ZxHandle,
    raw_base: usize,
    total_len: usize,
    layout: Layout,
    live_pages: BTreeSet<usize>,
}

struct ChildVmarSlot {
    parent_vmar: ZxHandle,
    raw_base: usize,
    total_len: usize,
    layout: Layout,
    mapped: bool,
}

struct MockHeapKernel {
    page_size: u32,
    next_handle: ZxHandle,
    live_vmos: BTreeMap<ZxHandle, u64>,
    live_child_vmars: BTreeMap<ZxHandle, ChildVmarSlot>,
    live_regions: Vec<BackingRegion>,
    vmo_create_count: usize,
    vmar_map_count: usize,
    vmar_unmap_count: usize,
    fail_vmo_create_after: Option<usize>,
    fail_vmar_map_after: Option<usize>,
}

impl Default for MockHeapKernel {
    fn default() -> Self {
        Self {
            page_size: 4096,
            next_handle: 100,
            live_vmos: BTreeMap::new(),
            live_child_vmars: BTreeMap::new(),
            live_regions: Vec::new(),
            vmo_create_count: 0,
            vmar_map_count: 0,
            vmar_unmap_count: 0,
            fail_vmo_create_after: None,
            fail_vmar_map_after: None,
        }
    }
}

impl MockHeapKernel {
    fn reset(&mut self, page_size: u32) {
        for reg in self.live_regions.drain(..) {
            unsafe { dealloc(reg.raw_base as *mut u8, reg.layout) };
        }
        for (_, child) in core::mem::take(&mut self.live_child_vmars) {
            if !child.mapped {
                unsafe { dealloc(child.raw_base as *mut u8, child.layout) };
            }
        }
        *self = Self::default();
        self.page_size = page_size;
    }

    fn total_mapped_pages(&self) -> usize {
        self.live_regions.iter().map(|r| r.live_pages.len()).sum()
    }
}

thread_local! {
    static KERNEL: RefCell<MockHeapKernel> = RefCell::new(MockHeapKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockHeapKernel) -> R) -> R {
    KERNEL.with(|k| f(&mut k.borrow_mut()))
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_system_get_page_size() -> u32 {
    with_kernel(|k| k.page_size)
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_handle_close(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        k.live_vmos.remove(&handle);
        k.live_child_vmars.remove(&handle);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_allocate(
    parent_vmar: ZxHandle,
    _options: ZxVmOption,
    _offset: usize,
    size: usize,
    child_vmar: *mut ZxHandle,
    child_addr: *mut ZxVaddr,
) -> ZxStatus {
    with_kernel(|k| {
        let ps = k.page_size as usize;
        if ps == 0 || !ps.is_power_of_two() || size == 0 || (size & (ps - 1)) != 0 {
            return ZX_ERR_INVALID_ARGS;
        }
        let layout = Layout::from_size_align(size, ps).expect("valid host layout");
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return ZX_ERR_NO_MEMORY;
        }
        let raw_base = ptr as usize;
        let h = k.next_handle;
        k.next_handle += 1;
        k.live_child_vmars.insert(
            h,
            ChildVmarSlot { parent_vmar, raw_base, total_len: size, layout, mapped: false },
        );
        unsafe {
            *child_vmar = h;
            *child_addr = raw_base;
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_destroy(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if let Some(child) = k.live_child_vmars.remove(&handle) {
            if !child.mapped {
                unsafe { dealloc(child.raw_base as *mut u8, child.layout) };
            }
            return ZX_OK;
        }
        ZX_ERR_BAD_HANDLE
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmo_create(size: u64, _options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if let Some(limit) = k.fail_vmo_create_after {
            if k.vmo_create_count >= limit {
                return ZX_ERR_NO_MEMORY;
            }
        }
        k.vmo_create_count += 1;
        let h = k.next_handle;
        k.next_handle += 1;
        k.live_vmos.insert(h, size);
        unsafe { *out = h };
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
        if let Some(limit) = k.fail_vmar_map_after {
            if k.vmar_map_count >= limit {
                return ZX_ERR_NO_MEMORY;
            }
        }
        let Some(&vmo_size) = k.live_vmos.get(&vmo_handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        let ps = k.page_size as usize;
        if ps == 0 || !ps.is_power_of_two() || len == 0 || (len & (ps - 1)) != 0 {
            return ZX_ERR_INVALID_ARGS;
        }
        if vmo_offset.saturating_add(len as u64) > vmo_size {
            return ZX_ERR_INVALID_ARGS;
        }
        if let Some(child) = k.live_child_vmars.get_mut(&handle) {
            if (options & ZX_VM_SPECIFIC) == 0 || vmar_offset.saturating_add(len) > child.total_len
            {
                return ZX_ERR_INVALID_ARGS;
            }
            let raw_base = child.raw_base;
            let total_len = child.total_len;
            let layout = child.layout;
            let parent_vmar = child.parent_vmar;
            child.mapped = true;
            let mut live_pages = BTreeSet::new();
            let mut off = 0usize;
            while off < len {
                live_pages.insert(raw_base + vmar_offset + off);
                off += ps;
            }
            k.live_regions.push(BackingRegion {
                vmar: parent_vmar,
                raw_base,
                total_len,
                layout,
                live_pages,
            });
            k.vmar_map_count += 1;
            unsafe { *mapped_addr = raw_base + vmar_offset };
            return ZX_OK;
        }
        let layout = Layout::from_size_align(len, ps).expect("valid host layout");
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
            vmar: handle,
            raw_base,
            total_len: len,
            layout,
            live_pages,
        });
        k.vmar_map_count += 1;
        unsafe { *mapped_addr = raw_base };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_unmap(handle: ZxHandle, addr: ZxVaddr, len: usize) -> ZxStatus {
    with_kernel(|k| {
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
            r.vmar == handle && addr >= r.raw_base && addr + len <= r.raw_base + r.total_len
        }) else {
            return ZX_ERR_INVALID_ARGS;
        };
        if addr == k.live_regions[pos].raw_base && len == k.live_regions[pos].total_len {
            k.live_regions[pos].live_pages.clear();
        } else {
            let mut off = 0usize;
            while off < len {
                if !k.live_regions[pos].live_pages.remove(&(addr + off)) {
                    return ZX_ERR_INVALID_ARGS;
                }
                off += ps;
            }
        }
        if k.live_regions[pos].live_pages.is_empty() {
            let reg = k.live_regions.remove(pos);
            unsafe { dealloc(reg.raw_base as *mut u8, reg.layout) };
        }
        k.vmar_unmap_count += 1;
        ZX_OK
    })
}

fn dummy_compact_vmar(raw: ZxHandle) -> Vmar {
    Vmar::from(unsafe { Handle::from_raw_unchecked(raw) })
}

fn new_initialized_heap(page_size: u32) -> Box<Heap> {
    with_kernel(|k| k.reset(page_size));
    let mut heap = Box::new(Heap::empty());
    heap.init_with_vmar(dummy_compact_vmar(42)).expect("init_with_vmar");
    heap
}

fn assert_no_kernel_leaks() {
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty(), "leaked VMO handles: {:?}", k.live_vmos);
        assert!(
            k.live_child_vmars.is_empty(),
            "leaked child VMAR handles: {}",
            k.live_child_vmars.len()
        );
        assert!(
            k.live_regions.is_empty(),
            "leaked VMAR mappings: {} regions ({} pages)",
            k.live_regions.len(),
            k.total_mapped_pages()
        );
    });
}

/// RAII guard restoring `tpidr_el0` FLS to null even if a test assertion panics.
struct FlsResetGuard;

impl Drop for FlsResetGuard {
    fn drop(&mut self) {
        unsafe { set_current_context(null_mut()) };
    }
}

#[test]
fn test_size_class_mapping_exhaustive() {
    assert_eq!(size_to_class(0), None);
    assert_eq!(size_to_class(4097), None);
    let expected = [
        (1, 0, 32),
        (31, 0, 32),
        (32, 0, 32),
        (33, 1, 64),
        (64, 1, 64),
        (65, 2, 128),
        (128, 2, 128),
        (129, 3, 256),
        (256, 3, 256),
        (257, 4, 512),
        (512, 4, 512),
        (513, 5, 1024),
        (1024, 5, 1024),
        (1025, 6, 2048),
        (2048, 6, 2048),
        (2049, 7, 4096),
        (4096, 7, 4096),
    ];
    for (sz, cls, bsz) in expected {
        assert_eq!(size_to_class(sz), Some(cls), "size {sz}");
        assert_eq!(class_block_size(cls), bsz, "class {cls}");
    }
    assert_eq!(class_block_size(8), 0);
}

#[test]
fn test_all_size_classes_32_to_4096_and_alignment() {
    for &ps in &[4096u32, 16384u32, 65536u32] {
        let mut heap = new_initialized_heap(ps);
        let t0 = TenantId(0);
        heap.register_tenant(t0, 1 << 20).unwrap();

        let cases: &[(usize, usize, usize)] = &[
            (1, 1, 32),
            (32, 8, 32),
            (33, 8, 64),
            (64, 64, 64),
            (100, 16, 128),
            (16, 256, 256),
            (300, 8, 512),
            (700, 128, 1024),
            (1500, 32, 2048),
            (3000, 64, 4096),
            (1, 4096, 4096),
        ];

        let mut ptrs: Vec<(NonNull<u8>, usize, usize, u8)> = Vec::new();
        let mut expected_used = 0usize;
        for (i, &(size, align, expected_class_bytes)) in cases.iter().enumerate() {
            let ptr = heap.alloc(t0, size, align).expect("slab alloc");
            let addr = ptr.as_ptr() as usize;
            assert_eq!(addr & (align - 1), 0, "unaligned ptr for size={size} align={align}");
            assert_eq!(
                addr & (expected_class_bytes - 1),
                0,
                "not naturally aligned to class {expected_class_bytes}"
            );
            let pattern = (0xA0u8).wrapping_add(i as u8);
            unsafe { core::ptr::write_bytes(ptr.as_ptr(), pattern, size) };
            expected_used += expected_class_bytes;
            assert_eq!(heap.tenant_used_bytes(t0), expected_used);
            ptrs.push((ptr, size, align, pattern));
        }

        for &(ptr, size, _align, pattern) in &ptrs {
            let slice = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), size) };
            assert!(slice.iter().all(|&b| b == pattern), "payload corrupted");
        }

        for (ptr, size, align, _pattern) in ptrs {
            unsafe { heap.free(t0, ptr, size, align).expect("slab free") };
        }
        assert_eq!(heap.tenant_used_bytes(t0), 0);
        assert_eq!(heap.tenant_slab_count(t0), 0);
        assert_eq!(heap.active_slabs(), 0);
        assert_no_kernel_leaks();
        heap.destroy().unwrap();
    }
}

#[test]
fn test_large_guarded_vmo_allocations_across_page_sizes() {
    for &ps in &[4096u32, 16384u32, 65536u32] {
        let mut heap = new_initialized_heap(ps);
        let t = TenantId(3);
        heap.register_tenant(t, 4 << 20).unwrap();

        let ps_usize = ps as usize;
        let p1 = heap.alloc(t, 4097, 8).expect("large 4097");
        let expected_len1 = (4097 + ps_usize - 1) & !(ps_usize - 1);
        assert_eq!((p1.as_ptr() as usize) & (ps_usize - 1), 0);
        assert_eq!(heap.tenant_used_bytes(t), expected_len1);
        assert_eq!(heap.tenant_large_count(t), 1);
        assert_eq!(heap.active_large(), 1);
        assert_eq!(heap.active_slabs(), 0);
        with_kernel(|k| {
            assert!(k.live_vmos.is_empty());
            assert_eq!(k.total_mapped_pages(), expected_len1 / ps_usize);
        });

        unsafe { core::ptr::write_bytes(p1.as_ptr(), 0x5Au8, expected_len1) };

        let p2 = heap.alloc(t, 128, ps_usize).expect("align==page_size");
        assert_eq!((p2.as_ptr() as usize) & (ps_usize - 1), 0);
        assert_eq!(heap.alloc(t, 128, ps_usize * 2), Err(HeapError::InvalidArgs));

        assert_eq!(
            unsafe { heap.free(t, p1, expected_len1 + ps_usize, 8) },
            Err(HeapError::InvalidPointer)
        );

        let slice1 = unsafe { core::slice::from_raw_parts(p1.as_ptr(), expected_len1) };
        assert!(slice1.iter().all(|&b| b == 0x5Au8));
        unsafe { heap.free(t, p1, 4097, 8).expect("free p1") };
        unsafe { heap.free(t, p2, 128, ps_usize).expect("free p2") };
        assert_eq!(heap.tenant_used_bytes(t), 0);
        assert_eq!(heap.tenant_large_count(t), 0);
        assert_eq!(heap.active_large(), 0);
        assert_no_kernel_leaks();
        heap.destroy().unwrap();
    }
}

#[test]
fn test_invalid_page_sizes_and_arguments() {
    for bad_ps in [0u32, 2048, 4097, 12288, (MAX_PAGE_SIZE as u32) * 2] {
        with_kernel(|k| k.reset(bad_ps));
        let mut heap = Box::new(Heap::empty());
        assert_eq!(heap.init_with_vmar(dummy_compact_vmar(77)), Err(HeapError::InvalidArgs));
        assert_eq!(heap.page_size(), 0);
        assert_eq!(heap.register_tenant(TenantId(0), 4096), Err(HeapError::NotInitialized));
    }

    let mut heap = new_initialized_heap(4096);
    assert_eq!(heap.alloc(TenantId(0), 32, 8), Err(HeapError::InvalidTenant));
    assert_eq!(
        heap.register_tenant(TenantId(MAX_TENANTS as u16), 4096),
        Err(HeapError::InvalidTenant)
    );
    heap.register_tenant(TenantId(1), 4096).unwrap();
    assert_eq!(heap.register_tenant(TenantId(1), 4096), Err(HeapError::TenantAlreadyRegistered));
    assert_eq!(heap.alloc(TenantId(1), 0, 8), Err(HeapError::InvalidArgs));
    assert_eq!(heap.alloc(TenantId(1), 32, 0), Err(HeapError::InvalidArgs));
    assert_eq!(heap.alloc(TenantId(1), 32, 3), Err(HeapError::InvalidArgs));
    assert_eq!(heap.alloc(TenantId(1), usize::MAX, 8), Err(HeapError::OutOfMemory));
    assert_no_kernel_leaks();
    heap.destroy().unwrap();
}

#[test]
fn test_multi_tenant_quota_enforcement() {
    let mut heap = new_initialized_heap(4096);
    let ta = TenantId(1);
    let tb = TenantId(2);
    heap.register_tenant(ta, 128).unwrap();
    heap.register_tenant(tb, 8192).unwrap();

    let a1 = heap.alloc(ta, 64, 8).unwrap();
    let a2 = heap.alloc(ta, 64, 8).unwrap();
    assert_eq!(heap.tenant_used_bytes(ta), 128);
    assert_eq!(heap.tenant_quota_bytes(ta), 128);

    // Next allocation fails with QuotaExceeded without mapping any VMO.
    let maps_before = with_kernel(|k| k.vmar_map_count);
    assert_eq!(heap.alloc(ta, 32, 8), Err(HeapError::QuotaExceeded));
    assert_eq!(heap.alloc(ta, 5000, 8), Err(HeapError::QuotaExceeded));
    assert_eq!(with_kernel(|k| k.vmar_map_count), maps_before);
    assert_eq!(heap.tenant_used_bytes(ta), 128);

    // Tenant B is unaffected by Tenant A hitting quota.
    let b1 = heap.alloc(tb, 5000, 8).unwrap();
    assert_eq!(heap.tenant_used_bytes(tb), 8192);
    assert_eq!(heap.alloc(tb, 32, 8), Err(HeapError::QuotaExceeded));

    // Freeing restores quota and reuses the freed block in O(1).
    unsafe { heap.free(ta, a1, 64, 8).unwrap() };
    assert_eq!(heap.tenant_used_bytes(ta), 64);
    let a3 = heap.alloc(ta, 64, 8).unwrap();
    assert_eq!(a3, a1, "freed block should be reused in O(1)");
    assert_eq!(heap.tenant_used_bytes(ta), 128);

    heap.set_tenant_quota(ta, 256).unwrap();
    let a4 = heap.alloc(ta, 128, 8).unwrap();
    assert_eq!(heap.tenant_used_bytes(ta), 256);

    unsafe {
        heap.free(ta, a2, 64, 8).unwrap();
        heap.free(ta, a3, 64, 8).unwrap();
        heap.free(ta, a4, 128, 8).unwrap();
        heap.free(tb, b1, 5000, 8).unwrap();
    }
    assert_no_kernel_leaks();
    heap.destroy().unwrap();
}

#[test]
fn test_cross_tenant_non_interference_and_isolation() {
    let mut heap = new_initialized_heap(4096);
    let ta = TenantId(5);
    let tb = TenantId(6);
    heap.register_tenant(ta, 1 << 20).unwrap();
    heap.register_tenant(tb, 1 << 20).unwrap();

    let a_slab = heap.alloc(ta, 64, 8).unwrap();
    let b_slab = heap.alloc(tb, 64, 8).unwrap();
    let a_large = heap.alloc(ta, 8192, 8).unwrap();
    let b_large = heap.alloc(tb, 8192, 8).unwrap();

    // Separate tenants NEVER share slab pages.
    assert_ne!((a_slab.as_ptr() as usize) & !4095, (b_slab.as_ptr() as usize) & !4095);

    unsafe {
        core::ptr::write_bytes(a_slab.as_ptr(), 0x11, 64);
        core::ptr::write_bytes(b_slab.as_ptr(), 0x22, 64);
        core::ptr::write_bytes(a_large.as_ptr(), 0x33, 8192);
        core::ptr::write_bytes(b_large.as_ptr(), 0x44, 8192);
    }

    // Tenant B cannot free Tenant A's slab or large pointers (and vice versa).
    assert_eq!(unsafe { heap.free(tb, a_slab, 64, 8) }, Err(HeapError::InvalidPointer));
    assert_eq!(unsafe { heap.free(tb, a_large, 8192, 8) }, Err(HeapError::InvalidPointer));
    assert_eq!(unsafe { heap.free(ta, b_slab, 64, 8) }, Err(HeapError::InvalidPointer));
    assert_eq!(unsafe { heap.free(ta, b_large, 8192, 8) }, Err(HeapError::InvalidPointer));

    // Reclaiming Tenant A leaves Tenant B's allocations and data 100% untouched.
    heap.reclaim_tenant(ta).unwrap();
    assert_eq!(heap.tenant_used_bytes(ta), 0);
    assert_eq!(heap.tenant_slab_count(ta), 0);
    assert_eq!(heap.tenant_used_bytes(tb), 64 + 8192);
    assert_eq!(heap.tenant_slab_count(tb), 1);
    assert_eq!(heap.active_slabs(), 1);
    assert_eq!(heap.active_large(), 1);

    unsafe {
        assert!(core::slice::from_raw_parts(b_slab.as_ptr(), 64).iter().all(|&x| x == 0x22));
        assert!(core::slice::from_raw_parts(b_large.as_ptr(), 8192).iter().all(|&x| x == 0x44));
    }

    heap.reclaim_tenant(tb).unwrap();
    assert_eq!(heap.tenant_used_bytes(tb), 0);
    assert_eq!(heap.active_slabs(), 0);
    assert_eq!(heap.active_large(), 0);
    assert_no_kernel_leaks();
    heap.destroy().unwrap();
}

#[test]
fn test_reuse_after_free_and_multi_slab_transitions() {
    let mut heap = new_initialized_heap(4096);
    let t = TenantId(9);
    heap.register_tenant(t, 1 << 20).unwrap();

    // Class 6 (2048B) holds exactly 2 blocks per 4 KiB slab page.
    let p0 = heap.alloc(t, 2048, 8).unwrap();
    let p1 = heap.alloc(t, 2048, 8).unwrap();
    assert_eq!(heap.active_slabs(), 1);
    assert_eq!(heap.tenant_slab_count(t), 1);

    // Slab #1 is now full; 3rd alloc spills to slab #2.
    let p2 = heap.alloc(t, 2048, 8).unwrap();
    let p3 = heap.alloc(t, 2048, 8).unwrap();
    assert_eq!(heap.active_slabs(), 2);

    // Freeing one block from full slab #1 re-links it onto class_heads; next alloc reuses p0.
    let maps_before = with_kernel(|k| k.vmar_map_count);
    unsafe { heap.free(t, p0, 2048, 8).unwrap() };
    let p0_reused = heap.alloc(t, 2048, 8).unwrap();
    assert_eq!(p0_reused, p0);
    assert_eq!(with_kernel(|k| k.vmar_map_count), maps_before);

    // Exercise EmptyFromFull (4096B = 1 block/slab) and Knuth backward-shift deletion.
    let mut slabs_4k = Vec::new();
    for i in 0..32u8 {
        let p = heap.alloc(t, 4096, 8).unwrap();
        unsafe { core::ptr::write_bytes(p.as_ptr(), i, 4096) };
        slabs_4k.push((p, i));
    }
    assert_eq!(heap.active_slabs(), 34);

    for i in (0..32).step_by(2) {
        unsafe { heap.free(t, slabs_4k[i].0, 4096, 8).unwrap() };
    }
    assert_eq!(heap.active_slabs(), 18);

    for i in (1..32).step_by(2) {
        let (p, pat) = slabs_4k[i];
        unsafe {
            assert!(core::slice::from_raw_parts(p.as_ptr(), 4096).iter().all(|&b| b == pat));
            heap.free(t, p, 4096, 8).unwrap();
        }
    }
    // Exercise EmptyFromPartial on 2048B slabs.
    unsafe {
        heap.free(t, p0_reused, 2048, 8).unwrap();
        heap.free(t, p1, 2048, 8).unwrap();
        heap.free(t, p2, 2048, 8).unwrap();
        heap.free(t, p3, 2048, 8).unwrap();
    }
    assert_eq!(heap.tenant_used_bytes(t), 0);
    assert_eq!(heap.tenant_slab_count(t), 0);
    assert_eq!(heap.active_slabs(), 0);
    assert_no_kernel_leaks();
    heap.destroy().unwrap();
}

#[test]
fn test_c_abi_fls_alloc_dealloc_and_hash_seed() {
    let _guard = FlsResetGuard;
    unsafe { set_current_context(null_mut()) };

    // Null FLS context: safe fallback seed, null alloc, no-op dealloc.
    assert_eq!(__vx_hash_seed(), FALLBACK_HASH_SEED);
    assert!(unsafe { __vx_alloc(64, 8) }.is_null());
    unsafe { __vx_dealloc(null_mut(), 64, 8) };

    let mut heap = new_initialized_heap(4096);
    let ta = TenantId(11);
    let tb = TenantId(12);
    heap.register_tenant(ta, 16384).unwrap();
    heap.register_tenant(tb, 16384).unwrap();

    // Context with null heap pointer fails safely.
    let mut ctx_null_heap = VisorContext::new(
        VisorMode::GuestFiber,
        ta,
        ProgramId(1),
        FiberId(1),
        0x1111_2222_3333_4444,
    );
    unsafe { set_current_context(&mut ctx_null_heap as *mut VisorContext) };
    assert_eq!(__vx_hash_seed(), 0x1111_2222_3333_4444);
    assert!(unsafe { __vx_alloc(32, 8) }.is_null());

    // Valid FLS context for Tenant A.
    let mut ctx_a = VisorContext::new(
        VisorMode::GuestFiber,
        ta,
        ProgramId(1),
        FiberId(1),
        0xCAFE_BABE_DEAD_BEEF,
    );
    ctx_a.set_heap_typed(&mut *heap as *mut Heap);

    let mut ctx_b = VisorContext::new(VisorMode::StandaloneRoot, tb, ProgramId(2), FiberId(2), 0);
    ctx_b.set_heap_typed(&mut *heap as *mut Heap);

    unsafe { set_current_context(&mut ctx_a as *mut VisorContext) };
    assert_eq!(__vx_hash_seed(), 0xCAFE_BABE_DEAD_BEEF);

    let p_slab = unsafe { __vx_alloc(48, 8) };
    assert!(!p_slab.is_null());
    assert_eq!(visor_abi::current_context(), &mut ctx_a as *mut VisorContext);
    let p_large = unsafe { __vx_alloc(8192, 16) };
    assert!(!p_large.is_null());
    assert_eq!(visor_abi::current_context(), &mut ctx_a as *mut VisorContext);
    assert_eq!(heap.tenant_used_bytes(ta), 64 + 8192);

    // Quota exceeded returns null cleanly via `__vx_alloc` and restores FLS context.
    assert!(unsafe { __vx_alloc(12000, 8) }.is_null());
    assert_eq!(visor_abi::current_context(), &mut ctx_a as *mut VisorContext);

    unsafe {
        core::ptr::write_bytes(p_slab, 0xAB, 48);
        core::ptr::write_bytes(p_large, 0xEF, 8192);
    }

    // Switch FLS to Tenant B: explicit zero seed is returned verbatim, and
    // Tenant B cannot free Tenant A's pointers via `__vx_dealloc`.
    unsafe { set_current_context(&mut ctx_b as *mut VisorContext) };
    assert_eq!(__vx_hash_seed(), 0);
    let p_b = unsafe { __vx_alloc(64, 8) };
    assert!(!p_b.is_null());
    assert_ne!((p_slab as usize) & !4095, (p_b as usize) & !4095);
    unsafe {
        __vx_dealloc(p_slab, 48, 8);
        __vx_dealloc(p_large, 8192, 16);
    }
    assert_eq!(heap.tenant_used_bytes(ta), 64 + 8192);
    assert_eq!(heap.tenant_used_bytes(tb), 64);

    // Misaligned FLS context pointer fails safely without dereferencing.
    let misaligned = ((&mut ctx_b as *mut VisorContext) as usize + 1) as *mut VisorContext;
    unsafe { set_current_context(misaligned) };
    assert_eq!(__vx_hash_seed(), FALLBACK_HASH_SEED);
    assert!(unsafe { __vx_alloc(32, 8) }.is_null());
    unsafe { __vx_dealloc(p_b, 64, 8) };
    assert_eq!(heap.tenant_used_bytes(tb), 64);

    // Free Tenant B and Tenant A allocations under their respective FLS contexts.
    unsafe {
        set_current_context(&mut ctx_b as *mut VisorContext);
        __vx_dealloc(p_b, 64, 8);
        set_current_context(&mut ctx_a as *mut VisorContext);
        __vx_dealloc(p_slab, 48, 8);
        __vx_dealloc(p_large, 8192, 16);
        set_current_context(null_mut());
    }

    assert_eq!(heap.tenant_used_bytes(ta), 0);
    assert_eq!(heap.tenant_used_bytes(tb), 0);
    assert_eq!(heap.active_slabs(), 0);
    assert_eq!(heap.active_large(), 0);
    assert_no_kernel_leaks();
    heap.destroy().unwrap();
}

#[test]
fn test_reclaim_tenant_all_classes_and_oom_rollback() {
    let mut heap = new_initialized_heap(4096);
    let t = TenantId(15);
    heap.register_tenant(t, 2 << 20).unwrap();

    for shift in 5..=12 {
        let sz = 1usize << shift;
        let _ = heap.alloc(t, sz, 8).unwrap();
        let _ = heap.alloc(t, sz, 8).unwrap();
    }
    let _ = heap.alloc(t, 5000, 8).unwrap();
    let _ = heap.alloc(t, 12288, 16).unwrap();
    let _ = heap.alloc(t, 20000, 64).unwrap();

    assert!(heap.tenant_used_bytes(t) > 0);
    assert!(heap.tenant_slab_count(t) >= 8);
    assert_eq!(heap.tenant_large_count(t), 3);

    heap.reclaim_tenant(t).unwrap();
    assert_eq!(heap.tenant_used_bytes(t), 0);
    assert_eq!(heap.tenant_slab_count(t), 0);
    assert_eq!(heap.tenant_large_count(t), 0);
    assert_eq!(heap.active_slabs(), 0);
    assert_eq!(heap.active_large(), 0);
    assert_no_kernel_leaks();

    let p = heap.alloc(t, 128, 8).unwrap();
    assert_eq!(heap.tenant_used_bytes(t), 128);
    unsafe { heap.free(t, p, 128, 8).unwrap() };
    assert_no_kernel_leaks();

    // OOM rollback on zx_vmo_create failure: zero leaks.
    with_kernel(|k| k.fail_vmo_create_after = Some(k.vmo_create_count));
    assert_eq!(heap.alloc(t, 64, 8), Err(HeapError::OutOfMemory));
    assert_eq!(heap.alloc(t, 8192, 8), Err(HeapError::OutOfMemory));
    assert_eq!(heap.tenant_used_bytes(t), 0);
    assert_no_kernel_leaks();

    // OOM rollback on zx_vmar_map failure: zero leaks.
    with_kernel(|k| {
        k.fail_vmo_create_after = None;
        k.fail_vmar_map_after = Some(k.vmar_map_count);
    });
    assert_eq!(heap.alloc(t, 64, 8), Err(HeapError::OutOfMemory));
    assert_eq!(heap.alloc(t, 8192, 8), Err(HeapError::OutOfMemory));
    assert_eq!(heap.tenant_used_bytes(t), 0);
    assert_no_kernel_leaks();

    heap.destroy().unwrap();
}

#[test]
fn test_descriptor_pool_exhaustion_unregister_destroy_and_drop() {
    let mut heap = new_initialized_heap(4096);
    let t0 = TenantId(0);
    let t1 = TenantId(1);
    heap.register_tenant(t0, 64 << 20).unwrap();
    heap.register_tenant(t1, 64 << 20).unwrap();

    let mut slab_ptrs = Vec::with_capacity(MAX_SLABS);
    for _ in 0..MAX_SLABS {
        slab_ptrs.push(heap.alloc(t0, 4096, 8).unwrap());
    }
    assert_eq!(heap.active_slabs() as usize, MAX_SLABS);
    assert_eq!(heap.alloc(t1, 32, 8), Err(HeapError::OutOfMemory));

    unsafe { heap.free(t0, slab_ptrs.pop().unwrap(), 4096, 8).unwrap() };
    let _p_t1 = heap.alloc(t1, 32, 8).unwrap();
    assert_eq!(heap.active_slabs() as usize, MAX_SLABS);

    for _ in 0..MAX_LARGE_ALLOCS {
        let _ = heap.alloc(t0, 8192, 8).unwrap();
    }
    assert_eq!(heap.active_large() as usize, MAX_LARGE_ALLOCS);
    assert_eq!(heap.alloc(t1, 8192, 8), Err(HeapError::OutOfMemory));

    heap.unregister_tenant(t0).unwrap();
    assert_eq!(heap.active_slabs(), 1);
    assert_eq!(heap.active_large(), 0);
    assert_eq!(heap.alloc(t0, 32, 8), Err(HeapError::InvalidTenant));
    assert_eq!(heap.tenant_used_bytes(t1), 32);

    heap.register_tenant(t0, 1 << 20).unwrap();
    let _ = heap.alloc(t0, 128, 8).unwrap();
    let _ = heap.alloc(t0, 16384, 8).unwrap();
    let _ = heap.alloc(t1, 16384, 8).unwrap();

    // Verify RAII `Drop` reclaims all remaining slabs & large VMOs with zero leaks.
    drop(heap);
    assert_no_kernel_leaks();
}
