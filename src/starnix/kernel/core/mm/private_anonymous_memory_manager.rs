// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::VMEX_RESOURCE;
use crate::mm::memory::MemoryObject;
use starnix_logging::{CATEGORY_STARNIX_MM, impossible_error};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use starnix_uapi::user_address::UserAddress;
use std::mem::MaybeUninit;
use std::sync::Arc;
use zx;

pub struct PrivateAnonymousMemoryManager {
    /// Memory object backing private, anonymous memory allocations in this address space.
    pub backing: Arc<MemoryObject>,
}

impl PrivateAnonymousMemoryManager {
    pub fn new(backing_size: u64) -> Self {
        let backing = Arc::new(
            MemoryObject::from(
                zx::Vmo::create(backing_size)
                    .unwrap()
                    .replace_as_executable(&VMEX_RESOURCE)
                    .unwrap(),
            )
            .with_zx_name(b"starnix:memory_manager"),
        );
        Self { backing }
    }

    pub fn read_memory<'a>(
        &self,
        addr: UserAddress,
        bytes: &'a mut [MaybeUninit<u8>],
    ) -> Result<&'a mut [u8], Errno> {
        self.backing.read_uninit(bytes, addr.ptr() as u64).map_err(|_| errno!(EFAULT))
    }

    pub fn write_memory(&self, addr: UserAddress, bytes: &[u8]) -> Result<(), Errno> {
        self.backing.write(bytes, addr.ptr() as u64).map_err(|_| errno!(EFAULT))
    }

    pub fn zero(&self, addr: UserAddress, length: usize) -> Result<usize, Errno> {
        self.backing
            .op_range(zx::VmoOp::ZERO, addr.ptr() as u64, length as u64)
            .map_err(|_| errno!(EFAULT))?;
        Ok(length)
    }

    pub fn move_pages(
        &self,
        source: &std::ops::Range<UserAddress>,
        dest: UserAddress,
    ) -> Result<(), Errno> {
        let length = source.end - source.start;
        let dest_memory_offset = dest.ptr() as u64;
        let source_memory_offset = source.start.ptr() as u64;
        self.backing
            .memmove(
                zx::TransferDataOptions::empty(),
                dest_memory_offset,
                source_memory_offset,
                length.try_into().unwrap(),
            )
            .map_err(impossible_error)?;
        Ok(())
    }

    pub fn snapshot(&self, backing_size: u64) -> Result<Self, Errno> {
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "private_anonymous_snapshot");
        Ok(Self {
            backing: Arc::new(
                self.backing
                    .create_child(zx::VmoChildOptions::SNAPSHOT, 0, backing_size)
                    .map_err(impossible_error)?
                    .replace_as_executable(&VMEX_RESOURCE)
                    .map_err(impossible_error)?,
            ),
        })
    }

    /// Returns the number of private populated bytes (both uncompressed and compressed, excluding
    /// pages shared across copy-on-write snapshot clones) in the backing anonymous VMO via a single
    /// `ZX_INFO_VMO` query.
    pub(super) fn populated_private_bytes(&self) -> Result<u64, Errno> {
        Ok(self.backing.info()?.populated_private_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::PrivateAnonymousMemoryManager;
    use crate::mm::PAGE_SIZE;
    use crate::testing::{fill_page, map_memory, map_memory_with_flags, spawn_kernel_and_run};
    use starnix_uapi::user_address::UserAddress;
    use starnix_uapi::{MAP_ANONYMOUS, MAP_SHARED};

    #[::fuchsia::test]
    fn test_private_anonymous_populated_private_bytes_write_and_zero() {
        let page_size = *PAGE_SIZE;
        let manager = PrivateAnonymousMemoryManager::new(4 * page_size);
        assert_eq!(manager.populated_private_bytes(), Ok(0));

        let page1 = UserAddress::from(page_size);
        let page3 = UserAddress::from(3 * page_size);
        manager.write_memory(page1, &[0xaau8; 16]).expect("write page 1");
        manager.write_memory(page3, &[0xbbu8; 16]).expect("write page 3");
        assert_eq!(manager.populated_private_bytes(), Ok(2 * page_size));

        manager.zero(page1, page_size as usize).expect("zero page 1");
        assert_eq!(manager.populated_private_bytes(), Ok(page_size));

        manager.zero(page3, page_size as usize).expect("zero page 3");
        assert_eq!(manager.populated_private_bytes(), Ok(0));
    }

    #[::fuchsia::test]
    fn test_private_anonymous_populated_private_bytes_snapshot_excludes_cow() {
        let page_size = *PAGE_SIZE;
        let parent = PrivateAnonymousMemoryManager::new(4 * page_size);
        let page1 = UserAddress::from(page_size);
        let page3 = UserAddress::from(3 * page_size);
        parent.write_memory(page1, &[0xaau8; 16]).expect("write parent page 1");
        parent.write_memory(page3, &[0xbbu8; 16]).expect("write parent page 3");
        assert_eq!(parent.populated_private_bytes(), Ok(2 * page_size));

        // Snapshotting moves the parent's pages into a shared hidden node, so neither parent nor
        // child holds private pages until one side breaks copy-on-write or the clone is dropped.
        let child = parent.snapshot(4 * page_size).expect("snapshot parent");
        assert_eq!(parent.populated_private_bytes(), Ok(0));
        assert_eq!(child.populated_private_bytes(), Ok(0));

        child.write_memory(page1, &[0xccu8; 16]).expect("write child page 1");
        assert_eq!(parent.populated_private_bytes(), Ok(page_size));
        assert_eq!(child.populated_private_bytes(), Ok(page_size));

        drop(child);
        assert_eq!(parent.populated_private_bytes(), Ok(2 * page_size));
    }

    #[::fuchsia::test]
    async fn test_memory_manager_populated_private_bytes_and_mrelease() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().expect("task has mm");
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(0));

            // Demand-paged anonymous mmap does not populate pages until written.
            let base = map_memory(current_task, UserAddress::default(), 3 * page_size);
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(0));

            fill_page(current_task, base, 'a');
            fill_page(current_task, (base + page_size).expect("second page"), 'b');
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(2 * page_size));

            // Populating a shared anonymous mapping does not use the private anonymous VMO.
            let shared_base = map_memory_with_flags(
                current_task,
                UserAddress::default(),
                page_size,
                MAP_SHARED | MAP_ANONYMOUS,
            );
            fill_page(current_task, shared_base, 's');
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(2 * page_size));

            // Unmapping one populated private page drops the count before mrelease clears the rest.
            mm.unmap(base, page_size as usize).expect("unmap first page");
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(page_size));

            mm.mrelease().expect("mrelease succeeds");
            assert_eq!(mm.populated_private_anonymous_bytes(), Ok(0));
        })
        .await;
    }
}
