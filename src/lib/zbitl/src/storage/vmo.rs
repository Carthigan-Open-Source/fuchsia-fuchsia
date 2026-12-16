// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use core::borrow::Borrow;
use core::ops::{Deref, DerefMut};
use core::{ptr, slice};

use zx::{Unowned, Vmar, VmarFlags, Vmo};

use super::{Storage, StorageBytes, StorageBytesMut, StorageMut};

impl Storage for zx::Vmo {
    type Error = zx::Status;

    /// The offset of the payload within the VMO.
    type Payload<'storage>
        = u64
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        let size = match self.get_stream_size()? {
            0 => self.get_size()?,
            content_size => content_size,
        };
        Ok(u32::try_from(size).unwrap_or(u32::MAX))
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.read(buf, offset.into())
    }

    fn payload(&self, offset: u32, _length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        Ok(offset.into())
    }
}

impl StorageMut for zx::Vmo {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.write(buf, offset.into())
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        if self.capacity()? < capacity {
            self.set_size(capacity.into())?;
        }
        Ok(())
    }
}

impl<'a> Storage for zx::Unowned<'a, zx::Vmo> {
    type Error = zx::Status;

    /// The offset of the payload within the VMO.
    type Payload<'storage>
        = u64
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        (**self).capacity()
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        (**self).read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        (**self).payload(offset, length)
    }
}

impl<'a> StorageMut for zx::Unowned<'a, zx::Vmo> {
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.write(buf, offset.into())
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        if self.capacity()? < capacity {
            self.set_size(capacity.into())?;
        }
        Ok(())
    }
}

/// VMO storage whose payloads are accessed by transiently mapping them into
/// a VMAR, rather than by copying them out with `zx_vmo_read`.
///
/// Headers are still read and written via `zx_vmo_read`/`zx_vmo_write`. See
/// [`MapOwnedVmo`] and [`MapUnownedVmo`].
///
/// # Mapping lifetime
///
/// Each call to [`StorageBytes::bytes`] or [`StorageBytesMut::bytes_mut`]
/// creates a fresh mapping that is unmapped when the returned guard is
/// dropped; mappings are not cached across calls. A cache would require
/// replacing a mapping while a borrow of the storage may still refer to it,
/// which the borrowing API precludes. The cost is a map/unmap pair per access
/// rather than per storage.
///
/// # Aliasing and safety
///
/// The byte slices exposed through [`StorageBytes`] and [`StorageBytesMut`]
/// are Rust references over mapped VMO pages. Rust requires that the memory
/// behind a live `&[u8]` not change, that the memory behind a live
/// `&mut [u8]` not be accessed at all by other means, and that both be
/// ordinary, initialized memory that can be accessed without faulting. A VMO
/// offers no such guarantees on its own: its contents can be accessed or
/// modified, or its size reduced, through any handle to it or to a VMO
/// sharing its pages, from any thread or process, or by a pager; and its
/// mappings can be altered through their VMAR. Constructing a [`MapVmo`] is
/// therefore `unsafe`: the caller takes on these guarantees, which differ
/// between read-only and mutable mappings (see [`MapVmo::new`] and
/// [`MapVmo::with_vmar`]). In short, reading the VMO through other means is
/// fine while only read-only mappings are live, and nothing else may access
/// the mapped range while a mutable mapping is live.
///
/// # Mutability
///
/// Mutable operations require only `&mut MapVmo`, not an owned VMO: a
/// [`MapUnownedVmo`] over a `&Vmo` can write to and resize the VMO if its
/// handle permits. There is no read-only configuration; restrict the handle's
/// rights instead.
#[derive(Debug)]
pub struct MapVmo<'vmar, V> {
    vmo: V,
    vmar: Unowned<'vmar, Vmar>,
}

/// [`MapVmo`] storage owning its VMO handle.
pub type MapOwnedVmo<'vmar> = MapVmo<'vmar, Vmo>;

/// [`MapVmo`] storage borrowing its VMO handle.
///
/// This borrows a `&Vmo` rather than a [`zx::Unowned<Vmo>`] (as the plain
/// unowned VMO storage does) because [`MapVmo`] is generic over
/// `Borrow<Vmo>`, which `&Vmo` implements and `Unowned` does not. Construct a
/// [`MapVmo`] over an `Unowned` by dereferencing it first.
pub type MapUnownedVmo<'vmo, 'vmar> = MapVmo<'vmar, &'vmo Vmo>;

impl<V: Borrow<Vmo>> MapVmo<'static, V> {
    /// Creates storage mapping payloads into the root VMAR of this process.
    ///
    /// # Safety
    ///
    /// The obligations below apply to every VMO that `vmo.borrow()` yields,
    /// and hold over each *mapping interval*: from the start of a call to
    /// [`StorageBytes::bytes`] or [`StorageBytesMut::bytes_mut`] on this
    /// storage until the mapping guard that call returns is dropped. The
    /// *mapped range* is the page-aligned range of the VMO covering the
    /// requested bytes.
    ///
    /// Over any mapping interval, the caller must ensure that:
    ///
    /// * The mapped range is ordinary memory that can be accessed without
    ///   faulting or side effects. The VMO must not be a physical or
    ///   otherwise device-backed VMO, an unlocked discardable VMO, or a
    ///   pager-backed VMO whose pager may fail to supply a page of the mapped
    ///   range (e.g., because it is detached or fails page requests).
    ///
    /// * The bytes of the mapped range are initialized.
    ///
    /// * The VMO is not shrunk below the end of the mapped range.
    ///
    /// * The mappings this storage creates are not unmapped, overwritten,
    ///   reprotected, decommitted, or zeroed through their VMAR, and neither
    ///   that VMAR nor an ancestor of it is destroyed (see
    ///   [`MapVmo::with_vmar`]).
    ///
    /// For the mapping interval of [`StorageBytes::bytes`], the caller must
    /// additionally ensure that the contents of the mapped range are not
    /// modified by any means. Reading them concurrently is fine.
    ///
    /// For the mapping interval of [`StorageBytesMut::bytes_mut`], the caller
    /// must additionally ensure that the contents of the mapped range are not
    /// accessed at all - neither read nor modified - by any means other than
    /// the returned mapping. In particular, two `MapVmo`s over the same VMO
    /// must not be used as the source and destination of one copy.
    ///
    /// The means of access in question include:
    ///
    /// * other handles to the VMO (including that of [`MapVmo::vmo`] and
    ///   those of other `MapVmo`s over the same VMO), in this or any other
    ///   process;
    ///
    /// * VMOs that share pages with it: its parent and its snapshot, slice,
    ///   and reference children;
    ///
    /// * other mappings of any of these;
    ///
    /// * a pager.
    ///
    /// Modification includes not only `zx_vmo_write` and writes through a
    /// mapping, but also anything else that changes the bytes observed, such
    /// as `zx_vmo_set_size`, `zx_vmo_set_stream_size` (which can zero bytes
    /// even when growing), and the decommitting, zeroing, and cache
    /// invalidation operations of `zx_vmo_op_range` and `zx_vmar_op_range`.
    pub unsafe fn new(vmo: V) -> Self {
        // SAFETY: the root VMAR of this process belongs to the address space
        // of this process; the caller's remaining obligations are those of
        // `with_vmar`.
        unsafe { Self::with_vmar(vmo, fuchsia_runtime::vmar_root_self()) }
    }
}

impl<'vmar, V: Borrow<Vmo>> MapVmo<'vmar, V> {
    /// Creates storage mapping payloads into `vmar`.
    ///
    /// # Safety
    ///
    /// As for [`MapVmo::new`], and additionally:
    ///
    /// * `vmar` must be a region of the address space of the current process.
    ///   A mapping made in another process's address space would yield
    ///   addresses that are meaningless in this one.
    ///
    /// * Over any mapping interval, nothing else may interfere with the
    ///   mapping through `vmar` or its ancestors: neither `vmar` nor an
    ///   ancestor may be destroyed, and the mapped address range may not be
    ///   unmapped, overwritten (`ZX_VM_SPECIFIC_OVERWRITE`), reprotected
    ///   (`zx_vmar_protect`), or decommitted or zeroed (`zx_vmar_op_range`).
    pub const unsafe fn with_vmar(vmo: V, vmar: Unowned<'vmar, Vmar>) -> Self {
        Self { vmo, vmar }
    }

    /// Returns the underlying VMO.
    ///
    /// # Safety
    ///
    /// The returned handle (and any duplicate of it) must not be used in
    /// violation of the contract of [`MapVmo::new`]: it must not be used to
    /// modify or shrink the VMO over the mapping interval of any mapping
    /// obtained from this storage, nor to access the mapped range at all
    /// over that of a mutable mapping ([`StorageBytesMut::bytes_mut`]).
    /// Reading through it is fine only while no mutable mapping is live.
    pub unsafe fn vmo(&self) -> &Vmo {
        self.vmo.borrow()
    }

    /// Maps the pages covering `[offset, offset + length)` with `flags`.
    fn map(
        &self,
        offset: u32,
        length: u32,
        flags: VmarFlags,
    ) -> Result<ReadMapping<'_>, zx::Status> {
        let vmar = &*self.vmar;
        if length == 0 {
            return Ok(ReadMapping { vmar, mapping: None, start: 0, len: 0 });
        }

        // Mappings must be page-aligned.
        let page_size = u64::from(zx::system_get_page_size());
        let offset = u64::from(offset);
        let base = offset & !(page_size - 1);
        let end = (offset + u64::from(length)).next_multiple_of(page_size);
        let size = (end - base) as usize;
        let start = (offset - base) as usize;
        let len = length as usize;

        // `zx_vmar_map` permits mapping beyond the end of a paged VMO (the
        // excess faults on access), so bound the request here, as
        // `zx_vmo_read` would.
        //
        // `Borrow` is a safe trait that need not yield the same VMO twice, so
        // borrow once: the VMO whose size is checked must be the one mapped.
        let vmo = self.vmo.borrow();
        if end > vmo.get_size()? {
            return Err(zx::Status::OUT_OF_RANGE);
        }

        // Eagerly map the committed pages to avoid faulting them in one by one.
        // `ALLOW_FAULTS` is required to map resizable and pager-backed VMOs;
        // that accesses do not actually fault is the constructor contract.
        let flags = flags | VmarFlags::MAP_RANGE | VmarFlags::ALLOW_FAULTS;
        let addr = vmar.map(0, vmo, base, size, flags)?;
        Ok(ReadMapping { vmar, mapping: Some(Mapping { addr, size }), start, len })
    }
}

impl<'vmar> MapOwnedVmo<'vmar> {
    /// Consumes the storage, returning its VMO.
    pub fn into_vmo(self) -> Vmo {
        self.vmo
    }
}

impl<V: Borrow<Vmo>> Storage for MapVmo<'_, V> {
    type Error = zx::Status;

    /// The offset of the payload within the VMO.
    type Payload<'storage>
        = u64
    where
        Self: 'storage;

    fn capacity(&self) -> Result<u32, Self::Error> {
        self.vmo.borrow().capacity()
    }

    fn read_exact(&self, offset: u32, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.vmo.borrow().read_exact(offset, buf)
    }

    fn payload(&self, offset: u32, length: u32) -> Result<Self::Payload<'_>, Self::Error> {
        self.vmo.borrow().payload(offset, length)
    }
}

impl<V: Borrow<Vmo>> StorageMut for MapVmo<'_, V> {
    // These take `&mut self`, so no mapping borrowed from this storage can be
    // live; the writes below cannot alias one.
    fn write_exact(&mut self, offset: u32, buf: &[u8]) -> Result<(), Self::Error> {
        self.vmo.borrow().write(buf, offset.into())
    }

    fn ensure_capacity(&mut self, capacity: u32) -> Result<(), Self::Error> {
        // Borrow once, so that the VMO checked is the one resized.
        let vmo = self.vmo.borrow();
        if vmo.capacity()? < capacity {
            vmo.set_size(capacity.into())?;
        }
        Ok(())
    }
}

impl<V: Borrow<Vmo>> StorageBytes for MapVmo<'_, V> {
    type Bytes<'storage>
        = ReadMapping<'storage>
    where
        Self: 'storage;

    fn bytes(&self, offset: u32, length: u32) -> Result<Self::Bytes<'_>, Self::Error> {
        self.map(offset, length, VmarFlags::PERM_READ)
    }
}

impl<V: Borrow<Vmo>> StorageBytesMut for MapVmo<'_, V> {
    type BytesMut<'storage>
        = ReadWriteMapping<'storage>
    where
        Self: 'storage;

    fn bytes_mut(&mut self, offset: u32, length: u32) -> Result<Self::BytesMut<'_>, Self::Error> {
        self.map(offset, length, VmarFlags::PERM_READ | VmarFlags::PERM_WRITE).map(ReadWriteMapping)
    }
}

/// A page-aligned mapping of a VMO range into a VMAR.
#[derive(Clone, Copy, Debug)]
struct Mapping {
    /// Base address of the mapping.
    addr: usize,
    /// Size of the mapping in bytes.
    size: usize,
}

/// A transient, read-only mapping of a range of a VMO, unmapped on drop.
///
/// See the safety contract on [`MapVmo`].
#[derive(Debug)]
pub struct ReadMapping<'storage> {
    vmar: &'storage Vmar,
    /// The mapping, or `None` if the requested range was empty and nothing
    /// was mapped.
    mapping: Option<Mapping>,
    /// The requested range within the mapping.
    start: usize,
    len: usize,
}

impl ReadMapping<'_> {
    /// Returns the address of the requested range, or `None` if nothing was
    /// mapped.
    fn start_addr(&self) -> Option<usize> {
        Some(self.mapping?.addr + self.start)
    }
}

impl Deref for ReadMapping<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        let Some(addr) = self.start_addr() else {
            return &[];
        };
        // SAFETY: the requirements of `slice::from_raw_parts` are met as
        // follows.
        //
        // * Non-null and aligned: `zx_vmar_map` returns a nonzero,
        //   page-aligned address, `addr = mapping.addr + start` lies within
        //   the mapping and so does not wrap, and `u8` has an alignment of 1.
        //
        // * Valid for reads of `len` bytes within one allocation:
        //   `start + len <= mapping.size` (as computed in `MapVmo::map`), so
        //   the range lies within a single readable mapping. That mapping is
        //   in the address space of this process and has not been unmapped,
        //   overwritten, or reprotected (`MapVmo::with_vmar` contract; this
        //   object alone unmaps it, on drop). It is disjoint from any memory
        //   Rust otherwise manages, and its kernel-provided address is taken
        //   to have exposed provenance.
        //
        // * `len <= isize::MAX` and `addr + len` does not wrap: `len` derives
        //   from a `u32`, `usize` is at least 64 bits (asserted in
        //   `MapVmo::map`), and the range lies within the mapping.
        //
        // * Initialized, ordinary memory that does not fault: the range lies
        //   within the VMO (checked in `MapVmo::map`), and the rest is the
        //   `MapVmo::new` contract.
        //
        // * Not modified while this borrow is live: `MapVmo::new` contract,
        //   which forbids modification by other means while any mapping is
        //   live.
        let ptr = ptr::with_exposed_provenance(addr);
        unsafe { slice::from_raw_parts(ptr, self.len) }
    }
}

impl Drop for ReadMapping<'_> {
    fn drop(&mut self) {
        if let Some(Mapping { addr, size }) = self.mapping {
            // SAFETY: no references into the mapping outlive this object,
            // and no code runs from it, as `MapVmo::map` is never passed
            // `PERM_EXECUTE`. By the `MapVmo::with_vmar` contract, the
            // mapping has not been unmapped or overwritten by other means,
            // so `[addr, addr + size)` is still exactly this mapping and
            // nothing unrelated is unmapped.
            //
            // There is nothing to be done about an unmapping failure.
            let _ = unsafe { self.vmar.unmap(addr, size) };
        }
    }
}

/// A transient, writable mapping of a range of a VMO, unmapped on drop.
///
/// See the safety contract on [`MapVmo`].
#[derive(Debug)]
pub struct ReadWriteMapping<'storage>(ReadMapping<'storage>);

impl Deref for ReadWriteMapping<'_> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for ReadWriteMapping<'_> {
    fn deref_mut(&mut self) -> &mut [u8] {
        let Some(addr) = self.0.start_addr() else {
            return &mut [];
        };
        // SAFETY: as for `ReadMapping::deref`, and additionally the mapping
        // was created writable (a `ReadWriteMapping` is only constructed in
        // `bytes_mut`). `&mut self` precludes other access through this
        // object only; that nothing else reads or writes the memory while
        // this mapping is live is the `MapVmo::new` contract for mutable
        // mappings.
        let ptr = ptr::with_exposed_provenance_mut(addr);
        unsafe { slice::from_raw_parts_mut(ptr, self.0.len) }
    }
}
