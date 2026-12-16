// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VMO-backed read-only [`LayerObject`] implementation and process-mapped VMO wrapper.

use anyhow::{Context, Error};
use async_trait::async_trait;
use fxfs::object_handle::{LayerObject, ObjectHandle, ReadObjectHandle};
use storage_device::buffer::{BufferFuture, MutableBufferRef};
use storage_units::{BlockSize, page_size};

/// A read-only `zx::Vmo` mapped into the current process's root VMAR.
#[derive(Debug)]
pub struct MappedVmo {
    vmo: zx::Vmo,
    vaddr: usize,
    len: usize,
}

impl MappedVmo {
    /// Maps the first `len` bytes of `vmo` read-only into the current process's root VMAR.
    ///
    /// Strips [`zx::Rights::WRITE`] from the stored `vmo` handle so it cannot be written through
    /// [`Self::vmo`]. When `len` is `0`, no VMAR mapping is created and [`Self::as_slice`] returns
    /// an empty slice.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mapped range `[0, len)` of `vmo` is not mutated (via any
    /// other handle, mapping, or backing pager) for the lifetime of the returned `MappedVmo`.
    ///
    /// # Errors
    ///
    /// - [`zx::Status::INVALID_ARGS`] if rounding `len` up to the page size overflows.
    /// - [`zx::Status::OUT_OF_RANGE`] if the page-aligned `len` exceeds `vmo`'s size.
    /// - Any error returned by `zx::Vmo::get_size`, `zx::Vmo::basic_info`,
    ///   `zx::Vmo::replace_handle`, or `vmar_root_self().map` (including
    ///   [`zx::Status::NOT_SUPPORTED`] if `vmo` is resizable).
    pub unsafe fn new(vmo: zx::Vmo, len: usize) -> Result<Self, zx::Status> {
        let aligned_len = page_size().align_up(len as u64).ok_or(zx::Status::INVALID_ARGS)?;
        if aligned_len > vmo.get_size()? {
            return Err(zx::Status::OUT_OF_RANGE);
        }
        let aligned_len = usize::try_from(aligned_len).map_err(|_| zx::Status::INVALID_ARGS)?;
        let rights = vmo.basic_info()?.rights - zx::Rights::WRITE;
        let vmo = vmo.replace_handle(rights)?;
        let vaddr = if aligned_len > 0 {
            fuchsia_runtime::vmar_root_self().map(
                0,
                &vmo,
                0,
                aligned_len,
                zx::VmarFlags::PERM_READ | zx::VmarFlags::REQUIRE_NON_RESIZABLE,
            )?
        } else {
            0
        };
        Ok(Self { vmo, vaddr, len })
    }

    /// Returns a reference to the underlying `zx::Vmo`.
    pub fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    /// Returns the mapped length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the mapped length is zero.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Returns the mapped bytes as a read-only slice of length `len`.
    pub fn as_slice(&self) -> &[u8] {
        if self.vaddr == 0 || self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.vaddr` is mapped for at least `self.len` bytes with `PERM_READ` and
            // `REQUIRE_NON_RESIZABLE`, and `aligned_len <= vmo.get_size()`. `self.vmo` has
            // `zx::Rights::WRITE` stripped, and by the safety contract of `MappedVmo::new`, no
            // other handle, mapping, or backing pager mutates the `[0, self.len)` range for the
            // lifetime of `self`.
            unsafe { std::slice::from_raw_parts(self.vaddr as *const u8, self.len) }
        }
    }

    /// Returns whether the backing pager has signaled an I/O error on this VMO.
    ///
    /// By convention, the layer pager signals [`zx::Signals::USER_0`] on the VMO when a page-in
    /// encounters an I/O error.
    pub fn has_io_error(&self) -> bool {
        self.vmo
            .wait_one(zx::Signals::USER_0, zx::MonotonicInstant::INFINITE_PAST)
            .to_result()
            .is_ok()
    }

    /// Hints to the kernel via [`zx::VmoOp::DONT_NEED`] that cached pages in this mapping can be
    /// reclaimed.
    pub fn purge_cached_data(&self) {
        if self.len > 0 {
            // `DONT_NEED` doesn't actually purge the data immediately; it only serves as a hint
            // to the kernel, which is the best we can do here.
            let _ = self.vmo.op_range(zx::VmoOp::DONT_NEED, 0, self.len as u64);
        }
    }

    /// Hints to the kernel via [`zx::VmoOp::PREFETCH`] to fault in pages covering `range`.
    pub fn prefetch(&self, range: std::ops::Range<u64>) {
        if range.end > range.start {
            let _ = self.vmo.op_range(zx::VmoOp::PREFETCH, range.start, range.end - range.start);
        }
    }
}

impl Drop for MappedVmo {
    fn drop(&mut self) {
        if self.vaddr != 0 {
            let aligned_len = page_size().align_up(self.len as u64).unwrap() as usize;
            // SAFETY: self.vaddr was mapped by vmar_root_self().map with aligned_len.
            unsafe {
                let _ = fuchsia_runtime::vmar_root_self().unmap(self.vaddr, aligned_len);
            }
        }
    }
}

/// A read-only `LayerObject` backed by a `zx::Vmo` mapped into the current process's address
/// space. Used by remote volume clients to read layer files synchronously via
/// `SyncPersistentLayer`.
///
/// Layer I/O errors are reported via [`zx::Signals::USER_0`] on the underlying VMO.
///
/// # Panics
///
/// Because `VmoLayerObject` is slice-backed, calling [`ObjectHandle::allocate_buffer`] or
/// [`ReadObjectHandle::read_aligned`] panics via `unreachable!`.
#[derive(Debug)]
pub struct VmoLayerObject {
    // Field order matters: `mapped` must be dropped (unmapping the VMO) before `_lease` is dropped
    // and signals `EVENTPAIR_PEER_CLOSED` to the host.
    mapped: MappedVmo,
    _lease: zx::EventPair,
    object_id: u64,
    block_size: BlockSize,
}

impl VmoLayerObject {
    /// Creates a new `VmoLayerObject` by mapping `vmo` up to its content size and holding `lease`
    /// alive until after the VMO is unmapped on drop.
    ///
    /// # Safety
    ///
    /// The caller must ensure that the mapped range `[0, content_size)` of `vmo` is not mutated
    /// (via any other handle, mapping, or backing pager) for the lifetime of the returned
    /// `VmoLayerObject`.
    ///
    /// # Errors
    ///
    /// Returns an error if querying `vmo`'s content size fails or if [`MappedVmo::new`] fails
    /// (for example, if `vmo` is resizable or its content size exceeds its VMO size).
    pub unsafe fn new(
        vmo: zx::Vmo,
        lease: zx::EventPair,
        object_id: u64,
        block_size: BlockSize,
    ) -> Result<Self, Error> {
        let len = vmo.get_content_size().context("Failed to get VMO content size")? as usize;
        // SAFETY: Upheld by caller.
        let mapped = unsafe { MappedVmo::new(vmo, len) }.context("Failed to map layer VMO")?;
        Ok(Self { mapped, _lease: lease, object_id, block_size })
    }
}

impl ObjectHandle for VmoLayerObject {
    fn object_id(&self) -> u64 {
        self.object_id
    }

    fn block_size(&self) -> BlockSize {
        self.block_size
    }

    fn allocate_buffer(&self, _size: usize) -> BufferFuture<'_> {
        unreachable!("VmoLayerObject is slice-backed and does not allocate buffers")
    }
}

#[async_trait]
impl ReadObjectHandle for VmoLayerObject {
    async fn read_aligned(&self, _offset: u64, _buf: MutableBufferRef<'_>) -> Result<usize, Error> {
        unreachable!("VmoLayerObject is slice-backed and does not support read_aligned")
    }

    fn get_size(&self) -> u64 {
        self.mapped.len as u64
    }
}

#[async_trait]
impl LayerObject for VmoLayerObject {
    fn as_slice(&self) -> Option<&[u8]> {
        Some(self.mapped.as_slice())
    }

    fn has_io_error(&self) -> bool {
        self.mapped.has_io_error()
    }

    fn purge_cached_data(&self) {
        self.mapped.purge_cached_data();
    }

    fn prefetch(&self, range: std::ops::Range<u64>) {
        self.mapped.prefetch(range);
    }

    async fn close(&self) {}

    fn get_vmo(&self) -> Option<&zx::Vmo> {
        Some(self.mapped.vmo())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zx::Peered as _;

    #[fuchsia::test]
    fn test_mapped_vmo_io_error_signal() {
        let vmo = zx::Vmo::create(4096).unwrap();
        vmo.write(&[0x42u8; 4096], 0).unwrap();
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();

        // SAFETY: `vmo_dup` is only used to signal `USER_0`; the VMO contents are never mutated
        // after mapping.
        let mapped = unsafe { MappedVmo::new(vmo, 4096) }.unwrap();
        assert_eq!(mapped.as_slice(), &[0x42u8; 4096]);
        assert!(!mapped.has_io_error());

        vmo_dup.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
        assert!(mapped.has_io_error());
    }

    #[fuchsia::test]
    fn test_mapped_vmo_strips_write_right() {
        let vmo = zx::Vmo::create(4096).unwrap();
        vmo.write(&[0x11u8; 16], 0).unwrap();

        // SAFETY: No other handle or mapping exists, and the VMO is never mutated after mapping.
        let mapped = unsafe { MappedVmo::new(vmo, 4096) }.unwrap();
        assert!(!mapped.vmo().basic_info().unwrap().rights.contains(zx::Rights::WRITE));
        assert_eq!(mapped.vmo().write(&[0], 0), Err(zx::Status::ACCESS_DENIED));
    }

    #[fuchsia::test]
    fn test_vmo_layer_object() {
        let data = b"layer contents";
        let vmo = zx::Vmo::create(4096).unwrap();
        vmo.write(data, 0).unwrap();
        vmo.set_content_size(&(data.len() as u64)).unwrap();
        let expected_koid = vmo.koid().unwrap();
        let vmo_dup = vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let (host_lease, client_lease) = zx::EventPair::create();

        // SAFETY: `vmo_dup` is only used to signal `USER_0`; the VMO contents are never mutated
        // after mapping.
        let layer =
            unsafe { VmoLayerObject::new(vmo, client_lease, 42, BlockSize::SIZE_4KIB) }.unwrap();
        assert_eq!(layer.object_id(), 42);
        assert_eq!(layer.block_size(), BlockSize::SIZE_4KIB);
        assert_eq!(layer.get_size(), data.len() as u64);
        assert_eq!(layer.as_slice(), Some(data.as_slice()));
        assert_eq!(layer.get_vmo().unwrap().koid().unwrap(), expected_koid);
        assert!(!layer.has_io_error());
        assert!(!host_lease.is_closed().unwrap());

        layer.prefetch(0..data.len() as u64);
        layer.purge_cached_data();

        vmo_dup.signal(zx::Signals::empty(), zx::Signals::USER_0).unwrap();
        assert!(layer.has_io_error());

        drop(layer);
        assert!(host_lease.is_closed().unwrap());
    }

    #[fuchsia::test]
    fn test_vmo_layer_object_empty() {
        let vmo = zx::Vmo::create(0).unwrap();
        let (host_lease, client_lease) = zx::EventPair::create();
        // SAFETY: No other handle exists and the VMO is empty and never mutated.
        let layer =
            unsafe { VmoLayerObject::new(vmo, client_lease, 7, BlockSize::SIZE_4KIB) }.unwrap();
        assert_eq!(layer.get_size(), 0);
        assert_eq!(layer.as_slice(), Some(&[][..]));
        assert!(!layer.has_io_error());
        layer.purge_cached_data();
        assert!(!host_lease.is_closed().unwrap());
        drop(layer);
        assert!(host_lease.is_closed().unwrap());
    }

    #[fuchsia::test]
    fn test_mapped_vmo_len_exceeds_vmo_size() {
        let vmo = zx::Vmo::create(4096).unwrap();
        let size = vmo.get_size().unwrap() as usize;
        // SAFETY: No other handle exists and the VMO is never mutated.
        assert_eq!(unsafe { MappedVmo::new(vmo, size + 1) }.unwrap_err(), zx::Status::OUT_OF_RANGE);
    }

    #[fuchsia::test]
    fn test_mapped_vmo_rejects_resizable() {
        let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, 4096).unwrap();
        // SAFETY: No other handle exists and the VMO is never mutated.
        assert!(unsafe { MappedVmo::new(vmo, 4096) }.is_err());
    }
}
