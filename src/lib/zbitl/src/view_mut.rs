// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! In-place mutation of ZBIs: resetting, appending items, and extending from
//! other views. These operations are available on any [`View`] whose storage
//! is [`StorageMut`].

use core::fmt;

use zerocopy::IntoBytes;

use crate::{
    CopyError, Error, HEADER_SIZE, ItemCrc32, Iter, IterState, Storage, StorageBytesMut,
    StorageMut, View, ensure_capacity, sanitize_item_header,
};

/// Returns a container header for a ZBI whose items occupy `length` bytes.
const fn new_container_header(length: u32) -> zbi::Header {
    zbi::Header {
        r#type: zbi::Type::CONTAINER,
        length,
        extra: zbi::CONTAINER_MAGIC,
        flags: zbi::Flags::VERSION,
        reserved0: 0,
        reserved1: 0,
        magic: zbi::ITEM_MAGIC,
        crc32: zbi::ITEM_NO_CRC32,
    }
}

impl<S: StorageMut> View<S> {
    /// Resets the storage to hold an empty ZBI.
    ///
    /// The storage need not already hold a ZBI; it is grown if necessary (and
    /// possible) and a fresh container header is written.
    pub fn clear(&mut self) -> Result<(), Error<S::Error>> {
        ensure_capacity(&mut self.storage, HEADER_SIZE)?;
        self.write_container_header(HEADER_SIZE)
    }

    /// Appends an item with the given payload.
    ///
    /// `header.length` is set from `payload` and the header is otherwise
    /// sanitized (see [`sanitize_item_header`]). If `header.flags` has
    /// [`zbi::Flags::CRC32`] set, `header.crc32` is computed.
    pub fn append(
        &mut self,
        mut header: zbi::Header,
        payload: &[u8],
    ) -> Result<(), Error<S::Error>> {
        header.length = u32::try_from(payload.len()).map_err(|_| Error::OffsetOverflow)?;
        if header.flags.contains(zbi::Flags::CRC32) {
            let mut crc = ItemCrc32::new(&header);
            crc.update(payload);
            header.crc32 = crc.finish();
        }
        let mut item = self.append_uninit(header)?;
        if !payload.is_empty() {
            let offset = item.payload_offset();
            item.write_payload(0, &payload).map_err(|error| Error::Storage { offset, error })?;
        }
        Ok(())
    }

    /// Appends an item with `header.length` bytes of payload space, returning
    /// it for the caller to fill in. The payload bytes are left as they were
    /// in the storage; only the alignment padding after them is zeroed.
    ///
    /// The header is sanitized before being written (see
    /// [`sanitize_item_header`]); if [`zbi::Flags::CRC32`] is set, it is the
    /// caller's responsibility to supply a correct `crc32` (possibly later,
    /// via [`ItemMut::set_header`]).
    ///
    /// On error, the container is left as it was: its header is updated only
    /// after the item header and padding are written.
    pub fn append_uninit(
        &mut self,
        header: zbi::Header,
    ) -> Result<ItemMut<'_, S>, Error<S::Error>> {
        // Validating the container header ensures that the storage holds a
        // ZBI at all, rather than blindly appending to arbitrary bytes.
        let container = self.container_header()?;
        let item_offset = HEADER_SIZE + container.length;

        let aligned_length =
            header.length.checked_next_multiple_of(zbi::ALIGNMENT).ok_or(Error::OffsetOverflow)?;
        let new_size = item_offset
            .checked_add(HEADER_SIZE)
            .and_then(|end| end.checked_add(aligned_length))
            .ok_or(Error::OffsetOverflow)?;
        ensure_capacity(&mut self.storage, new_size)?;

        let header = sanitize_item_header(header);
        self.write_header(item_offset, &header)?;

        let padding = aligned_length - header.length;
        if padding > 0 {
            let payload_end = item_offset + HEADER_SIZE + header.length;
            let zeros = [0u8; (zbi::ALIGNMENT as usize) - 1];
            self.storage
                .write_exact(payload_end, &zeros[..padding as usize])
                .map_err(|error| Error::Storage { offset: payload_end, error })?;
        }

        self.write_container_header(new_size)?;
        Ok(ItemMut { view: self, header, item_offset })
    }

    /// Appends the items remaining in `items`, an iterator over another view.
    ///
    /// This is a single bulk copy of the source bytes from the iterator's
    /// current position through the end of its container (alignment padding
    /// included); the items are not individually validated when written. An
    /// exhausted iterator appends nothing.
    ///
    /// On error, the container is left as it was: its header is updated only
    /// after the copy completes.
    ///
    /// # Panics
    ///
    /// Panics if `items` has already yielded an error: the caller received
    /// that error and must not then ask for the remainder to be copied.
    pub fn extend<T: Storage>(
        &mut self,
        items: Iter<'_, T>,
    ) -> Result<(), CopyError<T::Error, S::Error>> {
        let source = View::new(items.storage);
        let (offset, limit) = match items.state {
            IterState::Uninitialized => {
                // `container_header()` already validated that this does not
                // overflow.
                let header = source.container_header().map_err(CopyError::from_source)?;
                (HEADER_SIZE, HEADER_SIZE + header.length)
            }
            IterState::Iterating { offset, limit } => (offset, limit),
            IterState::Exhausted => return Ok(()),
            IterState::Failed => panic!("extend from an iterator that has yielded an error"),
        };
        let length = limit - offset;
        if length == 0 {
            return Ok(());
        }

        let container = self.container_header().map_err(CopyError::from_destination)?;
        let item_offset = HEADER_SIZE + container.length;
        let new_size = item_offset.checked_add(length).ok_or(CopyError::OffsetOverflow)?;

        // `copy_range` ensures the destination capacity itself.
        source.copy_range(&mut self.storage, offset, length, item_offset)?;
        self.write_container_header(new_size).map_err(CopyError::from_destination)
    }

    /// Writes a container header declaring `new_size` total bytes (container
    /// header included).
    fn write_container_header(&mut self, new_size: u32) -> Result<(), Error<S::Error>> {
        debug_assert_eq!(new_size % zbi::ALIGNMENT, 0);
        self.write_header(0, &new_container_header(new_size - HEADER_SIZE))
    }

    fn write_header(&mut self, offset: u32, header: &zbi::Header) -> Result<(), Error<S::Error>> {
        self.storage
            .write_exact(offset, header.as_bytes())
            .map_err(|error| Error::Storage { offset, error })
    }
}

/// Exclusive access to an item in a mutable ZBI, as returned by
/// [`View::append_uninit`]. The view is borrowed for its lifetime.
pub struct ItemMut<'view, S: StorageMut> {
    view: &'view mut View<S>,
    header: zbi::Header,
    item_offset: u32,
}

// Manual impl rather than a derive: a derive would bound `S: Debug`.
impl<S: StorageMut> fmt::Debug for ItemMut<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemMut")
            .field("header", &self.header)
            .field("item_offset", &self.item_offset)
            .finish_non_exhaustive()
    }
}

impl<S: StorageMut> ItemMut<'_, S> {
    /// Returns the item header, as currently written.
    pub const fn header(&self) -> &zbi::Header {
        &self.header
    }

    /// Returns the offset of the item header within the storage.
    pub const fn item_offset(&self) -> u32 {
        self.item_offset
    }

    /// Returns the offset of the item payload within the storage.
    pub const fn payload_offset(&self) -> u32 {
        self.item_offset + HEADER_SIZE
    }

    /// Returns the item payload, as exposed by the storage.
    pub fn payload(&self) -> Result<S::Payload<'_>, S::Error> {
        self.view.storage.payload(self.payload_offset(), self.header.length)
    }

    /// Rewrites the item header in place. The header is sanitized (see
    /// [`sanitize_item_header`]) and its
    /// `length` is preserved.
    pub fn set_header(&mut self, header: zbi::Header) -> Result<(), S::Error> {
        let header = sanitize_item_header(zbi::Header { length: self.header.length, ..header });
        self.view.storage.write_exact(self.item_offset, header.as_bytes())?;
        self.header = header;
        Ok(())
    }

    /// Writes `bytes` into the payload at `offset` (relative to the start of
    /// the payload).
    ///
    /// # Panics
    ///
    /// Panics if the range extends beyond the payload.
    pub fn write_payload(&mut self, offset: u32, bytes: &[u8]) -> Result<(), S::Error> {
        let end = u32::try_from(bytes.len()).ok().and_then(|len| offset.checked_add(len));
        assert!(
            end.is_some_and(|end| end <= self.header.length),
            "write of {} bytes at payload offset {offset} exceeds payload length {}",
            bytes.len(),
            self.header.length
        );
        self.view.storage.write_exact(self.payload_offset() + offset, bytes)
    }
}

impl<S: StorageBytesMut> ItemMut<'_, S> {
    /// Returns the payload bytes for writing, so that they can be populated
    /// in place (e.g., decompressed into).
    pub fn payload_bytes_mut(&mut self) -> Result<S::BytesMut<'_>, S::Error> {
        self.view.storage.bytes_mut(self.payload_offset(), self.header.length)
    }
}
