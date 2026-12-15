// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::ptr::NonNull;
use zerocopy::{FromBytes, Immutable, IntoBytes};

/// Non-resizable anonymous VMO mapped read-write into the calling process's root VMAR.
///
/// Unmaps the root VMAR region on drop and accesses shared memory exclusively through `raw_memio`
/// raw-pointer primitives rather than Rust atomic references (`&Atomic*`). Rust's memory model
/// treats concurrent non-atomic accesses from another address space (such as untrusted userspace) to
/// an `&Atomic*` target as undefined behavior; `raw_memio` issues the required hardware load/store
/// and barrier instructions via inline assembly without creating Rust references into the shared
/// mapping.
#[derive(Debug)]
pub struct KernelMappedVmo {
    base: NonNull<u8>,
    len: usize,
    mapped_len: usize,
}

impl KernelMappedVmo {
    /// Allocates a non-resizable anonymous VMO rounded up to the system page size, assigns
    /// `name`, maps it read-write into the root VMAR, and returns `(Self, Vmo)` covering `len`
    /// logical bytes.
    ///
    /// Returns `INVALID_ARGS` if `len == 0` or `OUT_OF_RANGE` if `len` overflows page alignment.
    pub fn allocate(len: usize, name: &[u8]) -> Result<(Self, zx::Vmo), zx::Status> {
        if len == 0 {
            return Err(zx::Status::INVALID_ARGS);
        }
        let page_size = zx::system_get_page_size() as usize;
        let mapped_len = len.checked_next_multiple_of(page_size).ok_or(zx::Status::OUT_OF_RANGE)?;
        let mapped_len_u64 = u64::try_from(mapped_len).map_err(|_| zx::Status::OUT_OF_RANGE)?;
        let vmo = zx::Vmo::create(mapped_len_u64)?;
        starnix_logging::set_zx_name(&vmo, name);
        let mapped = Self::map_vmo(&vmo, len, mapped_len)?;
        Ok((mapped, vmo))
    }

    fn map_vmo(vmo: &zx::Vmo, len: usize, mapped_len: usize) -> Result<Self, zx::Status> {
        let addr = fuchsia_runtime::vmar_root_self().map(
            /* vmar_offset = */ 0,
            vmo,
            /* vmo_offset = */ 0,
            mapped_len,
            zx::VmarFlags::PERM_READ
                | zx::VmarFlags::PERM_WRITE
                | zx::VmarFlags::REQUIRE_NON_RESIZABLE,
        )?;
        let base = NonNull::new(std::ptr::with_exposed_provenance_mut::<u8>(addr))
            .expect("vmar map returned null");
        Ok(Self { base, len, mapped_len })
    }

    #[cfg(test)]
    fn map_vmo_for_test(vmo: &zx::Vmo, len: usize) -> Result<Self, zx::Status> {
        let page_size = zx::system_get_page_size() as usize;
        Self::map_vmo(vmo, len, len.next_multiple_of(page_size))
    }

    #[inline]
    fn u32_ptr_at(&self, offset: usize) -> Option<*mut u32> {
        if !offset.is_multiple_of(std::mem::align_of::<u32>()) {
            return None;
        }
        self.ptr_at(offset, std::mem::size_of::<u32>()).map(|p| p.cast::<u32>())
    }

    /// Loads a 4-byte-aligned `u32` at `offset` with acquire ordering, or returns `None` if
    /// `offset` is misaligned or out of bounds.
    #[inline]
    pub fn load_u32_acquire(&self, offset: usize) -> Option<u32> {
        let ptr = self.u32_ptr_at(offset)?.cast_const();
        // SAFETY: `u32_ptr_at` verified `ptr` is valid for reads within the live mapping and
        // 4-byte aligned.
        Some(unsafe { raw_memio::load_u32_acquire(ptr) })
    }

    /// Loads a 4-byte-aligned `u32` at `offset` with relaxed ordering, or returns `None` if
    /// `offset` is misaligned or out of bounds.
    #[inline]
    pub fn load_u32_relaxed(&self, offset: usize) -> Option<u32> {
        let ptr = self.u32_ptr_at(offset)?.cast_const();
        // SAFETY: `u32_ptr_at` verified `ptr` is valid for reads within the live mapping and
        // 4-byte aligned.
        Some(unsafe { raw_memio::load_u32_relaxed(ptr) })
    }

    /// Stores a 4-byte-aligned `u32` at `offset` with release ordering, or returns `None` if
    /// `offset` is misaligned or out of bounds.
    #[inline]
    pub fn store_u32_release(&mut self, offset: usize, value: u32) -> Option<()> {
        let ptr = self.u32_ptr_at(offset)?;
        // SAFETY: `u32_ptr_at` verified `ptr` is valid for writes within the live mapping and
        // 4-byte aligned.
        unsafe { raw_memio::store_u32_release(ptr, value) };
        Some(())
    }

    #[inline]
    fn ptr_at(&self, offset: usize, size: usize) -> Option<*mut u8> {
        let end = offset.checked_add(size)?;
        if end > self.len {
            return None;
        }
        // SAFETY: `offset .. end` lies within `0 .. self.len` of the live non-resizable root VMAR
        // mapping.
        Some(unsafe { self.base.as_ptr().add(offset) })
    }

    /// Reads a `T` at `offset` using naturally aligned raw-pointer inline-assembly loads, or
    /// returns `None` if `offset .. offset + size_of::<T>()` overflows or exceeds `self.len`.
    ///
    /// Transfers use relaxed ordering and are not single-copy atomic across chunks; callers must
    /// pair them with [`Self::load_u32_acquire`] / [`Self::store_u32_release`] when synchronizing
    /// with concurrent userspace accesses.
    #[inline]
    pub fn read_object_at<T: FromBytes>(&self, offset: usize) -> Option<T> {
        let src = self.ptr_at(offset, std::mem::size_of::<T>())?.cast_const();
        // SAFETY: `ptr_at` verified `src` is valid for reads of `size_of::<T>()` bytes within
        // the live non-resizable root VMAR mapping.
        Some(unsafe { raw_memio::read_object_relaxed(src) })
    }

    /// Writes a `T` at `offset` using naturally aligned raw-pointer inline-assembly stores, or
    /// returns `None` if `offset .. offset + size_of::<T>()` overflows or exceeds `self.len`.
    ///
    /// Transfers use relaxed ordering and are not single-copy atomic across chunks; callers must
    /// pair them with [`Self::load_u32_acquire`] / [`Self::store_u32_release`] when synchronizing
    /// with concurrent userspace accesses.
    #[inline]
    pub fn write_object_at<T: IntoBytes + Immutable>(
        &mut self,
        offset: usize,
        value: &T,
    ) -> Option<()> {
        let dst = self.ptr_at(offset, std::mem::size_of::<T>())?;
        // SAFETY: `ptr_at` verified `dst` is valid for writes of `size_of::<T>()` bytes within
        // the live non-resizable root VMAR mapping.
        unsafe { raw_memio::write_object_relaxed(dst, value) };
        Some(())
    }
}

// SAFETY: `KernelMappedVmo` owns its process-wide root VMAR mapping and can be transferred across
// threads within the process.
unsafe impl Send for KernelMappedVmo {}
// SAFETY: Shared `&self` access only performs raw-pointer inline assembly loads without creating
// Rust references into the shared mapping, while writes require `&mut self`.
unsafe impl Sync for KernelMappedVmo {}

impl Drop for KernelMappedVmo {
    fn drop(&mut self) {
        // SAFETY: The root VMAR range `[self.base .. self.base + self.mapped_len)` is owned by
        // this `KernelMappedVmo` and no references to it are ever created.
        let result = unsafe {
            fuchsia_runtime::vmar_root_self().unmap(self.base.addr().get(), self.mapped_len)
        };
        if let Err(err) = result {
            starnix_logging::log_error!("failed to unmap KernelMappedVmo: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fuchsia_runtime::vmar_root_self;
    use std::sync::{Arc, Barrier};
    use zerocopy::KnownLayout;

    #[repr(C)]
    #[derive(
        Debug, Default, Copy, Clone, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable,
    )]
    struct TestPair {
        a: u64,
        b: u32,
        c: u32,
    }

    #[repr(C)]
    #[derive(
        Debug, Default, Copy, Clone, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable,
    )]
    struct FourAlignedPair {
        a: u32,
        b: u32,
        c: u32,
        d: u32,
    }

    fn count_overlapping_mappings(
        infos: &[zx::MapInfo],
        range: &std::ops::Range<usize>,
        vmo_koid: zx::Koid,
    ) -> usize {
        infos
            .iter()
            .filter(|info| {
                info.details().as_mapping().is_some_and(|m| m.vmo_koid == vmo_koid)
                    && info.base < range.end
                    && range.start < info.base + info.size
            })
            .count()
    }

    #[test]
    fn kernel_mapped_vmo_bounds_alignment_and_unmap_on_drop() {
        let page_size = zx::system_get_page_size() as usize;
        assert_eq!(KernelMappedVmo::allocate(0, b"bad").unwrap_err(), zx::Status::INVALID_ARGS);
        assert_eq!(
            KernelMappedVmo::allocate(usize::MAX, b"bad").unwrap_err(),
            zx::Status::OUT_OF_RANGE
        );

        let resizable = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, page_size as u64)
            .expect("create resizable vmo");
        assert_eq!(
            KernelMappedVmo::map_vmo_for_test(&resizable, page_size).unwrap_err(),
            zx::Status::NOT_SUPPORTED
        );

        let (mut mapped, vmo) = KernelMappedVmo::allocate(48, b"test:vmo").expect("allocate vmo");
        assert_eq!(vmo.get_name().unwrap(), zx::Name::new_lossy("test:vmo"));
        let vmo_koid = vmo.koid().unwrap();
        let mapped_range = mapped.base.addr().get()..mapped.base.addr().get() + mapped.mapped_len;
        let maps = vmar_root_self().maps_vec().unwrap();
        assert_eq!(count_overlapping_mappings(&maps, &mapped_range, vmo_koid), 1);

        // 8-byte-aligned object reads and writes succeed within logical `len`.
        let val = TestPair { a: 0x1122_3344_5566_7788, b: 42, c: 99 };
        assert_eq!(mapped.write_object_at(0, &val), Some(()));
        assert_eq!(mapped.read_object_at::<TestPair>(0), Some(val));
        assert_eq!(mapped.write_object_at(40, &val), None);
        assert_eq!(mapped.read_object_at::<TestPair>(40), None);

        // `< 8`-byte-aligned structs, unaligned offsets, and non-8-byte-multiple sizes succeed
        // within logical `len`.
        assert_eq!(std::mem::align_of::<FourAlignedPair>(), 4);
        let four_val = FourAlignedPair { a: 1, b: 2, c: 3, d: 4 };
        for offset in [16, 17, 18, 20] {
            assert_eq!(mapped.write_object_at(offset, &four_val), Some(()));
            assert_eq!(mapped.read_object_at::<FourAlignedPair>(offset), Some(four_val));
        }

        let odd_bytes =
            [0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55];
        for offset in 0..=7 {
            assert_eq!(mapped.write_object_at(offset, &odd_bytes), Some(()));
            assert_eq!(mapped.read_object_at::<[u8; 13]>(offset), Some(odd_bytes));
        }
        assert_eq!(mapped.write_object_at(1, &0xcafe_babeu32), Some(()));
        assert_eq!(mapped.read_object_at::<u32>(1), Some(0xcafe_babe));
        assert_eq!(mapped.write_object_at(0, &()), Some(()));
        assert_eq!(mapped.read_object_at::<()>(0), Some(()));

        // Overflowed and out-of-bounds offsets are rejected.
        assert_eq!(mapped.write_object_at(usize::MAX - 7, &val), None);
        assert_eq!(mapped.read_object_at::<TestPair>(usize::MAX - 7), None);
        assert_eq!(mapped.write_object_at(45, &0xcafe_babeu32), None);
        assert_eq!(mapped.read_object_at::<u32>(45), None);

        // 4-byte-aligned `u32` accessors enforce alignment, arithmetic overflow, and logical bounds.
        assert_eq!(mapped.load_u32_acquire(1), None);
        assert_eq!(mapped.load_u32_relaxed(2), None);
        assert_eq!(mapped.load_u32_acquire(usize::MAX - 3), None);
        assert_eq!(mapped.store_u32_release(usize::MAX - 3, 1), None);
        assert_eq!(mapped.store_u32_release(48, 1), None);
        assert_eq!(mapped.store_u32_release(20, 0xcafe_babe), Some(()));
        assert_eq!(mapped.load_u32_acquire(20), Some(0xcafe_babe));
        assert_eq!(mapped.load_u32_relaxed(20), Some(0xcafe_babe));
        assert_eq!(mapped.store_u32_release(20, 1234), Some(()));
        assert_eq!(mapped.load_u32_acquire(20), Some(1234));

        let mut vmo_word = [0u8; 4];
        vmo.read(&mut vmo_word, 20).expect("read vmo");
        assert_eq!(u32::from_ne_bytes(vmo_word), 1234);

        drop(mapped);
        let maps = vmar_root_self().maps_vec().unwrap();
        assert_eq!(count_overlapping_mappings(&maps, &mapped_range, vmo_koid), 0);
    }

    #[test]
    fn kernel_mapped_vmo_multipage_boundary_and_concurrent_producer_consumer() {
        let page_size = zx::system_get_page_size() as usize;
        let logical_len = page_size + 16;
        let (mut producer, vmo) =
            KernelMappedVmo::allocate(logical_len, b"test:multi").expect("allocate multi-page");
        let mut consumer =
            KernelMappedVmo::map_vmo_for_test(&vmo, logical_len).expect("map consumer view");

        // Multi-page boundary reads/writes spanning `page_size - 8 .. page_size + 8`.
        let cross_page = TestPair { a: 0xfeed_face_cafe_beef, b: 0x1234_5678, c: 0x9abc_def0 };
        assert_eq!(producer.write_object_at(page_size - 8, &cross_page), Some(()));
        assert_eq!(consumer.read_object_at::<TestPair>(page_size - 8), Some(cross_page));
        assert_eq!(producer.store_u32_release(page_size + 8, 0x55aa_55aa), Some(()));
        assert_eq!(consumer.load_u32_acquire(page_size + 8), Some(0x55aa_55aa));
        assert_eq!(producer.store_u32_release(page_size + 16, 1), None);

        // External `vmo.write` is visible through `load_u32_acquire`.
        vmo.write(&0x7777_8888u32.to_ne_bytes(), (page_size + 12) as u64).expect("vmo.write");
        assert_eq!(consumer.load_u32_acquire(page_size + 12), Some(0x7777_8888));

        // Run a multi-threaded bounded SPSC ring buffer test across two separate `KernelMappedVmo`
        // mappings of `vmo`, pairing `write_object_at` + `store_u32_release` with
        // `load_u32_acquire` + `read_object_at`.
        const ITERS: u32 = 2000;
        const SLOTS: u32 = 8;
        const HEAD_OFFSET: usize = 0;
        const TAIL_OFFSET: usize = 4;
        let slot_offset = |idx: u32| 8 + ((idx % SLOTS) as usize) * std::mem::size_of::<TestPair>();

        consumer.store_u32_release(HEAD_OFFSET, 0).unwrap();
        producer.store_u32_release(TAIL_OFFSET, 0).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let consumer_barrier = Arc::clone(&barrier);

        let reader = std::thread::spawn(move || {
            consumer_barrier.wait();
            let mut head = 0u32;
            while head < ITERS {
                let tail = consumer.load_u32_acquire(TAIL_OFFSET).unwrap();
                while head < tail {
                    let payload = consumer.read_object_at::<TestPair>(slot_offset(head)).unwrap();
                    let seq = head + 1;
                    assert_eq!(payload, TestPair { a: seq as u64, b: seq, c: seq.wrapping_mul(3) });
                    head += 1;
                }
                consumer.store_u32_release(HEAD_OFFSET, head).unwrap();
                std::hint::spin_loop();
            }
        });

        barrier.wait();
        let mut head = 0u32;
        'produce: for tail in 0..ITERS {
            while tail.wrapping_sub(head) >= SLOTS {
                if reader.is_finished() {
                    break 'produce;
                }
                head = producer.load_u32_acquire(HEAD_OFFSET).unwrap();
                std::hint::spin_loop();
            }
            let seq = tail + 1;
            let payload = TestPair { a: seq as u64, b: seq, c: seq.wrapping_mul(3) };
            producer.write_object_at(slot_offset(tail), &payload).unwrap();
            producer.store_u32_release(TAIL_OFFSET, tail + 1).unwrap();
        }
        reader.join().unwrap();
    }
}
