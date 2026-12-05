// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! MMIO regions backed by Fuchsia Virtual Memory Objects.

use crate::memory::Memory;
use crate::region::{MmioRegion, UnsafeMmio};
use core::ptr::{NonNull, with_exposed_provenance_mut};
use zx::{CachePolicy, VmarFlags, Vmo};
use zx_status::Status;

/// An active mapping of a Vmo in the root Vmar.
///
/// The mapped memory is kept mapped while the VmoMapping object is alive.
pub struct VmoMapping {
    map_addr: usize,
    map_size: usize,
}

/// A Memory region backed by Vmo mapped memory.
pub type VmoMemory = Memory<VmoMapping>;

impl VmoMapping {
    /// Maps the specified memory range of the given Vmo in the root Vmar for this process with
    /// [`CachePolicy::UnCachedDevice`] and returns an object that maintains the mapping for its
    /// lifetime.
    ///
    /// `CachePolicy::UnCachedDevice` maps to `Device-nGnRE` on AArch64, `UC` on x86-64, and
    /// `PBMT_IO` on RISC-V with Svpbmt. On AArch64, `Device-nGnRE` permits early write
    /// acknowledgement; see [`crate::Mmio::write_barrier`] and [`crate::MmioExt::read_back`] when
    /// a later access to a different peripheral (register block) depends on prior stores.
    ///
    /// Errors:
    /// - [Status::OUT_OF_RANGE]: if `size > isize::MAX`.
    /// - [Status::OUT_OF_RANGE]: if the requested region falls outside of the vmo's memory.
    /// - An error returned by [zx::Vmar::map]: if the mapping fails.
    pub fn map(offset: usize, size: usize, vmo: Vmo) -> Result<MmioRegion<VmoMemory>, Status> {
        Self::map_with_cache_policy(offset, size, vmo, CachePolicy::UnCachedDevice)
    }

    /// Like [`VmoMapping::map`] but specifying a `cache_policy`.
    ///
    /// Production code accessing MMIO registers with read or write side effects should normally
    /// prefer [`VmoMapping::map`], which uses [`CachePolicy::UnCachedDevice`] (`Device-nGnRE` on
    /// AArch64, `UC` on x86-64, and `PBMT_IO` on RISC-V with Svpbmt) paired with
    /// [`crate::MmioExt::read_back`] when prior stores must reach one peripheral (register block)
    /// before accessing another.
    ///
    /// Other cache policies apply in specific situations:
    /// - [`CachePolicy::Cached`]: unit tests where `vmo` is backed by ordinary RAM rather than
    ///   device memory.
    /// - [`CachePolicy::WriteCombining`]: prefetchable device memory that tolerates speculative
    ///   reads and write combining or reordering, such as framebuffers.
    /// - [`CachePolicy::UnCached`]: selects `Device-nGnRnE` (disabling early write
    ///   acknowledgement) on AArch64 and `UC` on x86-64, but maps to `PBMT_NC` (idempotent, weakly
    ///   ordered normal memory) on RISC-V with Svpbmt. Do not use `CachePolicy::UnCached` for
    ///   portable MMIO register mappings.
    pub fn map_with_cache_policy(
        offset: usize,
        size: usize,
        vmo: Vmo,
        cache_policy: CachePolicy,
    ) -> Result<MmioRegion<VmoMemory>, Status> {
        if size > isize::MAX as usize {
            return Err(Status::OUT_OF_RANGE);
        }

        let page_size = zx::system_get_page_size() as usize;
        // Determine how far the offset is into its containing page.
        let page_offset = offset % page_size;

        // Round the offset down to a page boundary.
        let offset = (offset - page_offset) as u64;

        // Round the mapped size up so it covers complete pages.
        let map_size = (size + page_offset).next_multiple_of(page_size);

        let info = vmo.info()?;
        if info.cache_policy() != cache_policy {
            vmo.set_cache_policy(cache_policy)?;
        }
        if offset.saturating_add(map_size as u64) > info.size_bytes {
            return Err(Status::OUT_OF_RANGE);
        }

        let root_self = fuchsia_runtime::vmar_root_self();
        let map_addr = root_self.map(
            0,
            &vmo,
            offset,
            map_size,
            VmarFlags::PERM_READ | VmarFlags::PERM_WRITE | VmarFlags::MAP_RANGE,
        )?;
        let base_ptr =
            NonNull::<u8>::new(with_exposed_provenance_mut(map_addr + page_offset)).unwrap();
        let len = size;

        let mapping = Self { map_addr, map_size };

        // Safety:
        // - the range from base_ptr to base_ptr + len is within the range exclusively owned by the
        // mapping.
        // - the mapping is used as the claim - this keeps the memory valid for the lifetime of the
        // claim.
        let memory = unsafe { Memory::new_unchecked(mapping, base_ptr, len) };
        Ok(MmioRegion::new(memory))
    }
}

/// Unmaps the memory.
impl Drop for VmoMapping {
    fn drop(&mut self) {
        let root_self = fuchsia_runtime::vmar_root_self();
        // Safety:
        // - This object only exposes the mapped memory range through the `memory_range` function
        // whose safety requirements require the caller to only use this memory while the
        // VmoMapping is alive.
        let _ = unsafe { root_self.unmap(self.map_addr, self.map_size) };
    }
}

/// A type capable of mapping a [`zx::Vmo`] and returning an [`MmioRegion`] from
/// it.
pub trait VmoMapper: UnsafeMmio + Sized {
    /// Map the specified memory range of the given Vmo in the root Vmar for
    /// this process and return an object that maintains the mapping for its
    /// lifetime.
    fn map(offset: usize, size: usize, vmo: Vmo) -> Result<MmioRegion<Self>, Status>;
}

impl VmoMapper for VmoMemory {
    fn map(offset: usize, size: usize, vmo: Vmo) -> Result<MmioRegion<Self>, Status> {
        VmoMapping::map(offset, size, vmo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Mmio;
    use zx::Rights;

    #[test]
    fn test_mapping() {
        const TEST_LEN: usize = 256;
        let vmo = Vmo::create(TEST_LEN as u64).unwrap();

        let mut mmio = VmoMapping::map(0, TEST_LEN, vmo).unwrap().into_split_send();

        for i in 0..TEST_LEN {
            assert_eq!(mmio.try_store8(i, i as u8), Ok(()));
        }

        for i in 0..TEST_LEN {
            assert_eq!(mmio.try_load8(i), Ok(i as u8));
        }
    }

    #[test]
    fn test_page_offset() {
        const VMO_SIZE: u64 = 1024;
        let vmo = Vmo::create(VMO_SIZE).unwrap();

        // Write the offset of every 16 bit location into that location.
        for i in (0..VMO_SIZE).step_by(2) {
            let addr = i as u16;
            vmo.write(&addr.to_le_bytes(), i).unwrap();
        }

        const TEST_OFFSET: usize = 128;
        const TEST_LEN: usize = 256;
        let mmio = VmoMapping::map(TEST_OFFSET, TEST_LEN, vmo).unwrap();

        for i in (0..TEST_LEN).step_by(2) {
            assert_eq!(mmio.try_load16(i), Ok((i + TEST_OFFSET) as u16));
        }
    }

    #[test]
    fn test_mapping_unmaps() {
        const TEST_LEN: usize = 256;
        let vmo = Vmo::create(TEST_LEN as u64).unwrap();
        let vmo_read_handle: Vmo = vmo.duplicate_handle(Rights::READ).unwrap();

        {
            let _mapping = VmoMapping::map(0, TEST_LEN, vmo).unwrap();
            // The vmo should be mapped exactly once.
            assert_eq!(vmo_read_handle.info().unwrap().num_mappings, 1);
        }

        // The mapping should have been unmapped by now.
        assert_eq!(vmo_read_handle.info().unwrap().num_mappings, 0);
    }

    #[test]
    fn test_map_with_cache_policy() {
        const TEST_LEN: usize = 256;

        let default_vmo = Vmo::create(TEST_LEN as u64).unwrap();
        let default_dup = default_vmo.duplicate_handle(Rights::SAME_RIGHTS).unwrap();
        let _default_mmio = VmoMapping::map(0, TEST_LEN, default_vmo).unwrap();
        assert_eq!(default_dup.info().unwrap().cache_policy(), CachePolicy::UnCachedDevice);
        // Changing cache policy while already mapped must fail with BAD_STATE.
        assert_eq!(
            VmoMapping::map_with_cache_policy(0, TEST_LEN, default_dup, CachePolicy::UnCached)
                .err(),
            Some(Status::BAD_STATE)
        );

        for policy in [CachePolicy::Cached, CachePolicy::UnCached, CachePolicy::WriteCombining] {
            let vmo = Vmo::create(TEST_LEN as u64).unwrap();
            let dup = vmo.duplicate_handle(Rights::READ).unwrap();
            let mut mmio = VmoMapping::map_with_cache_policy(0, TEST_LEN, vmo, policy).unwrap();
            assert_eq!(dup.info().unwrap().cache_policy(), policy);
            mmio.store32(0, 0x1234_5678);
            assert_eq!(mmio.load32(0), 0x1234_5678);
        }
    }
}
