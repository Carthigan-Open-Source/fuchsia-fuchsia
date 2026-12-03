// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::RemoteObjectStore;
use anyhow::{Error, anyhow};
use fidl_fuchsia_io as fio;
use futures::executor::block_on;
use fxfs::errors::FxfsError;
use fxfs::object_store::{
    AttributeId, AttributeKey, HandleOptions, ObjectAttributes, ObjectKey, ObjectKind,
    ObjectStoreTrait, ObjectValue, StoreObjectHandle,
};
use std::sync::Arc;
use vfs::attributes;

/// The operations a file supports. The volume is read-only, so there are no write abilities.
const FILE_ABILITIES: fio::Operations =
    fio::Operations::GET_ATTRIBUTES.union(fio::Operations::READ_BYTES);

#[derive(Debug)]
pub struct RemoteFile {
    handle: StoreObjectHandle<RemoteObjectStore>,
    /// The file's data. Reads use `read_at`, so the seek position is available for `content_size`.
    stream: zx::Stream,
    /// The connection to the file in Fxfs, used for `get_backing_memory`.
    file: fio::FileSynchronousProxy,
}

impl RemoteFile {
    /// Opens the file in Fxfs with `RemoteVolume.OpenFile`, which returns the stream that reads go
    /// through.
    pub fn open(store: Arc<RemoteObjectStore>, object_id: u64) -> Result<Arc<Self>, Error> {
        // TODO(https://fxbug.dev/570053552): Avoid eagerly opening the file/stream on open (for
        // example, for node-protocol opens and stat).
        let (file, server_end) = fidl::endpoints::create_sync_proxy::<fio::FileMarker>();
        // Like `RemoteIo`, report a broken connection as an I/O error.
        let info = store
            .remote_volume
            .open_file(object_id, server_end, zx::MonotonicInstant::INFINITE)
            .map_err(|_| zx::Status::IO)?
            .map_err(zx::Status::err_from_raw)?;
        let stream = info.stream.ok_or_else(|| anyhow!("OpenFile returned no stream"))?;
        Ok(Arc::new(Self {
            handle: StoreObjectHandle::new(
                store,
                object_id,
                HandleOptions::default(),
                /* trace: */ false,
            ),
            stream,
            file,
        }))
    }

    /// Reads up to `max` bytes at `offset`. Like `RemoteIo::read_partial`, the result is at EOF if
    /// it's shorter than `max`.
    pub fn read_partial(&self, offset: u64, max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
        let data = self.stream.read_at_to_vec(zx::StreamReadOptions::empty(), offset, max)?;
        let eof = data.len() < max;
        Ok((data, eof))
    }

    /// Reads into `iovecs` at `offset`.
    ///
    /// # Safety
    ///
    /// For each entry in `iovecs`, `buffer` must point to valid (not necessarily initialized)
    /// memory of at least `capacity` bytes that is writable for the duration of the call and does
    /// not alias any live Rust references.
    pub unsafe fn readv(
        &self,
        offset: u64,
        iovecs: &mut [zx::sys::zx_iovec_t],
    ) -> Result<usize, zx::Status> {
        // SAFETY: Our caller guarantees each `iovecs` buffer points to valid writable memory for
        // `capacity` bytes without aliasing live Rust references, as required by
        // `zx::Stream::readv_at`.
        unsafe { self.stream.readv_at(zx::StreamReadOptions::empty(), offset, iovecs) }
    }

    /// Returns the VMO backing the file, mapping `flags` to `fio::VmoFlags` like
    /// `RemoteIo::vmo_get` does. Asking for write access fails like the other mutating operations,
    /// because the volume is read-only.
    pub fn get_backing_memory(&self, flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
        if flags.contains(zx::VmarFlags::PERM_WRITE) {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let mut vmo_flags = fio::VmoFlags::empty();
        if flags.contains(zx::VmarFlags::PERM_READ) {
            vmo_flags |= fio::VmoFlags::READ;
        }
        if flags.contains(zx::VmarFlags::PERM_EXECUTE) {
            vmo_flags |= fio::VmoFlags::EXECUTE;
        }
        self.file
            .get_backing_memory(vmo_flags, zx::MonotonicInstant::INFINITE)
            .map_err(|_| zx::Status::IO)?
            .map_err(zx::Status::err_from_raw)
    }

    pub fn get_attributes(
        &self,
        query: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, Error> {
        let object_id = self.handle.object_id();
        let value = block_on(self.handle.store().tree().find_value(&ObjectKey::object(object_id)))?
            .ok_or(FxfsError::NotFound)?;
        let ObjectValue::Object {
            kind: ObjectKind::File { refs, .. },
            attributes:
                ObjectAttributes {
                    creation_time,
                    modification_time,
                    posix_attributes,
                    allocated_size,
                    access_time,
                    change_time,
                    ..
                },
        } = value
        else {
            return Err(FxfsError::Inconsistent.into());
        };
        let verity_descriptor_query =
            fio::NodeAttributesQuery::OPTIONS | fio::NodeAttributesQuery::ROOT_HASH;
        let verity_enabled = if query
            .intersects(verity_descriptor_query | fio::NodeAttributesQuery::VERITY_ENABLED)
        {
            Some(self.is_verity_enabled()?)
        } else {
            None
        };
        if verity_enabled == Some(true) && query.intersects(verity_descriptor_query) {
            // TODO(https://fxbug.dev/570053552): FIDL fallback. The options and root hash are in
            // the fsverity descriptor, which is stored out of line in the Merkle attribute.
            return Err(FxfsError::NotSupported.into());
        }
        Ok(attributes!(
            query,
            Mutable {
                creation_time: creation_time.as_nanos(),
                modification_time: modification_time.as_nanos(),
                access_time: access_time.as_nanos(),
                mode: posix_attributes.map(|a| a.mode),
                uid: posix_attributes.map(|a| a.uid),
                gid: posix_attributes.map(|a| a.gid),
                rdev: posix_attributes.map(|a| a.rdev),
                selinux_context: crate::get_inline_selinux_context(&self.handle)?,
                // `encryption_policy` is always absent: lookup fails in fscrypt directories, so
                // fscrypt files can't be opened.
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: FILE_ABILITIES,
                content_size: self.content_size()?,
                storage_size: allocated_size,
                // TODO(https://fxbug.dev/570053552): Report 0 for open unlinked or unnamed
                // temporary files (like `FxFile`'s `to_be_purged` check) once write/unlink support
                // lands.
                link_count: refs,
                id: object_id,
                change_time: change_time.as_nanos(),
                verity_enabled: verity_enabled,
            }
        ))
    }

    /// Returns the size of the file's contents, which is the content size of Fxfs's VMO, like
    /// `FxFile` reports.
    fn content_size(&self) -> Result<u64, zx::Status> {
        // Seeking to the end returns the content size. Reads use `read_at`, so moving the seek
        // position doesn't affect them.
        self.stream.seek(std::io::SeekFrom::End(0))
    }

    /// Returns whether fsverity is enabled, which the kind of the data attribute record shows.
    fn is_verity_enabled(&self) -> Result<bool, Error> {
        let key = ObjectKey::attribute(
            self.handle.object_id(),
            AttributeId::DATA,
            AttributeKey::Attribute,
        );
        match block_on(self.handle.store().tree().find_value(&key))?.ok_or(FxfsError::NotFound)? {
            ObjectValue::Attribute { .. } => Ok(false),
            ObjectValue::VerifiedAttribute { .. } => Ok(true),
            _ => Err(FxfsError::Inconsistent.into()),
        }
    }

    pub fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, Error> {
        let _guard = self.handle.store().read_lock(self.handle.object_id());
        RemoteObjectStore::get_extended_attribute_locked(&self.handle, name)
    }

    pub fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, Error> {
        let _guard = self.handle.store().read_lock(self.handle.object_id());
        block_on(self.handle.list_extended_attributes())
    }
}
