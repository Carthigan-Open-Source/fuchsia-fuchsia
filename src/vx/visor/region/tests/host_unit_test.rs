// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host unit tests for `//src/vx/visor/region` covering:
//! - dynamic runtime page sizes (4 KiB, 16 KiB, 64 KiB, and invalid page sizes)
//!   in `alloc_guarded_region` and `free_region`,
//! - error rollback paths (VMO create failure, VMAR map failure, lower/upper
//!   guard-page unmap failure) with zero handle or mapping leaks,
//! - RAII `GuardedRegion` creation, slice/`Deref`/`DerefMut` access, automatic
//!   `Drop` unmap, explicit `unmap`, and `into_raw_parts`/`from_raw_parts`.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ptr::NonNull;

use visor_region::{
    GuardedRegion, MAX_PAGE_SIZE, MAX_REGION_BYTES, alloc_guarded_region,
    alloc_guarded_region_into, free_region,
};
use vx_types::{
    ZX_ERR_ACCESS_DENIED, ZX_ERR_BAD_HANDLE, ZX_ERR_INVALID_ARGS, ZX_ERR_NO_MEMORY, ZX_OK,
    ZX_VM_CAN_MAP_READ, ZX_VM_CAN_MAP_SPECIFIC, ZX_VM_CAN_MAP_WRITE, ZX_VM_SPECIFIC, ZxHandle,
    ZxStatus, ZxVaddr, ZxVmOption,
};
use vx_zx::{Handle, Status, Vmar};

/// Real page-aligned host allocation backing a mocked `zx_vmar_map` call so
/// `GuardedRegion` slice tests execute against valid RW memory without UB.
struct HostBacking {
    ptr: *mut u8,
    layout: Layout,
}

impl Drop for HostBacking {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was allocated with `alloc_zeroed(self.layout)`.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

#[derive(Default)]
struct MockRegionKernel {
    page_size: u32,
    next_handle: ZxHandle,
    live_vmos: BTreeSet<ZxHandle>,
    live_child_vmars: BTreeMap<ZxHandle, (usize, usize)>,
    destroyed_child_vmars: Vec<ZxHandle>,
    fixed_raw_base: Option<usize>,
    backings: Vec<HostBacking>,
    allocate_calls: Vec<(ZxHandle, ZxVmOption, usize, usize)>,
    allocate_errs: VecDeque<ZxStatus>,
    vmo_create_sizes: Vec<u64>,
    vmo_create_errs: VecDeque<ZxStatus>,
    map_calls: Vec<(ZxHandle, ZxVmOption, usize, ZxHandle, u64, usize)>,
    map_errs: VecDeque<ZxStatus>,
    unmap_calls: Vec<(ZxHandle, usize, usize)>,
    unmap_errs: VecDeque<ZxStatus>,
}

impl MockRegionKernel {
    fn reset_synthetic(&mut self, page_size: u32) {
        *self = Self::default();
        self.page_size = page_size;
        self.next_handle = 200;
        self.fixed_raw_base = Some(0x1000_0000);
    }

    fn reset_backed(&mut self, page_size: u32) {
        *self = Self::default();
        self.page_size = page_size;
        self.next_handle = 200;
        self.fixed_raw_base = None;
    }

    fn alloc_host_region(&mut self, len: usize) -> usize {
        let align = (self.page_size as usize).max(4096);
        let layout = Layout::from_size_align(len, align).expect("valid host layout");
        // SAFETY: `len > 0` and `align` is a power of two.
        let ptr = unsafe { alloc_zeroed(layout) };
        assert!(!ptr.is_null(), "host alloc_zeroed failed");
        let addr = ptr as usize;
        self.backings.push(HostBacking { ptr, layout });
        addr
    }
}

thread_local! {
    static KERNEL: RefCell<MockRegionKernel> = RefCell::new(MockRegionKernel::default());
}

fn with_kernel<R>(f: impl FnOnce(&mut MockRegionKernel) -> R) -> R {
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
    options: ZxVmOption,
    offset: usize,
    size: usize,
    child_vmar: *mut ZxHandle,
    child_addr: *mut ZxVaddr,
) -> ZxStatus {
    with_kernel(|k| {
        k.allocate_calls.push((parent_vmar, options, offset, size));
        if let Some(err) = k.allocate_errs.pop_front() {
            if err != ZX_OK {
                return err;
            }
        }
        let h = k.next_handle;
        k.next_handle += 1;
        let base = match k.fixed_raw_base {
            Some(b) => b,
            None => k.alloc_host_region(size),
        };
        k.live_child_vmars.insert(h, (base, size));
        // SAFETY: Caller provides valid writable out pointers.
        unsafe {
            *child_vmar = h;
            *child_addr = base;
        }
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_destroy(handle: ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        if !k.live_child_vmars.contains_key(&handle) {
            return ZX_ERR_BAD_HANDLE;
        }
        k.destroyed_child_vmars.push(handle);
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmo_create(size: u64, _options: u32, out: *mut ZxHandle) -> ZxStatus {
    with_kernel(|k| {
        k.vmo_create_sizes.push(size);
        if let Some(err) = k.vmo_create_errs.pop_front() {
            if err != ZX_OK {
                return err;
            }
        }
        let h = k.next_handle;
        k.next_handle += 1;
        k.live_vmos.insert(h);
        // SAFETY: Caller provides a valid writable `out` pointer.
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
        k.map_calls.push((handle, options, vmar_offset, vmo_handle, vmo_offset, len));
        if let Some(err) = k.map_errs.pop_front() {
            if err != ZX_OK {
                return err;
            }
        }
        let Some(&(child_base, child_size)) = k.live_child_vmars.get(&handle) else {
            return ZX_ERR_BAD_HANDLE;
        };
        if (options & ZX_VM_SPECIFIC) == 0 || vmar_offset.saturating_add(len) > child_size {
            return ZX_ERR_INVALID_ARGS;
        }
        let addr = child_base + vmar_offset;
        // SAFETY: Caller provides a valid writable `mapped_addr` pointer.
        unsafe { *mapped_addr = addr };
        ZX_OK
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn zx_vmar_unmap(handle: ZxHandle, addr: ZxVaddr, len: usize) -> ZxStatus {
    with_kernel(|k| {
        k.unmap_calls.push((handle, addr, len));
        k.unmap_errs.pop_front().unwrap_or(ZX_OK)
    })
}

fn dummy_vmar() -> Vmar {
    // SAFETY: Mock kernel uses raw handle `42` as a synthetic VMAR handle.
    Vmar::from(unsafe { Handle::from_raw_unchecked(42) })
}

#[test]
fn test_alloc_and_free_4k_page_size() {
    with_kernel(|k| k.reset_synthetic(4096));
    let vmar = dummy_vmar();

    let mut out_base = 0xDEAD_BEEFusize;
    assert!(alloc_guarded_region_into(&vmar, 2048, &mut out_base) == Err(Status::INVALID_ARGS));
    assert_eq!(out_base, 0);
    assert!(alloc_guarded_region(&vmar, 2048) == Err(Status::INVALID_ARGS));
    assert!(alloc_guarded_region(&vmar, 0) == Err(Status::INVALID_ARGS));
    assert!(alloc_guarded_region(&vmar, MAX_REGION_BYTES + 4096) == Err(Status::INVALID_ARGS));

    let base = alloc_guarded_region(&vmar, 8192).ok().unwrap();
    assert_eq!(base, 0x1000_0000 + 4096);
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty(), "temp VMO must be closed");
        assert!(k.live_child_vmars.is_empty(), "child VMAR handle must be closed");
        assert_eq!(
            k.allocate_calls,
            vec![(42, ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE | ZX_VM_CAN_MAP_SPECIFIC, 0, 16384)]
        );
        assert_eq!(k.vmo_create_sizes, vec![8192]);
        assert_eq!(k.map_calls.len(), 1);
        assert_eq!(k.map_calls[0].2, 4096); // SPECIFIC offset == lower guard page
        assert_eq!(k.map_calls[0].5, 8192);
        assert!(k.unmap_calls.is_empty());
    });

    assert!(unsafe { free_region(&vmar, 0, 8192) } == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, base + 2048, 8192) } == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, base, 0) } == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, usize::MAX - 4095, 8192) } == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, base, 8192) } == Ok(()));
    with_kernel(|k| assert_eq!(k.unmap_calls, vec![(42, base - 4096, 16384)]));
    let _ = vmar.into_raw();
}

#[test]
fn test_alloc_16k_and_rollback_paths() {
    with_kernel(|k| k.reset_synthetic(16384));
    let vmar = dummy_vmar();

    assert!(alloc_guarded_region(&vmar, 4096) == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, 0x1000_1000, 16384) } == Err(Status::INVALID_ARGS));
    assert!(unsafe { free_region(&vmar, 0x1000_0000, 4096) } == Err(Status::INVALID_ARGS));

    // Success path on 16 KiB kernel.
    let base = alloc_guarded_region(&vmar, 32768).ok().unwrap();
    assert_eq!(base, 0x1000_0000 + 16384);
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty());
        assert!(k.live_child_vmars.is_empty());
        assert_eq!(k.vmo_create_sizes, vec![32768]);
        assert_eq!(k.allocate_calls.last().unwrap().3, 65536);
        assert!(k.unmap_calls.is_empty());
    });

    // Child VMAR allocate failure leaks nothing and issues no VMO/map calls.
    with_kernel(|k| {
        k.allocate_errs.push_back(ZX_ERR_NO_MEMORY);
        k.vmo_create_sizes.clear();
        k.map_calls.clear();
    });
    assert!(alloc_guarded_region(&vmar, 32768) == Err(Status::NO_MEMORY));
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty());
        assert!(k.live_child_vmars.is_empty());
        assert!(k.vmo_create_sizes.is_empty());
        assert!(k.map_calls.is_empty());
    });

    // VMO creation failure destroys and closes the child VMAR cleanly.
    with_kernel(|k| {
        k.vmo_create_errs.push_back(ZX_ERR_NO_MEMORY);
        k.map_calls.clear();
        k.destroyed_child_vmars.clear();
    });
    assert!(alloc_guarded_region(&vmar, 32768) == Err(Status::NO_MEMORY));
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty());
        assert!(k.live_child_vmars.is_empty());
        assert_eq!(k.destroyed_child_vmars.len(), 1);
        assert!(k.map_calls.is_empty());
    });

    // VMAR map failure closes the temporary VMO AND destroys/closes the child VMAR.
    with_kernel(|k| {
        k.map_errs.push_back(ZX_ERR_ACCESS_DENIED);
        k.destroyed_child_vmars.clear();
    });
    assert!(alloc_guarded_region(&vmar, 32768) == Err(Status::ACCESS_DENIED));
    with_kernel(|k| {
        assert!(k.live_vmos.is_empty());
        assert!(k.live_child_vmars.is_empty());
        assert_eq!(k.destroyed_child_vmars.len(), 1);
        assert!(k.unmap_calls.is_empty());
    });

    assert!(unsafe { free_region(&vmar, base, 32768) } == Ok(()));
    with_kernel(|k| assert_eq!(k.unmap_calls, vec![(42, base - 16384, 65536)]));
    let _ = vmar.into_raw();
}

#[test]
fn test_invalid_runtime_page_sizes_rejected() {
    let vmar = dummy_vmar();
    for bad_ps in [0u32, 4097, 12288, (MAX_PAGE_SIZE as u32) * 2] {
        with_kernel(|k| k.reset_synthetic(bad_ps));
        assert!(alloc_guarded_region(&vmar, 65536) == Err(Status::INVALID_ARGS));
        assert!(unsafe { free_region(&vmar, 0x1000_0000, 65536) } == Err(Status::INVALID_ARGS));
        with_kernel(|k| {
            assert!(k.vmo_create_sizes.is_empty());
            assert!(k.unmap_calls.is_empty());
        });
    }
    // 64 KiB (MAX_PAGE_SIZE) is accepted.
    with_kernel(|k| k.reset_synthetic(MAX_PAGE_SIZE as u32));
    assert!(alloc_guarded_region(&vmar, MAX_PAGE_SIZE) == Ok(0x1000_0000 + MAX_PAGE_SIZE));
    let _ = vmar.into_raw();
}

#[test]
fn test_guarded_region_raii_and_slices() {
    with_kernel(|k| k.reset_backed(4096));
    let vmar = dummy_vmar();

    let expected_base;
    {
        let mut region = GuardedRegion::new(&vmar, 8192).ok().unwrap();
        expected_base = region.base();
        assert_eq!(region.len(), 8192);
        assert!(!region.is_empty());
        assert_eq!(region.as_ptr() as usize, expected_base);
        assert_eq!(region.as_mut_ptr() as usize, expected_base);
        assert_eq!(region.as_non_null().as_ptr() as usize, expected_base);

        // Fresh mapping is zero-filled and supports Deref/DerefMut/AsRef/AsMut.
        assert!(region.iter().all(|&b| b == 0));
        region[0] = 0xAA;
        region[8191] = 0x55;
        assert_eq!(region.as_ref()[0], 0xAA);
        assert_eq!(region.as_slice()[8191], 0x55);
        region.as_mut()[4096] = 0x77;
        assert_eq!(region[4096], 0x77);

        // Clear guard-page unmap calls before Drop.
        with_kernel(|k| {
            assert!(k.live_vmos.is_empty());
            k.unmap_calls.clear();
        });
    }
    // Drop must have automatically unmapped `[expected_base - 4096, expected_base + 12288)`.
    with_kernel(|k| assert_eq!(k.unmap_calls, vec![(42, expected_base - 4096, 16384)]));

    // Explicit `unmap()` reports status and does NOT double-unmap on drop.
    with_kernel(|k| k.unmap_calls.clear());
    let region = GuardedRegion::new(&vmar, 4096).ok().unwrap();
    let base2 = region.base();
    with_kernel(|k| {
        k.unmap_calls.clear();
        k.unmap_errs.push_back(ZX_ERR_ACCESS_DENIED);
    });
    assert!(region.unmap() == Err(Status::ACCESS_DENIED));
    with_kernel(|k| assert_eq!(k.unmap_calls, vec![(42, base2 - 4096, 12288)]));

    // `into_raw_parts()` suppresses Drop; `from_raw_parts()` re-adopts ownership.
    let region = GuardedRegion::new(&vmar, 4096).ok().unwrap();
    with_kernel(|k| k.unmap_calls.clear());
    let (raw_ptr, raw_len) = region.into_raw_parts();
    assert_eq!(raw_len, 4096);
    with_kernel(|k| assert!(k.unmap_calls.is_empty()));

    // `from_raw_parts()` validates length bounds, page alignment, and `base + len` overflow.
    assert!(
        unsafe { GuardedRegion::from_raw_parts(&vmar, raw_ptr, 0) }.err()
            == Some(Status::INVALID_ARGS)
    );
    assert!(
        unsafe { GuardedRegion::from_raw_parts(&vmar, raw_ptr, MAX_REGION_BYTES + 4096) }.err()
            == Some(Status::INVALID_ARGS)
    );
    let misaligned_base = NonNull::new(unsafe { raw_ptr.as_ptr().add(16) }).unwrap();
    assert!(
        unsafe { GuardedRegion::from_raw_parts(&vmar, misaligned_base, 4096) }.err()
            == Some(Status::INVALID_ARGS)
    );
    assert!(
        unsafe { GuardedRegion::from_raw_parts(&vmar, raw_ptr, 2048) }.err()
            == Some(Status::INVALID_ARGS)
    );
    let near_max = NonNull::new((usize::MAX - 4095) as *mut u8).unwrap();
    assert!(
        unsafe { GuardedRegion::from_raw_parts(&vmar, near_max, 8192) }.err()
            == Some(Status::INVALID_ARGS)
    );

    {
        let adopted =
            unsafe { GuardedRegion::from_raw_parts(&vmar, raw_ptr, raw_len) }.ok().unwrap();
        assert_eq!(adopted.base(), raw_ptr.as_ptr() as usize);
        assert_eq!(adopted.len(), 4096);
    }
    with_kernel(|k| assert_eq!(k.unmap_calls, vec![(42, raw_ptr.as_ptr() as usize - 4096, 12288)]));

    let _ = vmar.into_raw();
}
