// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg_attr(not(feature = "std"), no_std)]

#[cfg(all(test, not(feature = "std")))]
compile_error!("tests require the `std` feature");

mod crc32;
mod decompress;
pub mod items;
mod storage;
mod view_mut;

pub use decompress::*;
pub use storage::*;
pub use view_mut::*;

use crc32::ItemCrc32;

use core::alloc::Layout;
use core::iter::FusedIterator;
use core::mem::MaybeUninit;
use core::ops::DerefMut;
use core::{error, fmt};

const HEADER_SIZE: u32 = size_of::<zbi::Header>() as u32;

/// Flag indicating that a ZBI storage item is compressed.
///
/// This is `ZBI_FLAGS_STORAGE_COMPRESSED` from <lib/zbi-format/internal/storage.h>;
/// it is deliberately not part of the public `zbi::Flags`, as it is only
/// meaningful for storage items.
const STORAGE_COMPRESSED_FLAG: zbi::Flags = zbi::Flags::from_bits_retain(1);

/// Returns whether `ty` is a `STORAGE_*` type, which share a protocol for
/// compression and the meaning of `extra`.
///
/// `STORAGE_BOOTFS_FACTORY` is misnamed and is not a storage type.
const fn is_storage_type(ty: zbi::Type) -> bool {
    matches!(ty, zbi::Type::STORAGE_RAMDISK | zbi::Type::STORAGE_BOOTFS | zbi::Type::STORAGE_KERNEL)
}

/// An ephemeral representation of a ZBI item yielded during iteration,
/// borrowing from the storage for `'storage`.
pub struct Item<'storage, S: Storage + 'storage> {
    /// The item header.
    pub header: zbi::Header,
    /// The item payload, as exposed by the storage.
    pub payload: S::Payload<'storage>,
    item_offset: u32,
}

impl<'storage, S: Storage> Item<'storage, S> {
    /// Returns the offset of the item header within the storage.
    pub const fn item_offset(&self) -> u32 {
        self.item_offset
    }

    /// Returns the offset of the item payload within the storage.
    pub const fn payload_offset(&self) -> u32 {
        self.item_offset + HEADER_SIZE
    }

    /// Returns whether the item is a compressed storage item.
    pub const fn is_compressed(&self) -> bool {
        is_storage_type(self.header.r#type) && self.header.flags.contains(STORAGE_COMPRESSED_FLAG)
    }

    /// Returns the uncompressed payload length in bytes.
    ///
    /// If the item is compressed, this is stored in `self.header.extra`. Otherwise,
    /// it is equal to `self.header.length`.
    pub const fn uncompressed_len(&self) -> u32 {
        if self.is_compressed() { self.header.extra } else { self.header.length }
    }
}

/// Errors encountered while copying or decompressing an item from one storage to another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyError<ReadError, WriteError> {
    /// Underlying source storage read failure at `offset` within the source.
    Read { offset: u32, error: ReadError },

    /// Underlying destination storage write or expansion failure at `offset`
    /// within the destination.
    Write { offset: u32, error: WriteError },

    /// Decompression failure of the item whose header is at `offset` within
    /// the source.
    Decompress { offset: u32, error: DecompressError },

    /// Destination storage capacity is insufficient.
    InsufficientCapacity { required: u32, actual: u32 },

    /// Source storage does not hold a valid ZBI to copy from.
    InvalidSource(Error<ReadError>),

    /// Destination storage does not hold a valid ZBI to append to.
    InvalidDestination(Error<WriteError>),

    /// Offset arithmetic overflowed.
    OffsetOverflow,
}

impl<ReadError, WriteError> CopyError<ReadError, WriteError> {
    /// Converts an error from operating on the source view.
    fn from_source(error: Error<ReadError>) -> Self {
        match error {
            Error::Storage { offset, error } => Self::Read { offset, error },
            Error::OffsetOverflow => Self::OffsetOverflow,
            error => Self::InvalidSource(error),
        }
    }

    /// Converts an error from operating on the destination view.
    fn from_destination(error: Error<WriteError>) -> Self {
        match error {
            Error::Storage { offset, error } => Self::Write { offset, error },
            Error::InsufficientCapacity { required, actual } => {
                Self::InsufficientCapacity { required, actual }
            }
            Error::OffsetOverflow => Self::OffsetOverflow,
            error => Self::InvalidDestination(error),
        }
    }
}

impl<ReadError, WriteError> fmt::Display for CopyError<ReadError, WriteError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { offset, .. } => {
                write!(f, "source read error at offset {offset}")
            }
            Self::Write { offset, .. } => {
                write!(f, "destination write error at offset {offset}")
            }
            Self::Decompress { offset, .. } => {
                write!(f, "decompression error for item at offset {offset}")
            }
            Self::InsufficientCapacity { required, actual } => {
                write!(
                    f,
                    "insufficient destination capacity: required {required} bytes, \
                     available {actual} bytes"
                )
            }
            Self::InvalidSource(error) => {
                write!(f, "source is not a valid ZBI: {error}")
            }
            Self::InvalidDestination(error) => {
                write!(f, "destination is not a valid ZBI: {error}")
            }
            Self::OffsetOverflow => {
                write!(f, "arithmetic overflow computing copy offset")
            }
        }
    }
}

impl<ReadError: error::Error + 'static, WriteError: error::Error + 'static> error::Error
    for CopyError<ReadError, WriteError>
{
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Read { error, .. } => Some(error),
            Self::Write { error, .. } => Some(error),
            Self::Decompress { error, .. } => Some(error),
            Self::InvalidSource(error) => Some(error),
            Self::InvalidDestination(error) => Some(error),
            _ => None,
        }
    }
}

// Manual impls rather than derives: a derive would bound `S` itself (e.g.,
// `S: Clone`) rather than the `S::Payload<'storage>` field.

impl<'storage, S: Storage> Clone for Item<'storage, S>
where
    S::Payload<'storage>: Clone,
{
    fn clone(&self) -> Self {
        Self { header: self.header, payload: self.payload.clone(), item_offset: self.item_offset }
    }
}

impl<'storage, S: Storage> Copy for Item<'storage, S> where S::Payload<'storage>: Copy {}

impl<'storage, S: Storage> fmt::Debug for Item<'storage, S>
where
    S::Payload<'storage>: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Item")
            .field("header", &self.header)
            .field("payload", &self.payload)
            .field("item_offset", &self.item_offset)
            .finish()
    }
}

impl<'storage, S: Storage> PartialEq for Item<'storage, S>
where
    S::Payload<'storage>: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.header == other.header
            && self.payload == other.payload
            && self.item_offset == other.item_offset
    }
}

impl<'storage, S: Storage> Eq for Item<'storage, S> where S::Payload<'storage>: Eq {}

/// Errors encountered while validating or iterating a ZBI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error<StorageError> {
    /// Underlying storage failure.
    Storage { offset: u32, error: StorageError },

    /// Storage is too small to contain the container header.
    TruncatedContainerHeader,

    /// Item/container magic number was invalid.
    InvalidHeaderMagic { offset: u32, magic: u32 },

    /// Header flags did not include `zbi::Flags::VERSION`.
    MissingVersionFlag { offset: u32, flags: zbi::Flags },

    /// Container header illegally set `zbi::Flags::CRC32`.
    UnexpectedCrc32Flag { offset: u32 },

    /// Header `crc32` field was not as expected: `ITEM_NO_CRC32` for an item
    /// without `Flags::CRC32`, or (when checked) the computed CRC32 of an item
    /// with it.
    InvalidCrc32 { offset: u32, actual: u32, expected: u32 },

    /// Container header type was not `zbi::Type::CONTAINER`.
    InvalidContainerType { offset: u32, actual: zbi::Type },

    /// Container header extra was not `zbi::CONTAINER_MAGIC`.
    InvalidContainerMagic { offset: u32, magic: u32 },

    /// Container length is not 8-byte aligned.
    MisalignedContainerLength { offset: u32, length: u32 },

    /// Storage capacity is smaller than container header length specifies.
    TruncatedContainer { expected: u32, actual: u32 },

    /// Container bounds ended before completing an item header.
    TruncatedItemHeader { offset: u32 },

    /// Item payload extends beyond container length.
    TruncatedItemPayload { offset: u32, length: u32 },

    /// Storage capacity is insufficient to hold the container.
    InsufficientCapacity { required: u32, actual: u32 },

    /// Offset arithmetic overflowed.
    OffsetOverflow,
}

impl<StorageError> fmt::Display for Error<StorageError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage { offset, .. } => {
                write!(f, "storage error at offset {offset}")
            }
            Self::TruncatedContainerHeader => {
                write!(f, "storage capacity is smaller than container header")
            }
            Self::InvalidHeaderMagic { offset, magic } => {
                write!(
                    f,
                    "header magic at offset {offset} was {magic:#x}, expected {:#x}",
                    zbi::ITEM_MAGIC
                )
            }
            Self::MissingVersionFlag { offset, flags } => {
                write!(f, "header flags at offset {offset} ({flags:?}) missing VERSION flag")
            }
            Self::UnexpectedCrc32Flag { offset } => {
                write!(f, "container header at offset {offset} must not set CRC32 flag")
            }
            Self::InvalidCrc32 { offset, actual, expected } => {
                write!(f, "header crc32 at offset {offset} was {actual:#x}, expected {expected:#x}")
            }
            Self::InvalidContainerType { offset, actual } => {
                write!(f, "expected container type at offset {offset}, found {actual:?}")
            }
            Self::InvalidContainerMagic { offset, magic: extra } => {
                write!(
                    f,
                    "container extra magic at offset {offset} was {extra:#x}, expected {:#x}",
                    zbi::CONTAINER_MAGIC,
                )
            }
            Self::MisalignedContainerLength { offset, length } => {
                write!(
                    f,
                    "container length {length} at offset {offset} is not aligned to {}",
                    zbi::ALIGNMENT
                )
            }
            Self::TruncatedContainer { expected, actual } => {
                write!(f, "container expects {expected} bytes, storage capacity is {actual}")
            }
            Self::TruncatedItemHeader { offset } => {
                write!(f, "storage truncated before item header at offset {offset}")
            }
            Self::TruncatedItemPayload { offset, length } => {
                write!(
                    f,
                    "item payload of {length} bytes at offset {offset} exceeds container bounds"
                )
            }
            Self::InsufficientCapacity { required, actual } => {
                write!(
                    f,
                    "insufficient storage capacity: required {required} bytes, \
                     available {actual} bytes"
                )
            }
            Self::OffsetOverflow => {
                write!(f, "arithmetic overflow computing item offset")
            }
        }
    }
}

impl<StorageError: error::Error + 'static> error::Error for Error<StorageError> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Storage { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// A view into a ZBI with abstract storage.
///
/// Iteration over a `View` is fallible: items yielded by the iterator have
/// type `Result<Item<'_, S>, Error<S::Error>>`, with payloads
/// borrowed from the view's storage.
///
/// # Examples
///
/// Iterating over items:
///
/// ```
/// use zbitl::{Item, View};
///
/// fn process_zbi(bytes: &[u8]) -> Result<(), zbitl::Error<!>> {
///     let view = View::new(bytes);
///     for item in &view {
///         let Item { header, payload, .. } = item?;
///         // ...
///     }
///     Ok(())
/// }
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct View<S> {
    storage: S,
}

impl<S: Storage> View<S> {
    /// Creates a view over the given storage.
    pub const fn new(storage: S) -> Self {
        Self { storage }
    }

    /// Returns a reference to the underlying storage.
    pub const fn storage(&self) -> &S {
        &self.storage
    }

    /// Returns a mutable reference to the underlying storage.
    pub const fn storage_mut(&mut self) -> &mut S {
        &mut self.storage
    }

    /// Consumes the view, returning the underlying storage.
    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Returns an iterator over the items in the ZBI.
    pub const fn iter(&self) -> Iter<'_, S> {
        Iter::new(&self.storage)
    }

    /// Returns the total size of the ZBI in bytes (container header included).
    pub fn size_bytes(&self) -> Result<u32, Error<S::Error>> {
        let header = self.container_header()?;
        // `container_header()` already validated that this does not overflow.
        Ok(HEADER_SIZE + header.length)
    }

    /// Reads and validates the container header without performing full iteration.
    pub fn container_header(&self) -> Result<zbi::Header, Error<S::Error>> {
        let capacity =
            self.storage.capacity().map_err(|error| Error::Storage { offset: 0, error })?;
        if capacity < HEADER_SIZE {
            return Err(Error::TruncatedContainerHeader);
        }
        let header = read_header(&self.storage, 0)?;
        check_container_header(&header)?;
        let total_len = HEADER_SIZE.checked_add(header.length).ok_or(Error::OffsetOverflow)?;
        if capacity < total_len {
            return Err(Error::TruncatedContainer { expected: total_len, actual: capacity });
        }
        Ok(header)
    }

    /// Copies the raw item payload bytes into `dest` at `dest_offset`,
    /// without decompression.
    ///
    /// This works between any pair of storages, copying through an
    /// intermediate buffer.
    pub fn copy_raw_item<Dest: StorageMut>(
        &self,
        item: &Item<'_, S>,
        dest: &mut Dest,
        dest_offset: u32,
    ) -> Result<(), CopyError<S::Error, Dest::Error>> {
        self.copy_range(dest, item.payload_offset(), item.header.length, dest_offset)
    }

    /// Copies the item header and raw payload bytes into `dest` at `dest_offset`.
    ///
    /// This works between any pair of storages, copying through an
    /// intermediate buffer.
    pub fn copy_raw_item_with_header<Dest: StorageMut>(
        &self,
        item: &Item<'_, S>,
        dest: &mut Dest,
        dest_offset: u32,
    ) -> Result<(), CopyError<S::Error, Dest::Error>> {
        let total_length =
            HEADER_SIZE.checked_add(item.header.length).ok_or(CopyError::OffsetOverflow)?;
        self.copy_range(dest, item.item_offset(), total_length, dest_offset)
    }

    /// Copies `length` bytes at `offset` into `dest` at `dest_offset`.
    fn copy_range<Dest: StorageMut>(
        &self,
        dest: &mut Dest,
        offset: u32,
        length: u32,
        dest_offset: u32,
    ) -> Result<(), CopyError<S::Error, Dest::Error>> {
        ensure_dest_capacity(dest, dest_offset, length)?;
        self.for_each_chunk(
            offset,
            length,
            |offset, error| CopyError::Read { offset, error },
            |chunk_offset, buf| {
                let dst_offset = dest_offset + (chunk_offset - offset);
                dest.write_exact(dst_offset, buf)
                    .map_err(|error| CopyError::Write { offset: dst_offset, error })
            },
        )
    }

    /// Reads `length` bytes at `offset` through a fixed-size intermediate
    /// buffer, calling `f` with each chunk and its offset in turn. Read
    /// failures are converted by `read_error`, given the offset at which they
    /// occurred.
    fn for_each_chunk<E>(
        &self,
        offset: u32,
        length: u32,
        read_error: impl Fn(u32, S::Error) -> E,
        mut f: impl FnMut(u32, &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut buf = [0u8; COPY_CHUNK_SIZE];
        let mut done = 0;
        while done < length {
            let chunk = (length - done).min(COPY_CHUNK_SIZE as u32);
            let buf = &mut buf[..chunk as usize];
            let chunk_offset = offset + done;
            self.storage
                .read_exact(chunk_offset, buf)
                .map_err(|error| read_error(chunk_offset, error))?;
            f(chunk_offset, buf)?;
            done += chunk;
        }
        Ok(())
    }

    /// Verifies the item's CRC32, if its header has `Flags::CRC32` set;
    /// items without the flag trivially pass.
    ///
    /// An item's CRC32 covers its header, with the `crc32` field zeroed,
    /// followed by its payload. Iteration does not verify CRC32s; this is
    /// opt-in, per item.
    pub fn check_crc32(&self, item: &Item<'_, S>) -> Result<(), Error<S::Error>> {
        if !item.header.flags.contains(zbi::Flags::CRC32) {
            return Ok(());
        }
        let mut crc = ItemCrc32::new(&item.header);
        self.for_each_chunk(
            item.payload_offset(),
            item.header.length,
            |offset, error| Error::Storage { offset, error },
            |_, buf| {
                crc.update(buf);
                Ok(())
            },
        )?;
        let crc = crc.finish();
        if crc != item.header.crc32 {
            return Err(Error::InvalidCrc32 {
                offset: item.item_offset(),
                actual: item.header.crc32,
                expected: crc,
            });
        }
        Ok(())
    }
}

impl<S: StorageBytes> View<S> {
    /// Copies an item payload into `dest` at `dest_offset`, decompressing it
    /// if it is a compressed storage item.
    ///
    /// Decompression is performed in one shot and so requires both the source
    /// and destination to be addressable in memory. `allocate_scratch` is
    /// invoked, only for compressed items, to obtain working memory of the
    /// given layout for the decompressor; the buffer it returns is released
    /// once decompression completes. Where a heap is available,
    /// [`HeapScratch::new`] serves.
    ///
    /// # Panics
    ///
    /// Panics if `allocate_scratch` returns a buffer that does not satisfy the
    /// requested layout (in size or alignment).
    pub fn copy_item<Dest, Buf, Alloc>(
        &self,
        item: &Item<'_, S>,
        dest: &mut Dest,
        dest_offset: u32,
        allocate_scratch: Alloc,
    ) -> Result<(), CopyError<S::Error, Dest::Error>>
    where
        Dest: StorageBytesMut,
        Buf: DerefMut<Target = [MaybeUninit<u8>]>,
        Alloc: FnOnce(Layout) -> Option<Buf>,
    {
        let length = item.uncompressed_len();
        ensure_dest_capacity(dest, dest_offset, length)?;

        let src_offset = item.payload_offset();
        let src = self
            .storage
            .bytes(src_offset, item.header.length)
            .map_err(|error| CopyError::Read { offset: src_offset, error })?;
        let mut dst = dest
            .bytes_mut(dest_offset, length)
            .map_err(|error| CopyError::Write { offset: dest_offset, error })?;
        if item.is_compressed() {
            decompress::decompress_into(&mut dst, &src, allocate_scratch)
                .map_err(|error| CopyError::Decompress { offset: item.item_offset(), error })
        } else {
            dst.copy_from_slice(&src);
            Ok(())
        }
    }
}

/// Size of the intermediate buffer used by buffered copies.
const COPY_CHUNK_SIZE: usize = 512;

/// Ensures `dest` can hold `length` bytes at `dest_offset`, growing it if it
/// is able to.
fn ensure_dest_capacity<Dest: StorageMut, R>(
    dest: &mut Dest,
    dest_offset: u32,
    length: u32,
) -> Result<(), CopyError<R, Dest::Error>> {
    let required = dest_offset.checked_add(length).ok_or(CopyError::OffsetOverflow)?;
    ensure_capacity(dest, required).map_err(CopyError::from_destination)
}

/// Ensures that `storage` can hold `required` bytes, growing it if it is able
/// to.
///
/// [`StorageMut::ensure_capacity`] is best-effort (storage that cannot grow
/// does nothing), so the capacity is re-checked afterwards.
fn ensure_capacity<S: StorageMut>(storage: &mut S, required: u32) -> Result<(), Error<S::Error>> {
    storage
        .ensure_capacity(required)
        .map_err(|error| Error::Storage { offset: required, error })?;
    let actual = storage.capacity().map_err(|error| Error::Storage { offset: 0, error })?;
    if actual < required {
        return Err(Error::InsufficientCapacity { required, actual });
    }
    Ok(())
}

impl<'storage, S: Storage> IntoIterator for &'storage View<S> {
    type Item = Result<Item<'storage, S>, Error<S::Error>>;
    type IntoIter = Iter<'storage, S>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IterState {
    Uninitialized,
    Iterating {
        offset: u32,
        limit: u32,
    },
    /// All items were yielded.
    Exhausted,
    /// An error was yielded; nothing further will be.
    Failed,
}

/// A fallible iterator over the items in a ZBI, borrowing the storage for
/// `'storage` and yielding `Result<Item<'storage, S>, Error<S::Error>>`.
#[must_use]
#[derive(Debug)]
pub struct Iter<'storage, S> {
    storage: &'storage S,
    state: IterState,
}

// Manual impls rather than derives: a derive would bound `S: Clone`, though
// only a reference to it is held.

impl<S> Clone for Iter<'_, S> {
    fn clone(&self) -> Self {
        Self { storage: self.storage, state: self.state }
    }
}

impl<'storage, S: Storage> Iter<'storage, S> {
    const fn new(storage: &'storage S) -> Self {
        Self { storage, state: IterState::Uninitialized }
    }
}

impl<'storage, S: Storage> Iterator for Iter<'storage, S> {
    type Item = Result<Item<'storage, S>, Error<S::Error>>;

    fn next(&mut self) -> Option<Self::Item> {
        let (offset, limit) = match self.state {
            IterState::Uninitialized => match View::new(self.storage).container_header() {
                // `container_header()` already validated that this does not overflow.
                Ok(header) => (HEADER_SIZE, HEADER_SIZE + header.length),
                Err(err) => {
                    self.state = IterState::Failed;
                    return Some(Err(err));
                }
            },
            IterState::Iterating { offset, limit } => (offset, limit),
            IterState::Exhausted | IterState::Failed => return None,
        };

        if offset == limit {
            self.state = IterState::Exhausted;
            return None;
        }

        let mut error = |err| {
            self.state = IterState::Failed;
            Some(Err(err))
        };

        let remaining = limit - offset;
        if remaining < HEADER_SIZE {
            return error(Error::TruncatedItemHeader { offset });
        }

        let header = match read_header(self.storage, offset) {
            Ok(hdr) => hdr,
            Err(err) => return error(err),
        };

        if let Err(err) = check_item_header(offset, &header) {
            return error(err);
        }

        let payload_offset = offset + HEADER_SIZE;
        if header.length > limit - payload_offset {
            return error(Error::TruncatedItemPayload { offset, length: header.length });
        }
        // `limit` and `payload_offset` are both `zbi::ALIGNMENT`-aligned, so
        // neither the rounding nor the addition can overflow.
        let next_offset = payload_offset + header.length.next_multiple_of(zbi::ALIGNMENT);

        let payload = match self
            .storage
            .payload(payload_offset, header.length)
            .map_err(|error| Error::Storage { offset: payload_offset, error })
        {
            Ok(payload) => payload,
            Err(err) => return error(err),
        };

        self.state = IterState::Iterating { offset: next_offset, limit };
        Some(Ok(Item { header, payload, item_offset: offset }))
    }
}

impl<'storage, S: Storage> FusedIterator for Iter<'storage, S> {}

/// Fills in the item header fields that are fixed by the format, so that a
/// header minted from a partial initializer passes validation:
///
/// * `magic` is set to [`zbi::ITEM_MAGIC`];
/// * [`zbi::Flags::VERSION`] is added to `flags`;
/// * `crc32` is set to [`zbi::ITEM_NO_CRC32`] unless [`zbi::Flags::CRC32`]
///   is set, in which case it is left for the caller to compute.
///
/// All other fields (`type`, `length`, `extra`, and the remaining flags) are
/// kept as given. Headers written by this crate are always sanitized, and an
/// item's CRC32 covers its sanitized header.
pub const fn sanitize_item_header(mut header: zbi::Header) -> zbi::Header {
    header.magic = zbi::ITEM_MAGIC;
    header.flags = header.flags.union(zbi::Flags::VERSION);
    if !header.flags.contains(zbi::Flags::CRC32) {
        header.crc32 = zbi::ITEM_NO_CRC32;
    }
    header
}

const fn check_item_header<StorageError>(
    offset: u32,
    header: &zbi::Header,
) -> Result<(), Error<StorageError>> {
    if header.magic != zbi::ITEM_MAGIC {
        return Err(Error::InvalidHeaderMagic { offset, magic: header.magic });
    }
    if !header.flags.contains(zbi::Flags::VERSION) {
        return Err(Error::MissingVersionFlag { offset, flags: header.flags });
    }
    if !header.flags.contains(zbi::Flags::CRC32) && header.crc32 != zbi::ITEM_NO_CRC32 {
        return Err(Error::InvalidCrc32 {
            offset,
            actual: header.crc32,
            expected: zbi::ITEM_NO_CRC32,
        });
    }
    Ok(())
}

fn check_container_header<StorageError>(header: &zbi::Header) -> Result<(), Error<StorageError>> {
    check_item_header(0, header)?;
    if header.r#type != zbi::Type::CONTAINER {
        return Err(Error::InvalidContainerType { offset: 0, actual: header.r#type });
    }
    if header.extra != zbi::CONTAINER_MAGIC {
        return Err(Error::InvalidContainerMagic { offset: 0, magic: header.extra });
    }
    if header.flags.contains(zbi::Flags::CRC32) {
        return Err(Error::UnexpectedCrc32Flag { offset: 0 });
    }
    if header.length % zbi::ALIGNMENT != 0 {
        return Err(Error::MisalignedContainerLength { offset: 0, length: header.length });
    }
    Ok(())
}

fn read_header<S: Storage>(storage: &S, offset: u32) -> Result<zbi::Header, Error<S::Error>> {
    let mut bytes = [0u8; HEADER_SIZE as usize];
    storage.read_exact(offset, &mut bytes).map_err(|error| Error::Storage { offset, error })?;
    Ok(zerocopy::transmute!(bytes))
}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;

    const EMPTY_ZBI: &[u8] = include_bytes!("../tests/data/empty.zbi");
    const ONE_ITEM_ZBI: &[u8; 80] = include_bytes!("../tests/data/one-item.zbi");
    const MULTIPLE_ITEMS_ZBI: &[u8] = include_bytes!("../tests/data/multiple-small-items.zbi");
    const PAGE_BOUNDARY_ZBI: &[u8] =
        include_bytes!("../tests/data/second-item-on-page-boundary.zbi");
    const COMPRESSED_ITEM_ZBI: &[u8] = include_bytes!("../tests/data/compressed-item.zbi");
    const BOOTFS_ZBI: &[u8] = include_bytes!("../tests/data/bootfs.zbi");
    const BAD_CRC_ITEM_ZBI: &[u8] = include_bytes!("../tests/data/bad-crc-item.zbi");

    /// A scratch allocator that always fails.
    fn no_scratch(_layout: Layout) -> Option<HeapScratch> {
        None
    }

    /// An otherwise-blank item header of the given type, as a caller would
    /// pass to `append`.
    fn header(r#type: zbi::Type) -> zbi::Header {
        zbi::Header {
            r#type,
            length: 0,
            extra: 0,
            flags: zbi::Flags::empty(),
            reserved0: 0,
            reserved1: 0,
            magic: 0,
            crc32: 0,
        }
    }

    trait StorageContext {
        type Storage<'a>: Storage
        where
            Self: 'a;

        fn new(bytes: &[u8]) -> Self;

        fn storage(&mut self) -> Self::Storage<'_>;

        /// Materializes an item's payload as bytes, however this storage
        /// exposes payloads.
        fn payload_bytes<'a, 's>(
            storage: &'s Self::Storage<'a>,
            payload: <Self::Storage<'a> as Storage>::Payload<'s>,
            length: u32,
        ) -> Vec<u8>;

        /// Reads back the full contents of the storage.
        fn contents(storage: &Self::Storage<'_>) -> Vec<u8>;
    }

    struct SliceContext(Vec<u8>);

    impl StorageContext for SliceContext {
        type Storage<'a> = &'a [u8];

        fn new(bytes: &[u8]) -> Self {
            SliceContext(bytes.to_vec())
        }

        fn storage(&mut self) -> Self::Storage<'_> {
            self.0.as_slice()
        }

        fn payload_bytes(_storage: &&[u8], payload: &[u8], length: u32) -> Vec<u8> {
            assert_eq!(payload.len(), length as usize);
            payload.to_vec()
        }

        fn contents(storage: &&[u8]) -> Vec<u8> {
            storage.to_vec()
        }
    }

    struct MutSliceContext(Vec<u8>);

    impl StorageContext for MutSliceContext {
        type Storage<'a> = &'a mut [u8];

        fn new(bytes: &[u8]) -> Self {
            MutSliceContext(bytes.to_vec())
        }

        fn storage(&mut self) -> Self::Storage<'_> {
            self.0.as_mut_slice()
        }

        fn payload_bytes(_storage: &&mut [u8], payload: &[u8], length: u32) -> Vec<u8> {
            assert_eq!(payload.len(), length as usize);
            payload.to_vec()
        }

        fn contents(storage: &&mut [u8]) -> Vec<u8> {
            storage.to_vec()
        }
    }

    macro_rules! generate_basic_tests {
        ($context_type:ident) => {
            #[test]
            fn empty_buffer_fails() {
                let mut ctx = $context_type::new(&[]);
                let storage = ctx.storage();
                let view = View::new(&storage);
                assert_eq!(
                    view.container_header().unwrap_err(),
                    Error::TruncatedContainerHeader
                );
                let mut it = view.iter();
                assert_eq!(it.next(), Some(Err(Error::TruncatedContainerHeader)));
                assert_eq!(it.next(), None);
            }

            #[test]
            fn test_data_empty() {
                let mut ctx = $context_type::new(EMPTY_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let header = view.container_header().expect("container header valid");
                assert_eq!(header.r#type, zbi::Type::CONTAINER);
                assert_eq!(header.length, 0);
                assert_eq!(header.extra, zbi::CONTAINER_MAGIC);
                assert_eq!(view.size_bytes().expect("size valid"), HEADER_SIZE);

                assert_eq!(view.iter().next(), None);
            }

            #[test]
            fn test_data_one_item() {
                let mut ctx = $context_type::new(ONE_ITEM_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let header = view.container_header().expect("container header valid");
                assert_eq!(header.r#type, zbi::Type::CONTAINER);
                assert_eq!(view.size_bytes().expect("size valid"), ONE_ITEM_ZBI.len() as u32);

                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), 1);
                let item = &items[0];
                assert_eq!(item.header.r#type, zbi::Type::IMAGE_ARGS);
                assert_eq!(item.header.length, 11);
                assert_eq!(item.item_offset(), HEADER_SIZE);
                assert_eq!(item.payload_offset(), 2 * HEADER_SIZE);
                assert_eq!(
                    $context_type::payload_bytes(&storage, item.payload, item.header.length),
                    b"hello world"
                );
            }

            #[test]
            fn test_data_multiple_small_items() {
                let expected_payloads: [&[u8]; 10] = [
                    b"Four score and seven years ago our fathers brought forth on this \
                      continent, a new nation, conceived in Liberty, and dedicated to the \
                      proposition that all men are created equal.",
                    b"Now we are engaged in a great civil war, testing whether that nation, \
                      or any nation so conceived and so dedicated, can long endure.",
                    b"We are met on a great battle-field of that war.",
                    b"We have come to dedicate a portion of that field, as a final resting \
                      place for those who here gave their lives that that nation might live.",
                    b"It is altogether fitting and proper that we should do this.",
                    b"But, in a larger sense, we can not dedicate -- we can not consecrate -- \
                      we can not hallow -- this ground.",
                    b"The brave men, living and dead, who struggled here, have consecrated \
                      it, far above our poor power to add or detract.",
                    b"The world will little note, nor long remember what we say here, but it \
                      can never forget what they did here.",
                    b"It is for us the living, rather, to be dedicated here to the unfinished \
                      work which they who fought here have thus far so nobly advanced.",
                    b"It is rather for us to be here dedicated to the great task remaining \
                      before us -- that from these honored dead we take increased devotion to \
                      that cause for which they gave the last full measure of devotion -- \
                      that we here highly resolve that these dead shall not have died in \
                      vain -- that this nation, under God, shall have a new birth of freedom \
                      -- and that government of the people, by the people, for the people, \
                      shall not perish from the earth.",
                ];

                let mut ctx = $context_type::new(MULTIPLE_ITEMS_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), expected_payloads.len());

                let mut expected_offset = HEADER_SIZE;
                for (item, expected) in items.iter().zip(expected_payloads.iter()) {
                    assert_eq!(item.header.r#type, zbi::Type::IMAGE_ARGS);
                    assert_eq!(item.header.length, expected.len() as u32);
                    assert_eq!(item.item_offset(), expected_offset);
                    assert_eq!(item.payload_offset(), expected_offset + HEADER_SIZE);
                    assert_eq!(
                        $context_type::payload_bytes(&storage, item.payload, item.header.length),
                        *expected
                    );
                    expected_offset = item.payload_offset()
                        + item.header.length.next_multiple_of(zbi::ALIGNMENT);
                }
                assert_eq!(view.size_bytes().expect("size valid"), expected_offset);
            }

            #[test]
            fn test_data_second_item_on_page_boundary() {
                let mut ctx = $context_type::new(PAGE_BOUNDARY_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), 2);

                let first = &items[0];
                assert_eq!(first.header.r#type, zbi::Type::IMAGE_ARGS);
                assert_eq!(first.header.length, 4032);
                assert_eq!(
                    $context_type::payload_bytes(&storage, first.payload, first.header.length),
                    vec![b'X'; 4032]
                );

                let second = &items[1];
                assert_eq!(second.header.r#type, zbi::Type::IMAGE_ARGS);
                assert_eq!(second.header.length, 32);
                assert_eq!(
                    $context_type::payload_bytes(&storage, second.payload, second.header.length),
                    vec![b'Y'; 32]
                );
            }

            #[test]
            fn test_data_compressed_item() {
                let mut ctx = $context_type::new(COMPRESSED_ITEM_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].header.r#type, zbi::Type::STORAGE_RAMDISK);
                assert!(items[0].is_compressed());
                assert_eq!(items[0].uncompressed_len(), 26);
            }

            #[test]
            fn test_data_bootfs() {
                let mut ctx = $context_type::new(BOOTFS_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].header.r#type, zbi::Type::STORAGE_BOOTFS);
            }

            #[test]
            fn unknown_item_type() {
                // Item types are open-ended: an unrecognized type must iterate
                // normally rather than fail validation.
                const UNKNOWN: zbi::Type = zbi::Type::from_raw(0xdead_beef);
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[32..36].copy_from_slice(&UNKNOWN.as_raw().to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let items = view
                    .iter()
                    .collect::<Result<Vec<_>, _>>()
                    .expect("iteration succeeded");
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].header.r#type, UNKNOWN);
                assert_eq!(items[0].header.length, 11);
            }

            #[test]
            fn invalid_container_magic() {
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[24..28].copy_from_slice(&0xdeadbeefu32.to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut it = view.iter();
                assert_eq!(
                    it.next(),
                    Some(Err(Error::InvalidHeaderMagic { offset: 0, magic: 0xdeadbeef }))
                );
                assert_eq!(it.next(), None);
            }

            #[test]
            fn invalid_container_extra_magic() {
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[8..12].copy_from_slice(&0u32.to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut it = view.iter();
                assert_eq!(
                    it.next(),
                    Some(Err(Error::InvalidContainerMagic { offset: 0, magic: 0 }))
                );
                assert_eq!(it.next(), None);
            }

            #[test]
            fn misaligned_container_length() {
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[4..8].copy_from_slice(&5u32.to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut it = view.iter();
                assert_eq!(
                    it.next(),
                    Some(Err(Error::MisalignedContainerLength { offset: 0, length: 5 }))
                );
                assert_eq!(it.next(), None);
            }

            #[test]
            fn truncated_item_header() {
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[4..8].copy_from_slice(&16u32.to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut it = view.iter();
                assert_eq!(
                    it.next(),
                    Some(Err(Error::TruncatedItemHeader { offset: HEADER_SIZE }))
                );
                assert_eq!(it.next(), None);
            }

            #[test]
            fn truncated_item_payload() {
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[4..8].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());

                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut it = view.iter();
                assert_eq!(
                    it.next(),
                    Some(Err(Error::TruncatedItemPayload { offset: HEADER_SIZE, length: 11 }))
                );
                assert_eq!(it.next(), None);
            }

            #[test]
            fn iteration_example() {
                let mut ctx = $context_type::new(MULTIPLE_ITEMS_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let mut count = 0;
                let mut total_payload_len = 0;
                for item in &view {
                    let item = item.unwrap();
                    assert_eq!(item.header.r#type, zbi::Type::IMAGE_ARGS);
                    total_payload_len += item.header.length;
                    count += 1;
                }
                assert_eq!(count, 10);
                assert!(total_payload_len > 0);
            }

            #[test]
            fn check_crc32() {
                // Items emitted by the `zbi` tool carry CRC32s.
                let mut ctx = $context_type::new(ONE_ITEM_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(item.header.flags.contains(zbi::Flags::CRC32));
                assert_eq!(view.check_crc32(&item), Ok(()));

                // A payload larger than the intermediate buffer.
                let mut ctx = $context_type::new(PAGE_BOUNDARY_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                for item in &view {
                    let item = item.expect("item valid");
                    assert!(item.header.flags.contains(zbi::Flags::CRC32));
                    assert_eq!(view.check_crc32(&item), Ok(()));
                }

                // A bad CRC is reported.
                let mut ctx = $context_type::new(BAD_CRC_ITEM_ZBI);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(matches!(
                    view.check_crc32(&item),
                    Err(Error::InvalidCrc32 { offset, actual, .. })
                        if offset == item.item_offset() && actual == item.header.crc32
                ));

                // The header is covered too: corrupting `extra` without
                // recomputing the CRC fails.
                let mut bytes = *ONE_ITEM_ZBI;
                let extra_offset = (HEADER_SIZE + 8) as usize;
                bytes[extra_offset..extra_offset + 4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(matches!(view.check_crc32(&item), Err(Error::InvalidCrc32 { .. })));

                // Items without the flag trivially pass.
                let mut bytes = *ONE_ITEM_ZBI;
                let flags_offset = (HEADER_SIZE + 12) as usize;
                bytes[flags_offset..flags_offset + 4]
                    .copy_from_slice(&zbi::Flags::VERSION.bits().to_le_bytes());
                let crc_offset = (HEADER_SIZE + 28) as usize;
                bytes[crc_offset..crc_offset + 4].copy_from_slice(&zbi::ITEM_NO_CRC32.to_le_bytes());
                let mut ctx = $context_type::new(&bytes);
                let storage = ctx.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(!item.header.flags.contains(zbi::Flags::CRC32));
                assert_eq!(view.check_crc32(&item), Ok(()));
            }
        };
    }

    /// Tests exercising `copy_raw_item*` from `$src` into `$dst`.
    macro_rules! generate_raw_copy_tests {
        ($src:ident, $dst:ident) => {
            #[test]
            fn raw_copy() {
                let mut src = $src::new(ONE_ITEM_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();

                // At a nonzero destination offset.
                let mut dst = $dst::new(&[0u8; 16]);
                let mut dest = dst.storage();
                view.copy_raw_item(&item, &mut dest, 5).expect("copy_raw_item succeeded");
                let out = $dst::contents(&dest);
                assert_eq!(&out[5..], b"hello world");
                assert_eq!(&out[..5], &[0; 5]);
            }

            #[test]
            fn raw_copy_with_header() {
                let mut src = $src::new(ONE_ITEM_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();

                let mut dst = $dst::new(&[0u8; HEADER_SIZE as usize + 11]);
                let mut dest = dst.storage();
                view.copy_raw_item_with_header(&item, &mut dest, 0)
                    .expect("copy_raw_item_with_header succeeded");
                let out = $dst::contents(&dest);
                // Header plus payload, excluding the trailing alignment padding.
                assert_eq!(&out[..], &ONE_ITEM_ZBI[HEADER_SIZE as usize..][..out.len()]);
            }

            #[test]
            fn raw_copy_multiple_chunks() {
                // A payload larger than the intermediate buffer.
                let mut src = $src::new(PAGE_BOUNDARY_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert!(item.header.length as usize > COPY_CHUNK_SIZE);

                let mut dst = $dst::new(&vec![0u8; item.header.length as usize]);
                let mut dest = dst.storage();
                view.copy_raw_item(&item, &mut dest, 0).expect("copy_raw_item succeeded");
                assert_eq!($dst::contents(&dest), vec![b'X'; item.header.length as usize]);
            }
        };
    }

    /// Tests exercising `copy_item` from `$src` (`StorageBytes`) into `$dst`
    /// (`StorageBytesMut`).
    macro_rules! generate_copy_item_tests {
        ($src:ident, $dst:ident) => {
            #[test]
            fn copy_uncompressed() {
                let mut src = $src::new(ONE_ITEM_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert!(!item.is_compressed());

                let mut dst = $dst::new(&[0u8; 11]);
                let mut dest = dst.storage();
                view.copy_item(&item, &mut dest, 0, HeapScratch::new).expect("copy_item succeeded");
                assert_eq!($dst::contents(&dest), b"hello world");
            }

            #[test]
            fn copy_uncompressed_across_page_boundary() {
                // The second item's payload starts on a page boundary and the
                // first's spans most of a page; together they exercise source
                // ranges that do not start page-aligned and ranges that do.
                let mut src = $src::new(PAGE_BOUNDARY_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let items = view.iter().collect::<Result<Vec<_>, _>>().unwrap();
                assert_eq!(items.len(), 2);

                let first = &items[0];
                let mut dst = $dst::new(&vec![0u8; first.header.length as usize]);
                let mut dest = dst.storage();
                view.copy_item(first, &mut dest, 0, no_scratch).expect("copy_item succeeded");
                assert_eq!($dst::contents(&dest), vec![b'X'; first.header.length as usize]);

                let second = &items[1];
                let mut dst = $dst::new(&vec![0u8; second.header.length as usize]);
                let mut dest = dst.storage();
                view.copy_item(second, &mut dest, 0, no_scratch).expect("copy_item succeeded");
                assert_eq!($dst::contents(&dest), vec![b'Y'; second.header.length as usize]);
            }

            #[test]
            fn decompress_copy() {
                let mut src = $src::new(COMPRESSED_ITEM_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert!(item.is_compressed());

                let mut dst = $dst::new(&[0u8; 26]);
                let mut dest = dst.storage();
                view.copy_item(&item, &mut dest, 0, HeapScratch::new).expect("copy_item succeeded");
                assert_eq!($dst::contents(&dest), b"abcdefghijklmnopqrstuvwxyz");

                // `copy_raw_item` copies the compressed bytes verbatim.
                let mut dst = $dst::new(&vec![0u8; item.header.length as usize]);
                let mut dest = dst.storage();
                view.copy_raw_item(&item, &mut dest, 0).expect("copy_raw_item succeeded");
                assert_eq!(
                    $dst::contents(&dest),
                    $src::payload_bytes(&storage, item.payload, item.header.length)
                );
            }

            #[test]
            fn decompress_scratch_failure() {
                let mut src = $src::new(COMPRESSED_ITEM_ZBI);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();

                let mut dst = $dst::new(&[0u8; 26]);
                let mut dest = dst.storage();
                assert_eq!(
                    view.copy_item(&item, &mut dest, 0, no_scratch),
                    Err(CopyError::Decompress {
                        offset: item.item_offset(),
                        error: DecompressError::AllocationFailure { layout: scratch_layout() },
                    })
                );
            }

            #[test]
            fn decompress_corrupt_payload() {
                // Clobber the start of the zstd frame.
                let mut bytes = COMPRESSED_ITEM_ZBI.to_vec();
                let payload_offset = 2 * HEADER_SIZE as usize;
                bytes[payload_offset..payload_offset + 4].fill(0);

                let mut src = $src::new(&bytes);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert!(item.is_compressed());

                let mut dst = $dst::new(&[0u8; 26]);
                let mut dest = dst.storage();
                let error = view.copy_item(&item, &mut dest, 0, HeapScratch::new).unwrap_err();
                let CopyError::Decompress { offset, error: error @ DecompressError::Zstd(_) } =
                    error
                else {
                    panic!("unexpected error: {error:?}");
                };
                assert_eq!(offset, item.item_offset());
                assert!(format!("{error}").starts_with("ZSTD error: "), "{error}");
            }

            #[test]
            fn decompress_size_mismatch() {
                // Claim an uncompressed size one larger than the frame yields.
                let mut bytes = COMPRESSED_ITEM_ZBI.to_vec();
                let extra_offset = HEADER_SIZE as usize + 8;
                bytes[extra_offset..extra_offset + 4].copy_from_slice(&27u32.to_le_bytes());

                let mut src = $src::new(&bytes);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert_eq!(item.uncompressed_len(), 27);

                let mut dst = $dst::new(&[0u8; 27]);
                let mut dest = dst.storage();
                assert_eq!(
                    view.copy_item(&item, &mut dest, 0, HeapScratch::new),
                    Err(CopyError::Decompress {
                        offset: item.item_offset(),
                        error: DecompressError::SizeMismatch { expected: 27, actual: 26 },
                    })
                );
            }

            #[test]
            fn compressed_flag_only_applies_to_storage_types() {
                // Set the STORAGE_COMPRESSED bit on an IMAGE_ARGS item: it must
                // not be treated as compressed, and `extra` must not be read as
                // a size.
                let mut bytes = *ONE_ITEM_ZBI;
                let flags_offset = (HEADER_SIZE + 12) as usize;
                let flags =
                    u32::from_le_bytes(bytes[flags_offset..flags_offset + 4].try_into().unwrap());
                bytes[flags_offset..flags_offset + 4].copy_from_slice(&(flags | 1).to_le_bytes());

                let mut src = $src::new(&bytes);
                let storage = src.storage();
                let view = View::new(&storage);
                let item = view.iter().next().unwrap().unwrap();
                assert_eq!(item.header.r#type, zbi::Type::IMAGE_ARGS);
                assert!(!item.is_compressed());
                assert_eq!(item.uncompressed_len(), 11);

                let mut dst = $dst::new(&[0u8; 11]);
                let mut dest = dst.storage();
                view.copy_item(&item, &mut dest, 0, no_scratch)
                    .expect("copy_item without scratch succeeded");
                assert_eq!($dst::contents(&dest), b"hello world");
            }
        };
    }

    /// Tests exercising in-place mutation of `$context_type` storage.
    macro_rules! generate_view_mut_tests {
        ($context_type:ident) => {
            #[test]
            fn clear_yields_empty_zbi() {
                let mut ctx = $context_type::new(&[0xffu8; 64]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    assert_eq!(image.size_bytes().expect("size valid"), HEADER_SIZE);
                    assert_eq!(image.iter().next(), None);
                }
                let contents = $context_type::contents(&storage);
                assert_eq!(&contents[..EMPTY_ZBI.len()], EMPTY_ZBI);
            }

            #[test]
            fn append_to_non_zbi_fails() {
                let mut ctx = $context_type::new(&[0u8; 64]);
                let mut storage = ctx.storage();
                let mut image = View::new(&mut storage);
                assert_eq!(
                    image.append(header(zbi::Type::CMDLINE), b"x"),
                    Err(Error::InvalidHeaderMagic { offset: 0, magic: 0 })
                );

                let src = View::new(ONE_ITEM_ZBI.as_slice());
                assert_eq!(
                    image.extend(src.iter()),
                    Err(CopyError::InvalidDestination(Error::InvalidHeaderMagic {
                        offset: 0,
                        magic: 0
                    }))
                );
            }

            #[test]
            fn append_items() {
                // Non-zero fill, so that zeroed padding is actually verified.
                let mut ctx = $context_type::new(&[0xffu8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    image.append(header(zbi::Type::CMDLINE), b"hello").expect("append");
                    image.append(header(zbi::Type::DISCARD), b"").expect("append");
                    image.append(header(zbi::Type::CMDLINE), b"12345678").expect("append");
                    assert_eq!(image.size_bytes().expect("size valid"), 4 * HEADER_SIZE + 16);
                }

                let view = View::new(&storage);
                let items =
                    view.iter().collect::<Result<Vec<_>, _>>().expect("iteration succeeded");
                assert_eq!(items.len(), 3);

                let first = &items[0];
                assert_eq!(first.header.r#type, zbi::Type::CMDLINE);
                assert_eq!(first.header.length, 5);
                assert_eq!(first.header.magic, zbi::ITEM_MAGIC);
                assert!(first.header.flags.contains(zbi::Flags::VERSION));
                assert_eq!(first.header.crc32, zbi::ITEM_NO_CRC32);
                assert_eq!(first.item_offset(), HEADER_SIZE);
                assert_eq!($context_type::payload_bytes(&storage, first.payload, 5), b"hello");

                let second = &items[1];
                assert_eq!(second.header.r#type, zbi::Type::DISCARD);
                assert_eq!(second.header.length, 0);
                assert_eq!(second.item_offset(), 2 * HEADER_SIZE + 8);

                let third = &items[2];
                assert_eq!(third.header.r#type, zbi::Type::CMDLINE);
                assert_eq!(third.header.length, 8);
                assert_eq!($context_type::payload_bytes(&storage, third.payload, 8), b"12345678");

                // Alignment padding after the first payload is zeroed.
                let contents = $context_type::contents(&storage);
                let padding = first.payload_offset() as usize + 5;
                assert_eq!(&contents[padding..padding + 3], &[0, 0, 0]);
            }

            #[test]
            fn append_computes_crc32() {
                // Appending the golden item (an IMAGE_ARGS item with a CRC32)
                // into a non-zero-filled buffer must reproduce the golden ZBI
                // byte for byte.
                let mut ctx = $context_type::new(&[0xffu8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    let mut hdr = header(zbi::Type::IMAGE_ARGS);
                    hdr.flags = zbi::Flags::CRC32;
                    image.append(hdr, b"hello world").expect("append");
                }
                let contents = $context_type::contents(&storage);
                assert_eq!(&contents[..ONE_ITEM_ZBI.len()], ONE_ITEM_ZBI);

                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(item.header.flags.contains(zbi::Flags::CRC32));
                let mut expected = ItemCrc32::new(&item.header);
                expected.update(b"hello world");
                assert_eq!(item.header.crc32, expected.finish());
                assert_eq!(view.check_crc32(&item), Ok(()));
            }

            #[test]
            fn append_uninit_then_fill() {
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    let mut hdr = header(zbi::Type::CMDLINE);
                    hdr.length = 5;
                    let mut item = image.append_uninit(hdr).expect("append_uninit");
                    assert_eq!(item.header().length, 5);
                    assert_eq!(item.header().magic, zbi::ITEM_MAGIC);
                    assert_eq!(item.item_offset(), HEADER_SIZE);
                    assert_eq!(item.payload_offset(), 2 * HEADER_SIZE);
                    item.write_payload(0, b"ab").expect("write");
                    item.write_payload(2, b"cde").expect("write");
                }

                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert_eq!(item.header.length, 5);
                assert_eq!($context_type::payload_bytes(&storage, item.payload, 5), b"abcde");
            }

            #[test]
            fn append_uninit_with_crc32_then_set_header() {
                let payload = b"hello world";
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    let mut hdr = header(zbi::Type::CMDLINE);
                    hdr.flags = zbi::Flags::CRC32;
                    hdr.length = payload.len() as u32;
                    let mut item = image.append_uninit(hdr).expect("append_uninit");
                    item.write_payload(0, payload).expect("write");

                    // The CRC covers the sanitized header followed by the
                    // payload.
                    let mut crc = ItemCrc32::new(item.header());
                    crc.update(payload);
                    let crc = crc.finish();
                    let mut hdr = *item.header();
                    hdr.crc32 = crc;
                    item.set_header(hdr).expect("set_header");
                    assert_eq!(item.header().crc32, crc);
                }

                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert!(item.header.flags.contains(zbi::Flags::CRC32));
                assert_eq!(view.check_crc32(&item), Ok(()));
                assert_ne!(item.header.crc32, 0);
                assert_ne!(item.header.crc32, zbi::ITEM_NO_CRC32);

                // Matches what `append` would have computed.
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    let mut hdr = header(zbi::Type::CMDLINE);
                    hdr.flags = zbi::Flags::CRC32;
                    image.append(hdr, payload).expect("append");
                }
                let view = View::new(&storage);
                let appended = view.iter().next().unwrap().expect("item valid");
                assert_eq!(appended.header.crc32, item.header.crc32);
            }

            #[test]
            #[should_panic(expected = "exceeds payload length")]
            fn write_payload_out_of_range_panics() {
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                let mut image = View::new(&mut storage);
                image.clear().expect("clear succeeded");
                let mut hdr = header(zbi::Type::CMDLINE);
                hdr.length = 4;
                let mut item = image.append_uninit(hdr).expect("append_uninit");
                let _ = item.write_payload(2, b"abc");
            }

            #[test]
            fn set_header_preserves_length() {
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    let mut hdr = header(zbi::Type::CMDLINE);
                    hdr.length = 3;
                    let mut item = image.append_uninit(hdr).expect("append_uninit");
                    item.set_header(header(zbi::Type::DISCARD)).expect("set_header");
                    assert_eq!(item.header().r#type, zbi::Type::DISCARD);
                    assert_eq!(item.header().length, 3);
                }

                let view = View::new(&storage);
                let item = view.iter().next().unwrap().expect("item valid");
                assert_eq!(item.header.r#type, zbi::Type::DISCARD);
                assert_eq!(item.header.length, 3);
            }

            #[test]
            fn extend_from_view() {
                let mut ctx = $context_type::new(&[0u8; 256]);
                let mut storage = ctx.storage();
                let src = View::new(ONE_ITEM_ZBI.as_slice());
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    image.extend(src.iter()).expect("extend");
                }
                // A single item extended into an empty container reproduces
                // the source byte for byte.
                let contents = $context_type::contents(&storage);
                assert_eq!(&contents[..ONE_ITEM_ZBI.len()], ONE_ITEM_ZBI);

                {
                    let mut image = View::new(&mut storage);
                    image.extend(src.iter()).expect("extend");
                }
                let view = View::new(&storage);
                let items =
                    view.iter().collect::<Result<Vec<_>, _>>().expect("iteration succeeded");
                assert_eq!(items.len(), 2);
                for item in &items {
                    assert_eq!(item.header.r#type, zbi::Type::IMAGE_ARGS);
                    assert_eq!(
                        $context_type::payload_bytes(&storage, item.payload, item.header.length),
                        b"hello world"
                    );
                }
            }

            #[test]
            fn extend_from_iterator_position() {
                let mut ctx = $context_type::new(&[0u8; 2048]);
                let mut storage = ctx.storage();
                let src = View::new(MULTIPLE_ITEMS_ZBI);

                // Skip the first two items; the rest are appended in one go.
                let mut it = src.iter();
                let skipped = [it.next().unwrap().unwrap(), it.next().unwrap().unwrap()];
                let remaining = skipped[1].payload_offset()
                    + skipped[1].header.length.next_multiple_of(zbi::ALIGNMENT);
                {
                    let mut image = View::new(&mut storage);
                    image.clear().expect("clear succeeded");
                    image.extend(it).expect("extend");
                    assert_eq!(
                        image.size_bytes().expect("size valid"),
                        HEADER_SIZE + (src.size_bytes().unwrap() - remaining)
                    );
                }

                let view = View::new(&storage);
                let items =
                    view.iter().collect::<Result<Vec<_>, _>>().expect("iteration succeeded");
                let expected = src.iter().skip(2).map(Result::unwrap).collect::<Vec<_>>();
                assert_eq!(items.len(), expected.len());
                for (item, expected) in items.iter().zip(&expected) {
                    assert_eq!(item.header, expected.header);
                    assert_eq!(
                        $context_type::payload_bytes(&storage, item.payload, item.header.length),
                        expected.payload
                    );
                }

                // An exhausted iterator appends nothing.
                let mut it = src.iter();
                it.by_ref().for_each(drop);
                {
                    let mut image = View::new(&mut storage);
                    image.extend(it).expect("extend");
                }
                assert_eq!(View::new(&storage).iter().count(), expected.len());
            }

            #[test]
            fn extend_from_non_zbi_fails() {
                let mut ctx = $context_type::new(&[0u8; 64]);
                let mut storage = ctx.storage();
                let mut image = View::new(&mut storage);
                image.clear().expect("clear succeeded");
                let src = View::new([0u8; 64].as_slice());
                assert_eq!(
                    image.extend(src.iter()),
                    Err(CopyError::InvalidSource(Error::InvalidHeaderMagic {
                        offset: 0,
                        magic: 0
                    }))
                );
            }

            #[test]
            #[should_panic(expected = "iterator that has yielded an error")]
            fn extend_from_failed_iterator_panics() {
                let mut ctx = $context_type::new(&[0u8; 64]);
                let mut storage = ctx.storage();
                let mut image = View::new(&mut storage);
                image.clear().expect("clear succeeded");

                // Corrupt the item magic so that iteration fails on the first
                // item.
                let mut bytes = *ONE_ITEM_ZBI;
                bytes[(HEADER_SIZE + 24) as usize..][..4].copy_from_slice(&0u32.to_le_bytes());
                let src = View::new(bytes.as_slice());
                let mut it = src.iter();
                assert!(matches!(it.next(), Some(Err(Error::InvalidHeaderMagic { .. }))));
                let _ = image.extend(it);
            }
        };
    }

    mod slice {
        use super::*;

        generate_basic_tests!(SliceContext);
        generate_raw_copy_tests!(SliceContext, MutSliceContext);
        generate_copy_item_tests!(SliceContext, MutSliceContext);

        #[test]
        fn items_outlive_iterator() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = {
                let mut it = view.iter();
                let item = it.next().unwrap().unwrap();
                assert_eq!(it.next(), None);
                item
            };
            assert_eq!(item.payload, b"hello world");
        }

        #[test]
        fn raw_copy_insufficient_capacity() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let mut out = [0u8; 10];
            assert_eq!(
                view.copy_raw_item(&item, &mut out.as_mut_slice(), 4),
                Err(CopyError::InsufficientCapacity { required: 15, actual: 10 })
            );
        }

        #[test]
        fn copy_insufficient_capacity() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let mut out = [0u8; 10];
            assert_eq!(
                view.copy_item(&item, &mut out.as_mut_slice(), 0, HeapScratch::new),
                Err(CopyError::InsufficientCapacity { required: 11, actual: 10 })
            );
        }
    }

    mod mut_slice {
        use super::*;

        generate_basic_tests!(MutSliceContext);
        generate_raw_copy_tests!(MutSliceContext, MutSliceContext);
        generate_copy_item_tests!(MutSliceContext, MutSliceContext);
        generate_view_mut_tests!(MutSliceContext);

        #[test]
        fn append_uninit_then_fill_in_place() {
            let mut buf = [0xffu8; 128];
            let mut image = View::new(buf.as_mut_slice());
            image.clear().expect("clear succeeded");
            let mut hdr = header(zbi::Type::CMDLINE);
            hdr.length = 5;
            let mut item = image.append_uninit(hdr).expect("append_uninit");
            {
                let payload = item.payload_bytes_mut().expect("payload_bytes_mut");
                assert_eq!(payload.len(), 5);
                payload.copy_from_slice(b"abcde");
            }
            assert_eq!(item.payload().unwrap(), b"abcde");

            let view = View::new(buf.as_slice());
            let item = view.iter().next().unwrap().expect("item valid");
            assert_eq!(item.payload, b"abcde");
        }

        #[test]
        fn append_insufficient_capacity() {
            let mut buf = [0u8; 40];
            let mut image = View::new(buf.as_mut_slice());
            image.clear().expect("clear succeeded");
            // Container header, item header, and the 8-byte payload.
            assert_eq!(
                image.append(header(zbi::Type::CMDLINE), b"12345678"),
                Err(Error::InsufficientCapacity { required: 2 * HEADER_SIZE + 8, actual: 40 })
            );
            // The container is untouched.
            assert_eq!(image.size_bytes().expect("size valid"), HEADER_SIZE);
        }

        #[test]
        fn extend_insufficient_capacity() {
            let mut buf = [0u8; 40];
            let mut image = View::new(buf.as_mut_slice());
            image.clear().expect("clear succeeded");
            let src = View::new(ONE_ITEM_ZBI.as_slice());
            assert_eq!(
                image.extend(src.iter()),
                Err(CopyError::InsufficientCapacity {
                    required: ONE_ITEM_ZBI.len() as u32,
                    actual: 40
                })
            );
            // The container is untouched.
            assert_eq!(image.size_bytes().expect("size valid"), HEADER_SIZE);
        }

        #[test]
        fn clear_insufficient_capacity() {
            let mut buf = [0u8; 16];
            let mut image = View::new(buf.as_mut_slice());
            assert_eq!(
                image.clear(),
                Err(Error::InsufficientCapacity { required: HEADER_SIZE, actual: 16 })
            );
        }
    }

    mod vec {
        use super::*;

        struct VecContext(Vec<u8>);

        impl StorageContext for VecContext {
            type Storage<'a> = Vec<u8>;

            fn new(bytes: &[u8]) -> Self {
                Self(bytes.to_vec())
            }

            fn storage(&mut self) -> Vec<u8> {
                self.0.clone()
            }

            fn payload_bytes(_storage: &Vec<u8>, payload: &[u8], length: u32) -> Vec<u8> {
                assert_eq!(payload.len(), length as usize);
                payload.to_vec()
            }

            fn contents(storage: &Vec<u8>) -> Vec<u8> {
                storage.clone()
            }
        }

        generate_basic_tests!(VecContext);
        generate_view_mut_tests!(VecContext);

        #[test]
        fn append_grows_storage() {
            let mut image = View::new(Vec::new());
            image.clear().expect("clear succeeded");
            assert_eq!(image.storage().len(), HEADER_SIZE as usize);
            image.append(header(zbi::Type::CMDLINE), b"12345678").expect("append");
            assert_eq!(image.storage().len(), 2 * HEADER_SIZE as usize + 8);
            assert_eq!(image.size_bytes().expect("size valid"), 2 * HEADER_SIZE + 8);
        }

        #[test]
        fn copy_grows_vec() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let mut dest = Vec::new();
            view.copy_raw_item(&item, &mut dest, 5).expect("copy_raw_item succeeded");
            assert_eq!(dest.len(), 16);
            assert_eq!(&dest[5..], b"hello world");
            assert_eq!(&dest[..5], &[0; 5]);
        }

        mod from_slice {
            use super::*;

            generate_raw_copy_tests!(SliceContext, VecContext);
            generate_copy_item_tests!(SliceContext, VecContext);
        }

        mod to_slice {
            use super::*;

            generate_raw_copy_tests!(VecContext, MutSliceContext);
            generate_copy_item_tests!(VecContext, MutSliceContext);
        }
    }

    #[cfg(feature = "vmo")]
    mod vmo {
        use super::*;

        struct VmoContext(zx::Vmo);

        impl StorageContext for VmoContext {
            type Storage<'a> = zx::Vmo;

            fn new(bytes: &[u8]) -> Self {
                let vmo = zx::Vmo::create(bytes.len() as u64).unwrap();
                if !bytes.is_empty() {
                    vmo.write(bytes, 0).unwrap();
                }
                Self(vmo)
            }

            fn storage(&mut self) -> Self::Storage<'_> {
                let size = self.0.get_stream_size().unwrap();
                self.0
                    .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, size)
                    .unwrap()
            }

            fn payload_bytes(storage: &zx::Vmo, payload: u64, length: u32) -> Vec<u8> {
                let mut buf = vec![0u8; length as usize];
                storage.read(&mut buf, payload).unwrap();
                buf
            }

            fn contents(storage: &zx::Vmo) -> Vec<u8> {
                storage.read_to_vec(0, storage.capacity().unwrap().into()).unwrap()
            }
        }

        generate_basic_tests!(VmoContext);
        generate_view_mut_tests!(VmoContext);

        #[test]
        fn copy_grows_resizable_vmo() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let mut dest = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, 0).unwrap();
            assert_eq!(dest.capacity().unwrap(), 0);
            view.copy_raw_item(&item, &mut dest, 5).expect("copy_raw_item succeeded");
            assert_eq!(dest.capacity().unwrap(), 16);
            assert_eq!(dest.read_to_vec::<u8>(5, 11).unwrap(), b"hello world");
        }

        #[test]
        fn copy_into_non_resizable_vmo_fails() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let mut dest = zx::Vmo::create(0).unwrap();
            // The failed growth is reported at the required size.
            assert!(matches!(
                view.copy_raw_item(&item, &mut dest, 0),
                Err(CopyError::Write { offset: 11, error: zx::Status::UNAVAILABLE })
            ));
        }

        mod from_slice {
            use super::*;

            generate_raw_copy_tests!(SliceContext, VmoContext);
        }

        mod to_slice {
            use super::*;

            generate_raw_copy_tests!(VmoContext, MutSliceContext);
        }

        #[test]
        fn capacity_prefers_stream_size() {
            let vmo = zx::Vmo::create(80).unwrap();
            // `zx_vmo_create` sets the stream size to the requested size.
            assert_eq!(vmo.capacity().unwrap(), 80);

            vmo.set_stream_size(40).unwrap();
            assert_eq!(vmo.capacity().unwrap(), 40);

            // A zero stream size falls back to the (page-rounded) VMO size.
            vmo.set_stream_size(0).unwrap();
            assert_eq!(vmo.capacity().unwrap(), zx::system_get_page_size());
        }

        #[test]
        fn truncated_container() {
            let vmo = zx::Vmo::create(ONE_ITEM_ZBI.len() as u64).unwrap();
            vmo.write(ONE_ITEM_ZBI, 0).unwrap();

            // Shrink the stream size below what the container header declares.
            let actual = HEADER_SIZE + 8;
            vmo.set_stream_size(actual.into()).unwrap();

            let view = View::new(vmo);
            let mut it = view.iter();
            assert_eq!(
                it.next(),
                Some(Err(Error::TruncatedContainer {
                    expected: ONE_ITEM_ZBI.len() as u32,
                    actual,
                }))
            );
            assert_eq!(it.next(), None);
        }
    }

    #[cfg(feature = "vmo")]
    mod unowned_vmo {
        use super::*;

        struct UnownedVmoContext(zx::Vmo);

        impl StorageContext for UnownedVmoContext {
            type Storage<'a> = zx::Unowned<'a, zx::Vmo>;

            fn new(bytes: &[u8]) -> Self {
                let vmo = zx::Vmo::create(bytes.len() as u64).unwrap();
                if !bytes.is_empty() {
                    vmo.write(bytes, 0).unwrap();
                }
                Self(vmo)
            }

            fn storage(&mut self) -> Self::Storage<'_> {
                self.0.unowned()
            }

            fn payload_bytes(
                storage: &zx::Unowned<'_, zx::Vmo>,
                payload: u64,
                length: u32,
            ) -> Vec<u8> {
                let mut buf = vec![0u8; length as usize];
                storage.read(&mut buf, payload).unwrap();
                buf
            }

            fn contents(storage: &zx::Unowned<'_, zx::Vmo>) -> Vec<u8> {
                storage.read_to_vec(0, storage.capacity().unwrap().into()).unwrap()
            }
        }

        generate_basic_tests!(UnownedVmoContext);
        generate_view_mut_tests!(UnownedVmoContext);

        #[test]
        fn copy_grows_resizable_vmo() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let vmo = zx::Vmo::create_with_opts(zx::VmoOptions::RESIZABLE, 0).unwrap();
            let mut dest = vmo.unowned();
            view.copy_raw_item(&item, &mut dest, 5).expect("copy_raw_item succeeded");
            assert_eq!(vmo.capacity().unwrap(), 16);
            assert_eq!(vmo.read_to_vec::<u8>(5, 11).unwrap(), b"hello world");
        }

        mod from_slice {
            use super::*;

            generate_raw_copy_tests!(SliceContext, UnownedVmoContext);
        }

        mod to_slice {
            use super::*;

            generate_raw_copy_tests!(UnownedVmoContext, MutSliceContext);
        }
    }

    #[cfg(feature = "vmo")]
    mod map_owned_vmo {
        use super::*;

        struct MapOwnedVmoContext(zx::Vmo);

        impl StorageContext for MapOwnedVmoContext {
            type Storage<'a> = MapOwnedVmo<'static>;

            fn new(bytes: &[u8]) -> Self {
                let vmo = zx::Vmo::create(bytes.len() as u64).unwrap();
                if !bytes.is_empty() {
                    vmo.write(bytes, 0).unwrap();
                }
                Self(vmo)
            }

            fn storage(&mut self) -> Self::Storage<'_> {
                let size = self.0.get_stream_size().unwrap();
                let vmo = self
                    .0
                    .create_child(zx::VmoChildOptions::SNAPSHOT_AT_LEAST_ON_WRITE, 0, size)
                    .unwrap();
                // SAFETY: the child VMO is private to the storage, and the
                // parent `self.0`, whose pages it may share, is never written
                // after `Self::new`. The tests only read the child through
                // other means, and not while a mutable mapping is live.
                unsafe { MapOwnedVmo::new(vmo) }
            }

            fn payload_bytes(storage: &MapOwnedVmo<'_>, payload: u64, length: u32) -> Vec<u8> {
                // SAFETY: read-only use, with no mutable mapping live.
                unsafe { storage.vmo() }.read_to_vec(payload, length.into()).unwrap()
            }

            fn contents(storage: &MapOwnedVmo<'_>) -> Vec<u8> {
                // SAFETY: read-only use, with no mutable mapping live.
                unsafe { storage.vmo() }.read_to_vec(0, storage.capacity().unwrap().into()).unwrap()
            }
        }

        generate_basic_tests!(MapOwnedVmoContext);
        generate_view_mut_tests!(MapOwnedVmoContext);

        #[test]
        fn copy_into_read_only_vmo_fails() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let vmo = zx::Vmo::create(16).unwrap();
            let read_only = vmo.duplicate_handle(zx::Rights::READ | zx::Rights::MAP).unwrap();
            // SAFETY: `vmo` is not otherwise used while `dest` lives.
            let mut dest = unsafe { MapOwnedVmo::new(read_only) };
            assert_eq!(
                view.copy_item(&item, &mut dest, 0, no_scratch),
                Err(CopyError::Write { offset: 0, error: zx::Status::ACCESS_DENIED })
            );
        }

        #[test]
        fn bytes_out_of_range_fails() {
            // `zx_vmar_map` would permit mapping beyond the end of the VMO;
            // `MapVmo` must not.
            let vmo = zx::Vmo::create(16).unwrap();
            let size = vmo.get_size().unwrap() as u32;
            // SAFETY: `vmo` is not otherwise used while `storage` lives.
            let mut storage = unsafe { MapOwnedVmo::new(vmo) };
            assert_eq!(storage.bytes(0, size).map(|b| b.len()), Ok(size as usize));
            assert_eq!(storage.bytes(size - 1, 2).err(), Some(zx::Status::OUT_OF_RANGE));
            assert_eq!(storage.bytes(size, 1).err(), Some(zx::Status::OUT_OF_RANGE));
            assert_eq!(storage.bytes_mut(size - 1, 2).err(), Some(zx::Status::OUT_OF_RANGE));
        }

        #[test]
        fn with_vmar() {
            let view = View::new(ONE_ITEM_ZBI.as_slice());
            let item = view.iter().next().unwrap().unwrap();

            let page_size = zx::system_get_page_size() as usize;
            let (vmar, _addr) = fuchsia_runtime::vmar_root_self()
                .allocate(0, page_size, zx::VmarFlags::CAN_MAP_READ | zx::VmarFlags::CAN_MAP_WRITE)
                .unwrap();

            let vmo = zx::Vmo::create(16).unwrap();
            // SAFETY: `vmo` is only accessed through `dest`. `vmar` is a
            // child of this process's root VMAR, is otherwise unused, and is
            // not destroyed until `dest` is dropped.
            let mut dest = unsafe { MapVmo::with_vmar(vmo, vmar.unowned()) };
            view.copy_item(&item, &mut dest, 5, no_scratch).expect("copy_item succeeded");
            // SAFETY: read-only use, with no mutable mapping live.
            assert_eq!(unsafe { dest.vmo() }.read_to_vec::<u8>(5, 11).unwrap(), b"hello world");
            // All transient mappings were released.
            drop(dest);
            // SAFETY: nothing remains mapped in `vmar` by this test.
            unsafe { vmar.destroy().unwrap() };
        }

        mod from_slice {
            use super::*;

            generate_raw_copy_tests!(SliceContext, MapOwnedVmoContext);
            generate_copy_item_tests!(SliceContext, MapOwnedVmoContext);
        }

        mod to_slice {
            use super::*;

            generate_raw_copy_tests!(MapOwnedVmoContext, MutSliceContext);
            generate_copy_item_tests!(MapOwnedVmoContext, MutSliceContext);
        }
    }

    #[cfg(feature = "vmo")]
    mod map_unowned_vmo {
        use super::*;

        struct MapUnownedVmoContext(zx::Vmo);

        impl StorageContext for MapUnownedVmoContext {
            type Storage<'a> = MapUnownedVmo<'a, 'static>;

            fn new(bytes: &[u8]) -> Self {
                let vmo = zx::Vmo::create(bytes.len() as u64).unwrap();
                if !bytes.is_empty() {
                    vmo.write(bytes, 0).unwrap();
                }
                Self(vmo)
            }

            fn storage(&mut self) -> Self::Storage<'_> {
                // SAFETY: the VMO is private to the context; the tests only
                // read it through other means, and not while a mutable
                // mapping is live.
                unsafe { MapUnownedVmo::new(&self.0) }
            }

            fn payload_bytes(
                storage: &MapUnownedVmo<'_, '_>,
                payload: u64,
                length: u32,
            ) -> Vec<u8> {
                // SAFETY: read-only use, with no mutable mapping live.
                unsafe { storage.vmo() }.read_to_vec(payload, length.into()).unwrap()
            }

            fn contents(storage: &MapUnownedVmo<'_, '_>) -> Vec<u8> {
                // SAFETY: read-only use, with no mutable mapping live.
                unsafe { storage.vmo() }.read_to_vec(0, storage.capacity().unwrap().into()).unwrap()
            }
        }

        generate_basic_tests!(MapUnownedVmoContext);
        generate_view_mut_tests!(MapUnownedVmoContext);

        mod from_slice {
            use super::*;

            generate_raw_copy_tests!(SliceContext, MapUnownedVmoContext);
            generate_copy_item_tests!(SliceContext, MapUnownedVmoContext);
        }

        mod to_slice {
            use super::*;

            generate_raw_copy_tests!(MapUnownedVmoContext, MutSliceContext);
            generate_copy_item_tests!(MapUnownedVmoContext, MutSliceContext);
        }
    }
}
