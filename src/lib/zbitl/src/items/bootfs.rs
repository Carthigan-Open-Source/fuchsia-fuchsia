// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! BOOTFS: the format of `STORAGE_BOOTFS` item payloads (after
//! decompression), per <lib/zbi-format/internal/bootfs.h>.
//!
//! A BOOTFS payload begins with a [`BootfsHeader`] followed by the directory,
//! a sequence of [`BootfsDirent`]s sorted ascendingly by name, each giving the
//! offset and size of one file's contents; file contents are aligned to
//! [`BOOTFS_PAGE_SIZE`] from the start of the payload. Directory names are not
//! represented explicitly: a file's name is its full path, so directories are
//! derived from name prefixes.

use core::ffi::{CStr, FromBytesWithNulError};
use core::{error, fmt, iter, str};

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use crate::{Storage, StorageBytes};

/// The alignment of file contents within a BOOTFS payload.
pub const BOOTFS_PAGE_SIZE: u32 = 4096;

/// The maximum length of a file name, including its NUL terminator.
pub const BOOTFS_MAX_NAME_LEN: u32 = 256;

/// LSW of sha256("bootfs").
pub const BOOTFS_MAGIC: u32 = 0xa56d_3ff9;

/// The header at the start of a BOOTFS payload.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct BootfsHeader {
    /// Must be [`BOOTFS_MAGIC`].
    pub magic: u32,
    /// Size in bytes of all the directory entries, not including this header.
    pub dirsize: u32,
    /// Reserved for future use; set to 0.
    pub reserved0: u32,
    pub reserved1: u32,
}

const HEADER_SIZE: u32 = size_of::<BootfsHeader>() as u32;

/// The fixed-size prefix of a directory entry, followed by `name_len` bytes of
/// name and padding to a multiple of 4 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct BootfsDirent {
    /// Length of the name that follows, including its NUL terminator but not
    /// any alignment padding before the next entry.
    pub name_len: u32,
    /// Exact length of the file contents in bytes.
    pub data_len: u32,
    /// Offset of the file contents from the beginning of the payload; a
    /// multiple of `BOOTFS_PAGE_SIZE`.
    pub data_off: u32,
}

const DIRENT_SIZE: u32 = size_of::<BootfsDirent>() as u32;

impl BootfsDirent {
    /// Returns the total size of a directory entry with a name of `name_len`
    /// bytes, padding included.
    const fn entry_size(name_len: u32) -> u32 {
        (DIRENT_SIZE + name_len).next_multiple_of(4)
    }
}

/// Errors encountered while validating or iterating a BOOTFS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootfsError<StorageError> {
    /// Underlying storage failure.
    Storage { offset: u32, error: StorageError },

    /// Storage is too small to contain the BOOTFS header.
    TruncatedHeader,

    /// Header magic number was invalid.
    InvalidMagic { magic: u32 },

    /// Storage is too small to contain the directory.
    TruncatedDirectory { dirsize: u32, capacity: u32 },

    /// A directory entry at `offset` extends beyond the directory.
    TruncatedDirent { offset: u32 },

    /// The entry at `offset` has an empty name.
    EmptyName { offset: u32 },

    /// The entry at `offset` has a name longer than `BOOTFS_MAX_NAME_LEN`.
    NameTooLong { offset: u32, name_len: u32 },

    /// The entry at `offset` has a name beginning with `/`.
    AbsoluteName { offset: u32 },

    /// The entry at `offset` has a name without a NUL terminator.
    UnterminatedName { offset: u32 },

    /// The entry at `offset` has a name with a NUL byte before its end.
    EmbeddedNulName { offset: u32 },

    /// The entry at `offset` has a name that is not valid UTF-8.
    InvalidUtf8Name { offset: u32 },

    /// The entry at `offset` has a name with an empty path component (a
    /// trailing `/` or `//`).
    EmptyNameComponent { offset: u32 },

    /// The entry at `offset` has file contents not aligned to
    /// `BOOTFS_PAGE_SIZE`.
    MisalignedFile { offset: u32, data_off: u32 },

    /// The entry at `offset` has file contents extending beyond the storage.
    TruncatedFile { offset: u32, data_off: u32, data_len: u32, capacity: u32 },

    /// A path given as a directory names a file (the entry at `offset`).
    NotADirectory { offset: u32 },
}

impl<StorageError> fmt::Display for BootfsError<StorageError> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage { offset, .. } => write!(f, "storage error at offset {offset}"),
            Self::TruncatedHeader => write!(f, "storage is smaller than the BOOTFS header"),
            Self::InvalidMagic { magic } => {
                write!(f, "BOOTFS magic was {magic:#x}, expected {BOOTFS_MAGIC:#x}")
            }
            Self::TruncatedDirectory { dirsize, capacity } => {
                write!(f, "directory of {dirsize} bytes exceeds storage capacity of {capacity}")
            }
            Self::TruncatedDirent { offset } => {
                write!(f, "directory entry at offset {offset} exceeds the directory")
            }
            Self::EmptyName { offset } => {
                write!(f, "directory entry at offset {offset} has an empty name")
            }
            Self::NameTooLong { offset, name_len } => {
                write!(
                    f,
                    "directory entry at offset {offset} has a name of {name_len} bytes, \
                     exceeding the maximum of {BOOTFS_MAX_NAME_LEN}"
                )
            }
            Self::AbsoluteName { offset } => {
                write!(f, "directory entry at offset {offset} has a name beginning with '/'")
            }
            Self::UnterminatedName { offset } => {
                write!(f, "directory entry at offset {offset} has a name without NUL terminator")
            }
            Self::EmbeddedNulName { offset } => {
                write!(f, "directory entry at offset {offset} has a name with an embedded NUL")
            }
            Self::InvalidUtf8Name { offset } => {
                write!(f, "directory entry at offset {offset} has a name that is not UTF-8")
            }
            Self::EmptyNameComponent { offset } => {
                write!(
                    f,
                    "directory entry at offset {offset} has a name with an empty path component"
                )
            }
            Self::MisalignedFile { offset, data_off } => {
                write!(
                    f,
                    "directory entry at offset {offset} has contents at {data_off}, \
                     not aligned to {BOOTFS_PAGE_SIZE}"
                )
            }
            Self::TruncatedFile { offset, data_off, data_len, capacity } => {
                write!(
                    f,
                    "directory entry at offset {offset} has {data_len} bytes of contents at \
                     {data_off}, exceeding storage capacity of {capacity}"
                )
            }
            Self::NotADirectory { offset } => {
                write!(f, "directory entry at offset {offset} is a file, not a directory")
            }
        }
    }
}

impl<StorageError: error::Error + 'static> error::Error for BootfsError<StorageError> {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            Self::Storage { error, .. } => Some(error),
            _ => None,
        }
    }
}

/// A BOOTFS held in storage. Its directories are given by [`Bootfs::root`]
/// and [`BootfsDir::subdir`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bootfs<S> {
    storage: S,
    dirsize: u32,
    capacity: u32,
}

impl<S: StorageBytes> Bootfs<S> {
    /// Validates the BOOTFS header.
    pub fn new(storage: S) -> Result<Self, BootfsError<S::Error>> {
        let capacity =
            storage.capacity().map_err(|error| BootfsError::Storage { offset: 0, error })?;
        if capacity < HEADER_SIZE {
            return Err(BootfsError::TruncatedHeader);
        }

        let mut bytes = [0u8; HEADER_SIZE as usize];
        storage
            .read_exact(0, &mut bytes)
            .map_err(|error| BootfsError::Storage { offset: 0, error })?;
        let header: BootfsHeader = zerocopy::transmute!(bytes);
        if header.magic != BOOTFS_MAGIC {
            return Err(BootfsError::InvalidMagic { magic: header.magic });
        }
        if header.dirsize > capacity - HEADER_SIZE {
            return Err(BootfsError::TruncatedDirectory { dirsize: header.dirsize, capacity });
        }
        Ok(Self { storage, dirsize: header.dirsize, capacity })
    }

    /// Returns a reference to the underlying storage.
    pub const fn storage(&self) -> &S {
        &self.storage
    }

    /// Consumes the BOOTFS, returning the underlying storage.
    pub fn into_storage(self) -> S {
        self.storage
    }

    /// Returns the root directory.
    pub fn root(&self) -> Result<BootfsDir<'_, S>, BootfsError<S::Error>> {
        BootfsDir::new(self, HEADER_SIZE, 0)
    }
}

/// An ephemeral representation of a "file" within a BOOTFS yielded during
/// iteration, borrowing from the directory for `'dir`.
pub struct BootfsFile<'dir, S: Storage + 'dir> {
    /// The name of the file, relative to the directory it was found through.
    pub name: &'dir str,
    /// The file contents, as exposed by the storage.
    pub data: S::Payload<'dir>,
    /// The offset of the contents within the storage.
    pub offset: u32,
    /// The size of the contents in bytes.
    pub size: u32,
}

// Manual impls rather than derives: a derive would bound `S` itself (e.g.,
// `S: Clone`) rather than the `S::Payload<'dir>` field.

impl<'dir, S: Storage> Clone for BootfsFile<'dir, S>
where
    S::Payload<'dir>: Clone,
{
    fn clone(&self) -> Self {
        Self { name: self.name, data: self.data.clone(), offset: self.offset, size: self.size }
    }
}

impl<'dir, S: Storage> Copy for BootfsFile<'dir, S> where S::Payload<'dir>: Copy {}

impl<'dir, S: Storage> fmt::Debug for BootfsFile<'dir, S>
where
    S::Payload<'dir>: fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootfsFile")
            .field("name", &self.name)
            .field("data", &self.data)
            .field("offset", &self.offset)
            .field("size", &self.size)
            .finish()
    }
}

impl<'dir, S: Storage> PartialEq for BootfsFile<'dir, S>
where
    S::Payload<'dir>: PartialEq,
{
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.data == other.data
            && self.offset == other.offset
            && self.size == other.size
    }
}

impl<'dir, S: Storage> Eq for BootfsFile<'dir, S> where S::Payload<'dir>: Eq {}

/// A directory within a BOOTFS, iterable over the files within it (including
/// those in subdirectories, given by relative names containing `/`).
///
/// The directory entries are held in memory for the lifetime of this object.
/// Iteration is fallible: items yielded by the iterator have type
/// `Result<BootfsFile<'_, S>, BootfsError<S::Error>>`.
pub struct BootfsDir<'bootfs, S: StorageBytes> {
    bootfs: &'bootfs Bootfs<S>,
    dirents: S::Bytes<'bootfs>,
    /// The offset within the storage of the directory's first entry.
    start: u32,
    /// The length of the directory's name prefix (empty for the root, or
    /// ending in `/`), which is that of the first entry's name.
    prefix_len: usize,
}

impl<S: StorageBytes> fmt::Debug for BootfsDir<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootfsDir")
            .field("directory", &self.directory())
            .field("start", &self.start)
            .finish_non_exhaustive()
    }
}

impl<'bootfs, S: StorageBytes> BootfsDir<'bootfs, S> {
    /// Creates the directory whose first entry is at `start` and whose name
    /// prefix is the first `prefix_len` bytes of that entry's name (empty for
    /// the root). The prefix is validated here, once, for the benefit of
    /// `prefix()`.
    fn new(
        bootfs: &'bootfs Bootfs<S>,
        start: u32,
        prefix_len: usize,
    ) -> Result<Self, BootfsError<S::Error>> {
        let dirents = bootfs
            .storage
            .bytes(HEADER_SIZE, bootfs.dirsize)
            .map_err(|error| BootfsError::Storage { offset: HEADER_SIZE, error })?;
        if prefix_len > 0 {
            let name_start = (start - HEADER_SIZE + DIRENT_SIZE) as usize;
            let Some(bytes) = dirents.get(name_start..).and_then(|rest| rest.get(..prefix_len))
            else {
                return Err(BootfsError::TruncatedDirent { offset: start });
            };
            if !str::from_utf8(bytes).is_ok_and(|prefix| prefix.ends_with('/')) {
                return Err(BootfsError::InvalidUtf8Name { offset: start });
            }
        }
        Ok(Self { bootfs, dirents, start, prefix_len })
    }

    /// Returns the directory's name prefix: empty for the root, or ending in
    /// `/`.
    fn prefix(&self) -> &str {
        if self.prefix_len == 0 {
            return "";
        }
        let name_start = (self.start - HEADER_SIZE + DIRENT_SIZE) as usize;
        let bytes = &self.dirents[name_start..][..self.prefix_len];
        // Validated by `new()`, but re-checked rather than trusted: `Deref`
        // on `S::Bytes` is a safe trait and need not return the same bytes
        // twice. The prefix is at most `BOOTFS_MAX_NAME_LEN` bytes and this is
        // a cold path.
        str::from_utf8(bytes).expect("validated as UTF-8 by BootfsDir::new")
    }

    /// Returns the directory's path, without trailing `/`; empty for the
    /// root.
    pub fn directory(&self) -> &str {
        let prefix = self.prefix();
        prefix.strip_suffix('/').unwrap_or(prefix)
    }

    /// Returns an iterator over the files in the directory.
    pub fn iter(&self) -> BootfsIter<'_, S> {
        BootfsIter {
            bootfs: self.bootfs,
            dirents: &self.dirents,
            prefix: self.prefix(),
            offset: self.start,
        }
    }

    /// Returns the subdirectory `name` (relative to this directory, possibly
    /// with multiple components and an optional trailing `/`), or `None` if
    /// there is no such directory. An empty `name` yields this directory
    /// again.
    ///
    /// # Panics
    ///
    /// Panics if a nonempty `name` begins with `/` or, once an optional
    /// trailing `/` is removed, is empty or ends with `/`.
    pub fn subdir(&self, name: &str) -> Result<Option<Self>, BootfsError<S::Error>> {
        if name.is_empty() {
            return Self::new(self.bootfs, self.start, self.prefix_len).map(Some);
        }
        let name = name.strip_suffix('/').unwrap_or(name);
        assert_part(name);
        let mut it = self.iter();
        while let Some(entry) = it.next_entry() {
            let entry = entry?;
            if entry.file.name == name {
                return Err(BootfsError::NotADirectory { offset: entry.offset });
            }
            if let Some(rest) = entry.file.name.strip_prefix(name)
                && rest.starts_with('/')
            {
                let prefix_len = self.prefix_len + name.len() + 1;
                return Self::new(self.bootfs, entry.offset, prefix_len).map(Some);
            }
        }
        Ok(None)
    }

    /// Looks up a file by name (relative to this directory).
    ///
    /// # Panics
    ///
    /// Panics if `name` is empty or begins or ends with `/`.
    pub fn find(&self, name: &str) -> Result<Option<BootfsFile<'_, S>>, BootfsError<S::Error>> {
        self.find_parts(&[name])
    }

    /// Looks up a file by a decomposition of its name (relative to this
    /// directory): the parts are joined with `/` to form the name. Parts may
    /// themselves contain `/`.
    ///
    /// # Panics
    ///
    /// Panics if any part is empty or begins or ends with `/`.
    pub fn find_parts(
        &self,
        parts: &[&str],
    ) -> Result<Option<BootfsFile<'_, S>>, BootfsError<S::Error>> {
        parts.iter().copied().for_each(assert_part);
        for file in self.iter() {
            let file = file?;
            if has_path_parts(file.name, parts) {
                return Ok(Some(file));
            }
        }
        Ok(None)
    }
}

impl<'dir, S: StorageBytes> IntoIterator for &'dir BootfsDir<'_, S> {
    type Item = Result<BootfsFile<'dir, S>, BootfsError<S::Error>>;
    type IntoIter = BootfsIter<'dir, S>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Returns whether `path` is the `/`-joining of `parts` (each already
/// validated by `assert_part`).
fn has_path_parts(mut path: &str, parts: &[&str]) -> bool {
    let Some((last, init)) = parts.split_last() else {
        return path.is_empty();
    };
    for part in init {
        match path.strip_prefix(part).and_then(|rest| rest.strip_prefix('/')) {
            Some(rest) => path = rest,
            None => return false,
        }
    }
    path == *last
}

fn assert_part(part: &str) {
    assert!(!part.is_empty(), "path part may not be empty");
    assert!(!part.starts_with('/'), "path part {part:?} may not begin with '/'");
    assert!(!part.ends_with('/'), "path part {part:?} may not end with '/'");
}

/// A directory entry as decoded during iteration.
struct Entry<'dir, S: Storage> {
    /// The offset of the entry within the storage.
    offset: u32,
    /// The offset of the next entry within the storage.
    next: u32,
    /// The file, named relative to the directory being iterated.
    file: BootfsFile<'dir, S>,
}

/// A fallible iterator over the files in a BOOTFS directory, borrowing the
/// directory for `'dir`.
#[must_use]
pub struct BootfsIter<'dir, S: StorageBytes> {
    bootfs: &'dir Bootfs<S>,
    dirents: &'dir [u8],
    prefix: &'dir str,
    /// The offset within the storage of the next entry, or the directory's
    /// end once iteration has finished (whether by exhaustion or error).
    offset: u32,
}

impl<S: StorageBytes> fmt::Debug for BootfsIter<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BootfsIter")
            .field("directory", &self.prefix)
            .field("offset", &self.offset)
            .finish_non_exhaustive()
    }
}

// Manual impl rather than a derive: a derive would bound `S: Clone`, though
// only a reference to it is held. Not `Copy`, as is conventional for
// iterators.
impl<S: StorageBytes> Clone for BootfsIter<'_, S> {
    fn clone(&self) -> Self {
        Self {
            bootfs: self.bootfs,
            dirents: self.dirents,
            prefix: self.prefix,
            offset: self.offset,
        }
    }
}

impl<'dir, S: StorageBytes> BootfsIter<'dir, S> {
    /// The offset within the storage just past the directory.
    const fn dir_end(&self) -> u32 {
        HEADER_SIZE + self.dirents.len() as u32
    }

    fn next_entry(&mut self) -> Option<Result<Entry<'dir, S>, BootfsError<S::Error>>> {
        let dir_end = self.dir_end();
        if self.offset == dir_end {
            return None;
        }
        let result = self.decode(self.offset, dir_end);
        match &result {
            Some(Ok(entry)) => self.offset = entry.next,
            Some(Err(_)) | None => self.offset = dir_end,
        }
        result
    }

    /// Decodes the entry at `offset`, returning `None` if it lies outside the
    /// directory being iterated.
    fn decode(
        &self,
        offset: u32,
        dir_end: u32,
    ) -> Option<Result<Entry<'dir, S>, BootfsError<S::Error>>> {
        let truncated = || Some(Err(BootfsError::TruncatedDirent { offset }));

        if dir_end - offset < DIRENT_SIZE {
            return truncated();
        }
        let bytes = &self.dirents[(offset - HEADER_SIZE) as usize..];
        // The entry need not be aligned in memory, so it is read by value.
        let Ok((dirent, name_bytes)) = BootfsDirent::read_from_prefix(bytes) else {
            return truncated();
        };
        if dirent.name_len == 0 {
            return Some(Err(BootfsError::EmptyName { offset }));
        }
        // Checked before computing the entry size, which this bounds.
        if dirent.name_len > BOOTFS_MAX_NAME_LEN {
            return Some(Err(BootfsError::NameTooLong { offset, name_len: dirent.name_len }));
        }
        let entry_size = BootfsDirent::entry_size(dirent.name_len);
        if entry_size > dir_end - offset {
            return truncated();
        }

        let name_bytes = &name_bytes[..dirent.name_len as usize];
        let full_name = match CStr::from_bytes_with_nul(name_bytes) {
            Ok(name) => name,
            Err(FromBytesWithNulError::NotNulTerminated) => {
                return Some(Err(BootfsError::UnterminatedName { offset }));
            }
            Err(FromBytesWithNulError::InteriorNul { .. }) => {
                return Some(Err(BootfsError::EmbeddedNulName { offset }));
            }
        };
        let Ok(full_name) = full_name.to_str() else {
            return Some(Err(BootfsError::InvalidUtf8Name { offset }));
        };
        // A name of just the NUL terminator is empty too.
        if full_name.is_empty() {
            return Some(Err(BootfsError::EmptyName { offset }));
        }
        if full_name.starts_with('/') {
            return Some(Err(BootfsError::AbsoluteName { offset }));
        }
        // A name is a `/`-separated path of nonempty components; BOOTFS has
        // no directory entries, so a trailing `/` is as invalid as `//`.
        if full_name.split('/').any(str::is_empty) {
            return Some(Err(BootfsError::EmptyNameComponent { offset }));
        }

        // Entries are sorted by name, so the first outside the directory
        // marks its end.
        let name = full_name.strip_prefix(self.prefix)?;

        let capacity = self.bootfs.capacity;
        if dirent.data_off % BOOTFS_PAGE_SIZE != 0 {
            return Some(Err(BootfsError::MisalignedFile { offset, data_off: dirent.data_off }));
        }
        let aligned_len = dirent.data_len.checked_next_multiple_of(BOOTFS_PAGE_SIZE);
        if dirent.data_off > capacity
            || aligned_len.is_none_or(|len| len > capacity - dirent.data_off)
        {
            return Some(Err(BootfsError::TruncatedFile {
                offset,
                data_off: dirent.data_off,
                data_len: dirent.data_len,
                capacity,
            }));
        }

        let data = match self.bootfs.storage.payload(dirent.data_off, dirent.data_len) {
            Ok(data) => data,
            Err(error) => {
                return Some(Err(BootfsError::Storage { offset: dirent.data_off, error }));
            }
        };
        Some(Ok(Entry {
            offset,
            next: offset + entry_size,
            file: BootfsFile { name, data, offset: dirent.data_off, size: dirent.data_len },
        }))
    }
}

impl<'dir, S: StorageBytes> Iterator for BootfsIter<'dir, S> {
    type Item = Result<BootfsFile<'dir, S>, BootfsError<S::Error>>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_entry().map(|entry| entry.map(|entry| entry.file))
    }
}

impl<S: StorageBytes> iter::FusedIterator for BootfsIter<'_, S> {}

#[cfg(test)]
mod tests {
    use std::vec::Vec;

    use super::*;
    use crate::{HeapScratch, View};

    const BOOTFS_ZBI: &[u8] = include_bytes!("../../tests/data/bootfs.zbi");

    const A_TXT: &[u8] = include_bytes!("../../tests/data/files/A.txt");
    const B_TXT: &[u8] = include_bytes!("../../tests/data/files/B.txt");
    const C_TXT: &[u8] = include_bytes!("../../tests/data/files/C.txt");

    /// The decompressed BOOTFS payload within `BOOTFS_ZBI`.
    fn bootfs_payload() -> Vec<u8> {
        let view = View::new(BOOTFS_ZBI);
        let item = view.iter().next().unwrap().expect("item valid");
        assert_eq!(item.header.r#type, zbi::Type::STORAGE_BOOTFS);
        let mut payload = Vec::new();
        view.copy_item(&item, &mut payload, 0, HeapScratch::new).expect("decompressed");
        payload
    }

    /// Builds a BOOTFS payload from `(name, contents)` pairs, which must be
    /// sorted by name. Names are written verbatim (NUL terminator included),
    /// so malformed names can be constructed.
    fn build_bootfs(files: &[(&[u8], &[u8])]) -> Vec<u8> {
        let dirsize: u32 =
            files.iter().map(|(name, _)| BootfsDirent::entry_size(name.len() as u32)).sum();
        let mut data_off = (HEADER_SIZE + dirsize).next_multiple_of(BOOTFS_PAGE_SIZE);

        let mut bytes = Vec::new();
        let header = BootfsHeader { magic: BOOTFS_MAGIC, dirsize, reserved0: 0, reserved1: 0 };
        bytes.extend_from_slice(header.as_bytes());
        for (name, contents) in files {
            let dirent = BootfsDirent {
                name_len: name.len() as u32,
                data_len: contents.len() as u32,
                data_off,
            };
            bytes.extend_from_slice(dirent.as_bytes());
            bytes.extend_from_slice(name);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
            data_off += (contents.len() as u32).next_multiple_of(BOOTFS_PAGE_SIZE);
        }
        for (_, contents) in files {
            bytes.resize(bytes.len().next_multiple_of(BOOTFS_PAGE_SIZE as usize), 0);
            bytes.extend_from_slice(contents);
        }
        bytes.resize(bytes.len().next_multiple_of(BOOTFS_PAGE_SIZE as usize), 0);
        bytes
    }

    fn collect_files<'dir, S: StorageBytes>(dir: &'dir BootfsDir<'_, S>) -> Vec<BootfsFile<'dir, S>>
    where
        S::Error: fmt::Debug,
    {
        dir.iter().collect::<Result<_, _>>().expect("iteration succeeded")
    }

    /// The error from iterating a single-entry BOOTFS with the given name
    /// bytes.
    fn name_error(name: &[u8]) -> BootfsError<!> {
        let bootfs = Bootfs::new(build_bootfs(&[(name, b"x")])).unwrap();
        let root = bootfs.root().unwrap();
        root.iter().next().unwrap().unwrap_err()
    }

    #[test]
    fn iteration() {
        let bootfs = Bootfs::new(bootfs_payload()).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");
        assert_eq!(root.directory(), "");

        let files = collect_files(&root);
        let expected: [(&str, &[u8], u32); 3] = [
            ("A.txt", A_TXT, 4096),
            ("nested/B.txt", B_TXT, 8192),
            ("nested/again/C.txt", C_TXT, 12288),
        ];
        assert_eq!(files.len(), expected.len());
        for (file, (name, contents, offset)) in files.iter().zip(expected) {
            assert_eq!(file.name, name);
            assert_eq!(file.data, contents);
            assert_eq!(file.offset, offset);
            assert_eq!(file.size, contents.len() as u32);
        }
    }

    #[test]
    fn find() {
        let bootfs = Bootfs::new(bootfs_payload()).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");

        let b = root.find("nested/B.txt").unwrap().expect("found");
        assert_eq!(b.data, B_TXT);
        assert_eq!(root.find_parts(&["nested", "B.txt"]).unwrap(), Some(b));

        let c = root.find("nested/again/C.txt").unwrap().expect("found");
        assert_eq!(c.data, C_TXT);
        assert_eq!(root.find_parts(&["nested/again", "C.txt"]).unwrap(), Some(c));
        assert_eq!(root.find_parts(&["nested", "again/C.txt"]).unwrap(), Some(c));
        assert_eq!(root.find_parts(&["nested", "again", "C.txt"]).unwrap(), Some(c));

        assert_eq!(root.find("nested").unwrap(), None);
        assert_eq!(root.find("D.txt").unwrap(), None);
        assert_eq!(root.find_parts(&["nested", "C.txt"]).unwrap(), None);
    }

    #[test]
    fn subdirectories() {
        let bootfs = Bootfs::new(bootfs_payload()).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");

        assert_eq!(root.subdir("").unwrap().map(|d| d.directory().len()), Some(0));
        assert!(root.subdir("nonexistent/directory").unwrap().is_none());
        assert!(matches!(root.subdir("A.txt"), Err(BootfsError::NotADirectory { .. })));
        assert!(matches!(root.subdir("nested/B.txt"), Err(BootfsError::NotADirectory { .. })));

        let nested = root.subdir("nested").unwrap().expect("found");
        assert_eq!(nested.directory(), "nested");
        let files = collect_files(&nested);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "B.txt");
        assert_eq!(files[0].data, B_TXT);
        assert_eq!(files[1].name, "again/C.txt");
        assert_eq!(files[1].data, C_TXT);
        assert_eq!(nested.find_parts(&["again", "C.txt"]).unwrap(), Some(files[1]));

        // With a trailing slash, and nested within the subdirectory view.
        let again = nested.subdir("again/").unwrap().expect("found");
        assert_eq!(again.directory(), "nested/again");
        let files = collect_files(&again);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "C.txt");
        assert_eq!(files[0].data, C_TXT);

        let again = root.subdir("nested/again").unwrap().expect("found");
        assert_eq!(again.directory(), "nested/again");
        assert!(matches!(nested.subdir("again/C.txt"), Err(BootfsError::NotADirectory { .. })));

        // An empty name yields the directory itself, not the root.
        assert_eq!(nested.subdir("").unwrap().map(|d| d.directory().len()), Some("nested".len()));
    }

    #[test]
    #[should_panic(expected = "path part may not be empty")]
    fn subdir_root_path_panics() {
        let bootfs = Bootfs::new(bootfs_payload()).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");
        let nested = root.subdir("nested").unwrap().expect("found");
        // `/` is not a relative name; it must not alias the current directory.
        let _ = nested.subdir("/");
    }

    #[test]
    #[should_panic(expected = "path part may not be empty")]
    fn find_parts_asserts_eagerly() {
        // An empty directory never reaches the per-entry check; the contract
        // must hold regardless.
        let bootfs = Bootfs::new(build_bootfs(&[])).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");
        let _ = root.find_parts(&["nonexistent", ""]);
    }

    #[test]
    fn invalid_header() {
        assert_eq!(Bootfs::new(&[0u8; 8][..]).err(), Some(BootfsError::TruncatedHeader));

        let mut bytes = bootfs_payload();
        bytes[0..4].copy_from_slice(&0xdead_beefu32.to_le_bytes());
        assert_eq!(
            Bootfs::new(bytes).err(),
            Some(BootfsError::InvalidMagic { magic: 0xdead_beef })
        );

        let mut bytes = bootfs_payload();
        let dirsize = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        bytes.truncate(HEADER_SIZE as usize + dirsize as usize - 1);
        let capacity = bytes.len() as u32;
        assert_eq!(
            Bootfs::new(bytes).err(),
            Some(BootfsError::TruncatedDirectory { dirsize, capacity })
        );
    }

    #[test]
    fn invalid_dirents() {
        // Corrupt the first entry's `name_len` so that it overruns the
        // directory (while remaining within `BOOTFS_MAX_NAME_LEN`).
        let mut bytes = bootfs_payload();
        let first = HEADER_SIZE as usize;
        let dirsize = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert!(dirsize < BOOTFS_MAX_NAME_LEN);
        bytes[first..first + 4].copy_from_slice(&BOOTFS_MAX_NAME_LEN.to_le_bytes());
        let bootfs = Bootfs::new(bytes).expect("header still valid");
        let root = bootfs.root().expect("root");
        let mut it = root.iter();
        assert_eq!(
            it.next().map(|r| r.err()),
            Some(Some(BootfsError::TruncatedDirent { offset: HEADER_SIZE }))
        );
        assert!(it.next().is_none());

        // Misalign the first entry's contents.
        let mut bytes = bootfs_payload();
        bytes[first + 8..first + 12].copy_from_slice(&4097u32.to_le_bytes());
        let bootfs = Bootfs::new(bytes).expect("header still valid");
        let root = bootfs.root().expect("root");
        assert_eq!(
            root.iter().next().map(|r| r.err()),
            Some(Some(BootfsError::MisalignedFile { offset: HEADER_SIZE, data_off: 4097 }))
        );

        // Point the first entry's contents past the end of storage.
        let mut bytes = bootfs_payload();
        bytes[first + 8..first + 12].copy_from_slice(&(1u32 << 20).to_le_bytes());
        let bootfs = Bootfs::new(bytes).expect("header still valid");
        let root = bootfs.root().expect("root");
        assert!(matches!(
            root.iter().next(),
            Some(Err(BootfsError::TruncatedFile { offset, data_off, .. }))
                if offset == HEADER_SIZE && data_off == 1 << 20
        ));
    }

    #[test]
    fn invalid_names() {
        assert_eq!(name_error(b""), BootfsError::EmptyName { offset: HEADER_SIZE });
        assert_eq!(
            name_error(&[b'a'; BOOTFS_MAX_NAME_LEN as usize + 1]),
            BootfsError::NameTooLong { offset: HEADER_SIZE, name_len: BOOTFS_MAX_NAME_LEN + 1 }
        );
        assert_eq!(name_error(b"/abs\0"), BootfsError::AbsoluteName { offset: HEADER_SIZE });
        assert_eq!(name_error(b"noterm"), BootfsError::UnterminatedName { offset: HEADER_SIZE });
        assert_eq!(name_error(b"bad\xff\0"), BootfsError::InvalidUtf8Name { offset: HEADER_SIZE });
        // Only a NUL terminator.
        assert_eq!(name_error(b"\0"), BootfsError::EmptyName { offset: HEADER_SIZE });
        // Interior NULs (e.g., `name_len` erroneously including padding).
        assert_eq!(
            name_error(b"a.txt\0\0\0"),
            BootfsError::EmbeddedNulName { offset: HEADER_SIZE }
        );
        assert_eq!(name_error(b"foo\0bar\0"), BootfsError::EmbeddedNulName { offset: HEADER_SIZE });
        // Empty path components.
        assert_eq!(
            name_error(b"nested/\0"),
            BootfsError::EmptyNameComponent { offset: HEADER_SIZE }
        );
        assert_eq!(
            name_error(b"nested//B.txt\0"),
            BootfsError::EmptyNameComponent { offset: HEADER_SIZE }
        );

        // A directory too short for even the fixed prefix of an entry.
        let mut bytes = build_bootfs(&[(b"a\0", b"x")]);
        bytes[4..8].copy_from_slice(&4u32.to_le_bytes());
        let bootfs = Bootfs::new(bytes).expect("valid header");
        let root = bootfs.root().expect("root");
        assert_eq!(
            root.iter().next().map(|r| r.err()),
            Some(Some(BootfsError::TruncatedDirent { offset: HEADER_SIZE }))
        );
    }

    #[test]
    fn directory_ends_before_later_entries() {
        // `dir/` is followed by entries that sort after it; iteration of the
        // subdirectory must stop at the first of them rather than at the end
        // of the directory block.
        let bytes = build_bootfs(&[
            (b"a.txt\0", b"A"),
            (b"dir/x.txt\0", b"X"),
            (b"dir/y.txt\0", b"Y"),
            (b"dirz.txt\0", b"Z"),
            (b"z.txt\0", b"ZZ"),
        ]);
        let bootfs = Bootfs::new(bytes).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");
        assert_eq!(collect_files(&root).len(), 5);

        let dir = root.subdir("dir").unwrap().expect("found");
        assert_eq!(dir.directory(), "dir");
        let files = collect_files(&dir);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "x.txt");
        assert_eq!(files[0].data, b"X");
        assert_eq!(files[1].name, "y.txt");
        assert_eq!(files[1].data, b"Y");
        assert_eq!(dir.find("z.txt").unwrap(), None);
        assert_eq!(dir.find("y.txt").unwrap().map(|f| f.data), Some(&b"Y"[..]));

        // `dirz.txt` is a file, not the `dirz` directory, and `dir` does not
        // match it as a prefix.
        assert!(root.subdir("dirz").unwrap().is_none());
        assert!(matches!(root.subdir("dirz.txt"), Err(BootfsError::NotADirectory { .. })));
    }

    #[test]
    fn into_iterator_and_clone() {
        let bootfs = Bootfs::new(bootfs_payload()).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");

        let mut names = Vec::new();
        for file in &root {
            names.push(file.expect("file valid").name);
        }
        assert_eq!(names, ["A.txt", "nested/B.txt", "nested/again/C.txt"]);

        let mut it = root.iter();
        it.next().unwrap().expect("first");
        let rest = it.clone().map(|f| f.unwrap().name).collect::<Vec<_>>();
        assert_eq!(rest, ["nested/B.txt", "nested/again/C.txt"]);
        assert_eq!(it.count(), 2);
    }

    #[cfg(feature = "vmo")]
    #[test]
    fn mapped_vmo_storage() {
        let payload = bootfs_payload();
        let vmo = zx::Vmo::create(payload.len() as u64).unwrap();
        vmo.write(&payload, 0).unwrap();

        // SAFETY: `vmo` is an ordinary, fully written VMO whose only handle
        // is moved into the storage. While `bootfs` lives it is only read
        // (via `vmo()` below): never modified or shrunk, and never accessed
        // while a mutable mapping is live.
        let storage = unsafe { crate::MapOwnedVmo::new(vmo) };
        let bootfs = Bootfs::new(storage).expect("valid BOOTFS");
        let root = bootfs.root().expect("root");
        let files = collect_files(&root);
        assert_eq!(files.len(), 3);
        assert_eq!(files[1].name, "nested/B.txt");
        assert_eq!(files[1].offset, 8192);
        assert_eq!(files[1].size, B_TXT.len() as u32);
        // Payloads are offsets for VMO storage; read the contents back.
        // SAFETY: read-only use, with no mutable mapping live.
        let vmo = unsafe { bootfs.storage().vmo() };
        assert_eq!(vmo.read_to_vec::<u8>(files[1].data, files[1].size.into()).unwrap(), B_TXT);

        let nested = root.subdir("nested").unwrap().expect("found");
        assert_eq!(nested.directory(), "nested");
        assert_eq!(collect_files(&nested).len(), 2);
    }
}
