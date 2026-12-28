// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::file::RemoteFile;
use crate::symlink::RemoteSymlink;
use crate::{NodeKind, RemoteObjectStore};
use anyhow::{Error, bail};
use fidl_fuchsia_io as fio;
use futures::executor::block_on;
use fxfs::errors::FxfsError;
use fxfs::object_store::directory::DirectoryIterator;
use fxfs::object_store::{Directory, ObjectDescriptor, ObjectStoreTrait};
use std::ops::ControlFlow;
use std::sync::Arc;
use vfs::attributes;
use vfs::path::Path;

/// The operations a directory supports. The volume is read-only, so there are no write abilities.
const DIRECTORY_ABILITIES: fio::Operations = fio::Operations::GET_ATTRIBUTES
    .union(fio::Operations::ENUMERATE)
    .union(fio::Operations::TRAVERSE);

/// Maximum byte budget of directory entries buffered under the directory read lock per `readdir`
/// batch, matching `FxDirectory::read_dirents` (`fio::MAX_BUF`).
pub(crate) const READDIR_BATCH_BYTES: usize = fio::MAX_BUF as usize;

struct BufferedEntry {
    object_id: u64,
    descriptor: ObjectDescriptor,
    name: String,
    /// Present when `DirectoryIterator::traversal_position` uses bincode-serialized
    /// `ObjectKey` bytes (in encrypted directories); otherwise `name` is the
    /// `ChildPosition::Name`.
    position_bytes: Option<Box<[u8]>>,
}

#[derive(Debug)]
pub struct RemoteDirectory {
    directory: Directory<RemoteObjectStore>,
}

/// A position in a directory listing, which is `.`, `..`, then the children.
#[derive(Debug, Default)]
pub struct ReaddirCursor {
    /// The number of entries consumed so far, or the seek position past the end of the directory.
    index: u64,
    /// The next entry to return.
    next: NextEntry,
}

impl ReaddirCursor {
    pub fn index(&self) -> u64 {
        self.index
    }

    /// Moves the cursor to `index` at the end of the directory.
    pub fn seek_to_end(&mut self, index: u64) {
        self.index = index;
        self.next = NextEntry::End;
    }
}

#[derive(Debug, Default)]
enum NextEntry {
    #[default]
    Dot,
    DotDot,
    FirstChild,
    /// The child after the one at this position, which has already been consumed.
    After(ChildPosition),
    End,
}

/// Where a child is in the listing order.
#[derive(Debug)]
enum ChildPosition {
    /// The child's name.
    Name(String),
    /// The child's bincode-serialized `ObjectKey` (from `DirectoryIterator::traversal_position`,
    /// passed back to `Directory::iter_from_bytes`), in an encrypted directory.
    Bytes(Box<[u8]>),
}

impl ChildPosition {
    /// Returns whether `iter` is on the child at this position.
    fn matches(&self, iter: &DirectoryIterator<'_, '_>) -> bool {
        iter.traversal_position(
            |name| matches!(self, Self::Name(last) if last.as_bytes() == name),
            |bytes| matches!(self, Self::Bytes(last) if *last == bytes),
        )
        .unwrap_or(false)
    }
}

impl RemoteDirectory {
    pub fn open(store: &Arc<RemoteObjectStore>, object_id: u64) -> Result<Arc<Self>, Error> {
        Ok(Arc::new(Self { directory: block_on(Directory::open(store, object_id))? }))
    }

    pub fn store(&self) -> &Arc<RemoteObjectStore> {
        self.directory.owner()
    }

    fn lookup_directory(&self, name: &str) -> Result<Arc<Self>, Error> {
        let store = self.directory.owner();
        let _guard = store.read_lock(self.directory.object_id());
        let (object_id, descriptor, _locked) =
            block_on(self.directory.lookup(name))?.ok_or(FxfsError::NotFound)?;
        match descriptor {
            ObjectDescriptor::Directory => Self::open(store, object_id),
            ObjectDescriptor::Volume => Err(FxfsError::Inconsistent.into()),
            ObjectDescriptor::File | ObjectDescriptor::Symlink => Err(zx::Status::NOT_DIR.into()),
        }
    }

    fn open_child(
        &self,
        name: &str,
        must_be_directory: bool,
        flags: fio::Flags,
    ) -> Result<NodeKind, Error> {
        let store = self.directory.owner();
        let _guard = store.read_lock(self.directory.object_id());
        let (object_id, descriptor, _locked) =
            block_on(self.directory.lookup(name))?.ok_or(FxfsError::NotFound)?;
        crate::validate_open_protocol(&descriptor, must_be_directory, flags)?;
        match descriptor {
            ObjectDescriptor::Directory => Ok(NodeKind::Directory(Self::open(store, object_id)?)),
            ObjectDescriptor::File => {
                // Drop the client-side parent directory read lock before the blocking
                // `RemoteVolume.OpenFile` IPC. Fxfs never reuses object IDs and checks the
                // graveyard under its own server-side read lock.
                drop(_guard);
                Ok(NodeKind::File(RemoteFile::open(store.clone(), object_id)?))
            }
            ObjectDescriptor::Symlink => {
                Ok(NodeKind::Symlink(RemoteSymlink::new(store.clone(), object_id)))
            }
            ObjectDescriptor::Volume => Err(FxfsError::Inconsistent.into()),
        }
    }

    pub fn open_path(
        self: &Arc<Self>,
        mut path: Path,
        flags: fio::Flags,
    ) -> Result<NodeKind, Error> {
        let must_be_directory = path.is_dir();
        let mut directory = self.clone();
        while let (remaining, Some(name)) = path.next_with_ref() {
            if remaining.is_empty() {
                return directory.open_child(name, must_be_directory, flags);
            }
            directory = directory.lookup_directory(name)?;
        }
        crate::validate_open_protocol(&ObjectDescriptor::Directory, must_be_directory, flags)?;
        Ok(NodeKind::Directory(directory))
    }

    /// Calls `sink` on each entry from `cursor` on, and moves `cursor` past the entries `sink`
    /// consumes, as `SyncIoDirectory::readdir` describes.
    ///
    /// Mirrors `FxDirectory::read_dirents` in the platform crate. `.` and `..` match what
    /// `sync_io_client::RemoteDirectory` reports for a local Fxfs directory: `.` has an unknown
    /// inode number, and `..` has inode number 0.
    pub fn readdir<B>(
        &self,
        cursor: &mut ReaddirCursor,
        mut sink: impl FnMut(u64, fio::DirentType, &[u8]) -> ControlFlow<B>,
    ) -> Result<Option<B>, Error> {
        let mut batch = Vec::new();
        loop {
            if matches!(cursor.next, NextEntry::End) {
                return Ok(None);
            }
            let reached_end = {
                let _guard = self.directory.owner().read_lock(self.directory.object_id());
                if self.directory.is_deleted() {
                    cursor.next = NextEntry::End;
                    return Ok(None);
                }
                let layer_set = self.directory.store().tree().layer_set();
                let mut merger = layer_set.merger();
                block_on(async {
                    // Open the iterator before emitting `.` and `..` so errors fail before
                    // returning any entries.
                    let mut iter = match &cursor.next {
                        NextEntry::Dot | NextEntry::DotDot | NextEntry::FirstChild => {
                            self.directory.iter(&mut merger).await?
                        }
                        NextEntry::After(ChildPosition::Name(name)) => {
                            self.directory.iter_from(&mut merger, name).await?
                        }
                        NextEntry::After(ChildPosition::Bytes(bytes)) => {
                            self.directory.iter_from_bytes(&mut merger, bytes).await?
                        }
                        NextEntry::End => unreachable!(),
                    };
                    if let NextEntry::After(last) = &cursor.next {
                        // The iterator starts on the last consumed child, unless it has since been
                        // removed.
                        if last.matches(&iter) {
                            iter.advance().await?;
                        }
                    }
                    let mut batch_bytes = 0;
                    while let Some((name, object_id, descriptor)) = iter.get() {
                        if let Ok(name_str) = std::str::from_utf8(name) {
                            let position_bytes = iter
                                .traversal_position(|_| None, Some)
                                .expect("iterator is on a child");
                            batch_bytes += size_of::<BufferedEntry>()
                                + name_str.len()
                                + position_bytes.as_deref().map_or(0, |b| b.len());
                            batch.push(BufferedEntry {
                                object_id,
                                descriptor: *descriptor,
                                name: name_str.to_owned(),
                                position_bytes,
                            });
                        }
                        iter.advance().await?;
                        if batch_bytes >= READDIR_BATCH_BYTES {
                            break;
                        }
                    }
                    Ok::<_, Error>(iter.get().is_none())
                })?
            };

            if let NextEntry::Dot = cursor.next {
                if let ControlFlow::Break(b) =
                    sink(fio::INO_UNKNOWN, fio::DirentType::Directory, b".")
                {
                    return Ok(Some(b));
                }
                cursor.index += 1;
                cursor.next = NextEntry::DotDot;
            }
            if let NextEntry::DotDot = cursor.next {
                if let ControlFlow::Break(b) = sink(0, fio::DirentType::Directory, b"..") {
                    return Ok(Some(b));
                }
                cursor.index += 1;
                cursor.next = NextEntry::FirstChild;
            }
            // Move the cursor past each child as soon as the sink consumes it. The caller keeps
            // consumed entries even if this call fails later, so the next call has to carry on
            // after them.
            for entry in batch.drain(..) {
                let entry_type = match entry.descriptor {
                    ObjectDescriptor::File => fio::DirentType::File,
                    ObjectDescriptor::Directory => fio::DirentType::Directory,
                    ObjectDescriptor::Symlink => fio::DirentType::Symlink,
                    ObjectDescriptor::Volume => bail!(FxfsError::Inconsistent),
                };
                if let ControlFlow::Break(b) =
                    sink(entry.object_id, entry_type, entry.name.as_bytes())
                {
                    return Ok(Some(b));
                }
                cursor.index += 1;
                cursor.next = NextEntry::After(match entry.position_bytes {
                    Some(bytes) => ChildPosition::Bytes(bytes),
                    None => ChildPosition::Name(entry.name),
                });
            }
            if reached_end {
                cursor.next = NextEntry::End;
                return Ok(None);
            }
        }
    }

    pub fn get_attributes(
        &self,
        query: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, Error> {
        let props = block_on(self.directory.get_properties())?;
        Ok(attributes!(
            query,
            Mutable {
                creation_time: props.creation_time.as_nanos(),
                modification_time: props.modification_time.as_nanos(),
                access_time: props.access_time.as_nanos(),
                mode: props.posix_attributes.map(|a| a.mode),
                uid: props.posix_attributes.map(|a| a.uid),
                gid: props.posix_attributes.map(|a| a.gid),
                rdev: props.posix_attributes.map(|a| a.rdev),
                casefold: self.directory.dir_type().is_casefold(),
                selinux_context: crate::get_inline_selinux_context(self.directory.handle())?,
                encryption_policy: props.dir_type.fscrypt_policy(),
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::DIRECTORY,
                abilities: DIRECTORY_ABILITIES,
                content_size: props.data_attribute_size,
                storage_size: props.allocated_size,
                link_count: if props.refs == 0 { 0 } else { props.refs + 1 + props.sub_dirs },
                id: self.directory.object_id(),
                change_time: props.change_time.as_nanos(),
                verity_enabled: false,
            }
        ))
    }

    pub fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, Error> {
        let _guard = self.directory.owner().read_lock(self.directory.object_id());
        RemoteObjectStore::get_extended_attribute_locked(self.directory.handle(), name)
    }

    pub fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, Error> {
        let _guard = self.directory.owner().read_lock(self.directory.object_id());
        block_on(self.directory.list_extended_attributes())
    }
}
