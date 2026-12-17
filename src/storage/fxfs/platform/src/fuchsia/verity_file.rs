// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::driver_pager::DriverPagerImpl;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::{
    PROPS_ATTRIBUTES, fscrypt_policy, link_file_into, validate_link_into_args,
};
use crate::fuchsia::node::{FxNode, OpenedNode};
use crate::fuchsia::pager::{
    MarkDirtyRange, PageInRange, PagerBacked, PagerPacketReceiverRegistration, create_child_vmo,
};
use crate::fuchsia::volume::{FxVolume, PurgeAction};
use anyhow::Error;
use fidl_fuchsia_io as fio;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{Filesystem, SyncOptions};
use fxfs::object_handle::{ObjectHandle, ReadObjectHandle};
use fxfs::object_store::data_object_handle::FsverityDriverInfo;
use fxfs::object_store::transaction::ReservationOptions;
use fxfs::object_store::{
    AttributeId, DataObjectHandle, HandleOptions, LocalHandleOwner, ObjectDescriptor, ObjectStore,
    StoreObjectHandle, Timestamp,
};
use fxfs_macros::ToWeakNode;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use storage_device::buffer;
use vfs::directory::entry::{EntryInfo, GetEntryInfo};
use vfs::directory::entry_container::MutableDirectory;
use vfs::execution_scope::ExecutionScope;
use vfs::file::{File, FileOptions, GetVmo, ReplacementConnection, StreamIoConnection, SyncMode};
use vfs::name::Name;
use vfs::{ObjectRequestRef, ProtocolsExt, attributes};
use zx::Status;

/// Top bit of `open_count`: set when the file has been unlinked (or created as an unnamed
/// temporary file) and should be tombstoned once the remaining open count drops to zero.
const TO_BE_PURGED: usize = 1 << (usize::BITS - 1);

/// Second-most significant bit of `open_count`: set while the file is an unnamed temporary file in
/// the graveyard that can still be linked into a directory via `LinkInto`.
const IS_TEMPORARILY_IN_GRAVEYARD: usize = 1 << (usize::BITS - 2);

/// Combined flag mask for an unnamed temporary file (`IS_TEMPORARILY_IN_GRAVEYARD | TO_BE_PURGED`).
const IS_UNNAMED_TEMPORARY: usize = IS_TEMPORARILY_IN_GRAVEYARD | TO_BE_PURGED;

/// Mask of the open-count bits in `open_count`.
const MAX_OPEN_COUNT: usize = IS_TEMPORARILY_IN_GRAVEYARD - 1;

/// Sentinel `mapper_key` used for empty (0-byte) verified files, which do not need a driver
/// mapping registration.
pub(crate) const NO_MAPPER_KEY: u64 = u64::MAX;

/// Registers a verified file's extents with the filesystem's [`DriverPagerImpl`], returning the
/// `(mapper_key, vmo)` pair. For 0-byte verified files, returns a read-only zero-size VMO with
/// [`NO_MAPPER_KEY`].
pub(crate) async fn register_verity_with_driver_pager(
    fs: &dyn Filesystem,
    size: u64,
    driver_info: Option<&FsverityDriverInfo>,
) -> Result<(u64, zx::Vmo), Error> {
    if size == 0 {
        let vmo = zx::Vmo::create(0)?;
        let vmo = vmo.replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)?;
        return Ok((NO_MAPPER_KEY, vmo));
    }
    let driver_pager = DriverPagerImpl::from_filesystem(fs).ok_or(FxfsError::NotSupported)?;
    let info = driver_info.ok_or(FxfsError::NotSupported)?;
    let (mapper_key, vmo) =
        driver_pager.register_fsverity_file(info).await?.ok_or(FxfsError::NotSupported)?;
    Ok((mapper_key, vmo))
}

/// Extracts [`FsverityDriverInfo`] from a verified `handle` and registers it with the
/// filesystem's [`DriverPagerImpl`].
pub(crate) async fn register_verity_handle<O: LocalHandleOwner>(
    handle: &DataObjectHandle<O>,
) -> Result<(u64, zx::Vmo, u64), Error> {
    debug_assert!(handle.is_verified_file());
    let size = handle.get_size();
    let driver_info = if size == 0 { None } else { handle.fsverity_driver_info().await? };
    let (mapper_key, vmo) = register_verity_with_driver_pager(
        handle.store().filesystem().as_ref(),
        size,
        driver_info.as_ref(),
    )
    .await?;
    Ok((mapper_key, vmo, size))
}

/// Unregisters a driver-paged fsverity file if `mapper_key` is not [`NO_MAPPER_KEY`].
pub(crate) fn unregister_verity_from_driver_pager(fs: &dyn Filesystem, mapper_key: u64) {
    if mapper_key != NO_MAPPER_KEY
        && let Some(driver_pager) = DriverPagerImpl::from_filesystem(fs)
    {
        driver_pager.unregister_file(mapper_key);
    }
}

/// Loads and caches the fsverity verification options and root hash for `handle`.
pub(crate) async fn get_or_load_verity_descriptor<O: LocalHandleOwner>(
    handle: &StoreObjectHandle<O>,
    cache: &OnceLock<Box<(fio::VerificationOptions, Box<[u8]>)>>,
) -> Result<Option<(fio::VerificationOptions, Vec<u8>)>, Error> {
    if let Some(cached) = cache.get() {
        return Ok(Some((cached.0.clone(), cached.1.to_vec())));
    }
    let data_handle =
        ObjectStore::open_object(handle.owner(), handle.object_id(), HandleOptions::default())
            .await?;
    let Some((options, root_hash)) = data_handle.get_descriptor().await? else {
        return Ok(None);
    };
    let _ = cache.set(Box::new((options.clone(), root_hash.clone().into_boxed_slice())));
    Ok(Some((options, root_hash)))
}

/// Compact read-only file node for fsverity-enabled files paged directly by the block mapping
/// driver.
///
/// Unlike [`crate::fuchsia::file::FxFile`], `FxFsVerityFile` omits `PagedObjectHandle` dirty-page
/// and flush tracking, drops `DataObjectHandle`, and avoids creating an Fxfs pager VMO.
#[derive(ToWeakNode)]
pub struct FxFsVerityFile {
    handle: StoreObjectHandle<FxVolume>,
    mapper_key: u64,
    open_count: AtomicUsize,
    size: u64,
    vmo: zx::Vmo,
    pager_packet_receiver_registration: OnceLock<PagerPacketReceiverRegistration<Self>>,
    descriptor: OnceLock<Box<(fio::VerificationOptions, Box<[u8]>)>>,
}

// Verified files (such as APKs and shared libraries) can remain cached in `DirentCache` in large
// numbers; keep the per-file footprint compact.
static_assertions::const_assert!(size_of::<FxFsVerityFile>() <= 88);

impl FxFsVerityFile {
    /// Opens a verified [`DataObjectHandle`] as a driver-paged [`FxFsVerityFile`].
    pub async fn open(handle: DataObjectHandle<FxVolume>) -> Result<Arc<Self>, Error> {
        let (mapper_key, vmo, size) = register_verity_handle(&handle).await?;
        Ok(Arc::new(Self {
            handle: handle.into_store_object_handle(),
            mapper_key,
            open_count: AtomicUsize::new(0),
            size,
            vmo,
            pager_packet_receiver_registration: OnceLock::new(),
            descriptor: OnceLock::new(),
        }))
    }

    /// Opens a verified [`DataObjectHandle`] as a driver-paged [`FxFsVerityFile`] by reference
    /// when switching an open `FxFile` to `FxFsVerityFile` at `enable_verity` time.
    pub async fn open_from_handle(handle: &DataObjectHandle<FxVolume>) -> Result<Arc<Self>, Error> {
        let (mapper_key, vmo, size) = register_verity_handle(handle).await?;
        let store_handle = StoreObjectHandle::new(
            handle.owner().clone(),
            handle.object_id(),
            HandleOptions::default(),
            false,
        );
        Ok(Arc::new(Self {
            handle: store_handle,
            mapper_key,
            open_count: AtomicUsize::new(0),
            size,
            vmo,
            pager_packet_receiver_registration: OnceLock::new(),
            descriptor: OnceLock::new(),
        }))
    }

    fn record_open(this: &OpenedNode<Self>) {
        let mut guard = this.pager().recorder();
        if let Some(recorder) = &mut (*guard) {
            let _ = recorder.record_open((**this).clone() as Arc<dyn FxNode>);
        }
    }

    /// Creates a new connection on `scope`.
    pub async fn create_connection_async(
        this: OpenedNode<Self>,
        scope: ExecutionScope,
        flags: impl ProtocolsExt,
        object_request: ObjectRequestRef<'_>,
    ) -> Result<(), Status> {
        Self::record_open(&this);
        object_request
            .create_connection::<StreamIoConnection<_>, _>(scope, this.take(), flags)
            .await
    }

    /// Creates a [`ReplacementConnection`] to switch an active `FxFile` connection over to `this`.
    pub fn replacement_connection(this: OpenedNode<Self>) -> ReplacementConnection {
        Self::record_open(&this);
        StreamIoConnection::replacement(this.take())
    }

    pub fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    /// If this instance has not been tombstoned, returns an [`OpenedNode`] holding one open count.
    pub fn into_opened_node(self: Arc<Self>) -> Option<OpenedNode<Self>> {
        self.increment_open_count().then(|| OpenedNode(self))
    }

    /// Marks a newly switched verity node (holding at least one open count) as an unnamed
    /// temporary file inherited from `FxFile`.
    pub fn mark_as_unnamed_temporary(&self) {
        let old = self.open_count.fetch_or(IS_UNNAMED_TEMPORARY, Ordering::Relaxed);
        assert!(old & IS_UNNAMED_TEMPORARY == 0);
        assert!(old & MAX_OPEN_COUNT > 0);
    }

    fn is_purged(&self) -> bool {
        self.open_count.load(Ordering::Relaxed) & TO_BE_PURGED != 0
    }

    #[must_use]
    fn increment_open_count(&self) -> bool {
        self.open_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                if (old & TO_BE_PURGED != 0) && (old & MAX_OPEN_COUNT == 0) {
                    return None;
                }
                assert!(old & MAX_OPEN_COUNT < MAX_OPEN_COUNT);
                Some(old + 1)
            })
            .is_ok()
    }

    async fn get_descriptor(&self) -> Result<Option<(fio::VerificationOptions, Vec<u8>)>, Error> {
        get_or_load_verity_descriptor(&self.handle, &self.descriptor).await
    }
}

impl Drop for FxFsVerityFile {
    fn drop(&mut self) {
        self.handle.owner().cache().remove(self);
        unregister_verity_from_driver_pager(
            self.handle.store().filesystem().as_ref(),
            self.mapper_key,
        );
    }
}

impl FxNode for FxFsVerityFile {
    fn object_id(&self) -> u64 {
        self.handle.object_id()
    }

    fn parent(&self) -> Option<Arc<FxDirectory>> {
        unreachable!();
    }

    fn set_parent(&self, _parent: Arc<FxDirectory>) {}

    fn open_count_add_one(&self) {
        assert!(self.increment_open_count());
    }

    fn open_count_sub_one(self: Arc<Self>) {
        let old = self.open_count.fetch_sub(1, Ordering::Relaxed);
        assert!(old & MAX_OPEN_COUNT > 0);
        if (old & TO_BE_PURGED != 0) && (old & MAX_OPEN_COUNT == 1) {
            let store = self.handle.store();
            store.filesystem().queue_tombstone_object(store.store_object_id(), self.object_id());
        }
    }

    fn object_descriptor(&self) -> ObjectDescriptor {
        ObjectDescriptor::File
    }

    fn terminate(&self) {
        if let Some(registration) = self.pager_packet_receiver_registration.get() {
            registration.stop_watching_for_zero_children();
        }
    }

    fn mark_to_be_purged(self: Arc<Self>) -> PurgeAction {
        let old = self.open_count.fetch_or(TO_BE_PURGED, Ordering::Relaxed);
        assert!(old & TO_BE_PURGED == 0);
        if old & MAX_OPEN_COUNT == 0 { PurgeAction::PurgeNow } else { PurgeAction::Defer }
    }

    fn backing_vmo(&self) -> Option<&zx::Vmo> {
        Some(&self.vmo)
    }

    fn open_as_file(self: Arc<Self>) -> Option<OpenedNode<dyn FxNode>> {
        self.into_opened_node().map(OpenedNode::into_dyn)
    }
}

impl GetEntryInfo for FxFsVerityFile {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(self.object_id(), fio::DirentType::File)
    }
}

impl vfs::node::Node for FxFsVerityFile {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, Status> {
        let mut props = if requested_attributes.intersects(PROPS_ATTRIBUTES) {
            Some(self.handle.get_file_properties(self.size).await.map_err(map_to_status)?)
        } else {
            None
        };

        let to_be_purged = self.is_purged();
        let link_count =
            props.as_ref().map(|p| if to_be_purged && p.refs == 1 { 0 } else { p.refs });

        if requested_attributes.contains(fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE) {
            self.handle
                .store()
                .update_access_time(self.handle.object_id(), props.as_mut().unwrap())
                .await
                .map_err(map_to_status)?;
        }

        let (verification_options, root_hash) = if requested_attributes.intersects(
            fio::NodeAttributesQuery::OPTIONS.union(fio::NodeAttributesQuery::ROOT_HASH),
        ) {
            self.get_descriptor().await.map_err(map_to_status)?.unzip()
        } else {
            (None, None)
        };

        let abilities = fio::Operations::GET_ATTRIBUTES
            | fio::Operations::UPDATE_ATTRIBUTES
            | fio::Operations::READ_BYTES;

        Ok(attributes!(
            requested_attributes,
            Mutable {
                creation_time: props.as_ref().map(|p| p.creation_time.as_nanos()),
                modification_time: props.as_ref().map(|p| p.modification_time.as_nanos()),
                access_time: props.as_ref().map(|p| p.access_time.as_nanos()),
                mode: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.mode)),
                uid: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.uid)),
                gid: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.gid)),
                rdev: props.as_ref().and_then(|p| p.posix_attributes.map(|a| a.rdev)),
                selinux_context: self
                    .handle
                    .get_inline_selinux_context()
                    .await
                    .map_err(map_to_status)?,
                encryption_policy: fscrypt_policy(&self.handle).await?,
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: abilities,
                content_size: self.size,
                storage_size: props.as_ref().map(|p| p.allocated_size),
                link_count: link_count,
                id: self.handle.object_id(),
                change_time: props.as_ref().map(|p| p.change_time.as_nanos()),
                options: verification_options,
                root_hash: root_hash,
                verity_enabled: true,
            }
        ))
    }

    fn will_clone(&self) {
        self.open_count_add_one();
    }

    fn close(self: Arc<Self>) {
        self.clone().open_count_sub_one();
        if self.open_count.load(Ordering::Relaxed) & MAX_OPEN_COUNT == 1 {
            if let Some(registration) = self.pager_packet_receiver_registration.get() {
                registration.check_zero_children();
            }
        }
    }

    async fn link_into(
        self: Arc<Self>,
        destination_dir: Arc<dyn MutableDirectory>,
        name: Name,
        options: fio::LinkIntoOptions,
    ) -> Result<(), Status> {
        let (dir, replace) = validate_link_into_args(destination_dir, options)?;
        let object_id = self.object_id();
        let wrapping_key_id =
            fscrypt_policy(&self.handle).await?.and_then(|policy| policy.key_identifier);
        link_file_into(dir, name, replace, object_id, wrapping_key_id, move || {
            let state = self.open_count.load(Ordering::Relaxed);
            let is_unnamed_temporary = state & IS_UNNAMED_TEMPORARY == IS_UNNAMED_TEMPORARY;
            if !is_unnamed_temporary && (state & TO_BE_PURGED != 0) {
                return Err(Status::NOT_FOUND);
            }
            Ok((is_unnamed_temporary, move || {
                if is_unnamed_temporary {
                    let old = self.open_count.fetch_and(!IS_UNNAMED_TEMPORARY, Ordering::Relaxed);
                    assert!(old & IS_UNNAMED_TEMPORARY == IS_UNNAMED_TEMPORARY);
                }
            }))
        })
        .await
    }

    fn query_filesystem(&self) -> Result<fio::FilesystemInfo, Status> {
        Ok(self.handle.owner().filesystem_info_for_volume())
    }

    async fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, Status> {
        self.handle.list_extended_attributes().await.map_err(map_to_status)
    }

    async fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, Status> {
        self.handle.get_extended_attribute(name).await.map_err(map_to_status)
    }

    async fn set_extended_attribute(
        &self,
        name: Vec<u8>,
        value: Vec<u8>,
        mode: fio::SetExtendedAttributeMode,
    ) -> Result<(), Status> {
        self.handle.set_extended_attribute(name, value, mode.into()).await.map_err(map_to_status)
    }

    async fn remove_extended_attribute(&self, name: Vec<u8>) -> Result<(), Status> {
        self.handle.remove_extended_attribute(name).await.map_err(map_to_status)
    }
}

impl File for FxFsVerityFile {
    fn writable(&self) -> bool {
        // Return `true` so `PERM_WRITABLE` connections (used by Starnix for `PRIVATE_CLONE` CoW
        // mappings and mutable extended attributes) are permitted by VFS while
        // `GetVmo::stream_options` strips `MODE_WRITE | MODE_APPEND` from the stream.
        true
    }

    async fn open_file(&self, _options: &FileOptions) -> Result<(), Status> {
        Ok(())
    }

    async fn truncate(&self, _length: u64) -> Result<(), Status> {
        Err(Status::ACCESS_DENIED)
    }

    async fn enable_verity(
        &self,
        _options: fio::VerificationOptions,
    ) -> Result<Option<ReplacementConnection>, Status> {
        Err(Status::ALREADY_EXISTS)
    }

    async fn get_backing_memory(&self, flags: fio::VmoFlags) -> Result<zx::Vmo, Status> {
        create_child_vmo(self, flags, true)
    }

    async fn get_size(&self) -> Result<u64, Status> {
        Ok(self.size)
    }

    async fn update_attributes(
        &self,
        attributes: fio::MutableNodeAttributes,
    ) -> Result<(), Status> {
        if attributes == fio::MutableNodeAttributes::default() {
            return Ok(());
        }
        if attributes.encryption_policy.is_some() {
            return Err(Status::BAD_PATH);
        }
        let mut options = self.handle.default_transaction_options();
        if ObjectStore::can_borrow_for_update_attributes(&attributes) {
            options.reservation = ReservationOptions::Borrowed;
        }
        let mut transaction = self
            .handle
            .new_transaction_with_options(AttributeId::DATA, options)
            .await
            .map_err(map_to_status)?;
        self.handle
            .update_attributes(&mut transaction, Some(&attributes), Some(Timestamp::now()))
            .await
            .map_err(map_to_status)?;
        transaction.commit().await.map_err(map_to_status)?;
        Ok(())
    }

    async fn allocate(
        &self,
        _offset: u64,
        _length: u64,
        _mode: fio::AllocateMode,
    ) -> Result<(), Status> {
        Err(Status::ACCESS_DENIED)
    }

    async fn sync(&self, mode: SyncMode) -> Result<(), Status> {
        if mode == SyncMode::Normal {
            self.handle
                .store()
                .filesystem()
                .sync(SyncOptions::default())
                .await
                .map_err(map_to_status)?;
        }
        Ok(())
    }
}

impl PagerBacked for FxFsVerityFile {
    fn try_keep_open(self: Arc<Self>) -> Result<OpenedNode<Self>, Arc<Self>> {
        if self
            .open_count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                if old & MAX_OPEN_COUNT == 0 {
                    return None;
                }
                assert!(old & MAX_OPEN_COUNT < MAX_OPEN_COUNT);
                Some(old + 1)
            })
            .is_ok()
        {
            Ok(OpenedNode(self))
        } else {
            Err(self)
        }
    }

    fn pager(&self) -> &crate::pager::Pager {
        self.handle.owner().pager()
    }

    fn pager_packet_receiver_registration(&self) -> &PagerPacketReceiverRegistration<Self> {
        self.pager_packet_receiver_registration.get_or_init(|| {
            // Registering with the Fxfs pager port is deferred until `get_backing_memory` actually
            // needs `VMO_ZERO_CHILDREN` notifications. `get_backing_memory` runs on a live
            // connection holding an open count, and `FxVolume::get_or_load_node` inserts the node
            // into `NodeCache` before returning any `OpenedNode` (removing it only in `Drop`), so
            // recovering `Arc<Self>` from `NodeCache` avoids `Arc::new_cyclic` on every open.
            let this = self
                .handle
                .owner()
                .cache()
                .get(self.object_id())
                .expect("open FxFsVerityFile must be present in NodeCache")
                .into_any()
                .downcast::<Self>()
                .unwrap_or_else(|_| unreachable!());
            self.pager().register_external_vmo(Arc::downgrade(&this))
        })
    }

    fn vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    fn page_in(self: Arc<Self>, _range: PageInRange<Self>) {
        unreachable!("driver-paged VMOs do not dispatch page-ins to Fxfs");
    }

    fn mark_dirty(self: Arc<Self>, _range: MarkDirtyRange<Self>) {
        unreachable!("driver-paged VMOs do not dispatch dirty traps to Fxfs");
    }

    fn on_zero_children(self: Arc<Self>) {
        self.open_count_sub_one();
    }

    fn byte_size(&self) -> u64 {
        self.size
    }

    async fn aligned_read(&self, _range: Range<u64>) -> Result<buffer::Buffer<'_>, Error> {
        unreachable!("driver-paged VMOs do not dispatch page-ins to Fxfs");
    }
}

impl GetVmo for FxFsVerityFile {
    // Offload synchronous `zx::Stream` reads to the unblock pool so cold page faults (disk I/O and
    // Merkle verification in `DirectPager`) do not stall Fxfs FIDL executor worker threads or
    // deadlock single-threaded test executors sharing `VmoBackedServer`.
    const PAGER_ON_FIDL_EXECUTOR: bool = true;

    fn get_vmo(&self) -> &zx::Vmo {
        &self.vmo
    }

    fn stream_options(&self, options: &FileOptions) -> zx::StreamOptions {
        // Verified files are immutable and driver-paged VMOs do not carry `ZX_RIGHT_WRITE`, which
        // Zircon requires when creating a stream with `MODE_WRITE` or `MODE_APPEND`. Stripping
        // write modes from the stream rejects stream writes while still permitting `PRIVATE_CLONE`
        // child VMOs and mutable extended attributes on `PERM_WRITABLE` connections.
        options.to_stream_options()
            - (zx::StreamOptions::MODE_WRITE | zx::StreamOptions::MODE_APPEND)
    }
}

#[cfg(test)]
mod tests {
    use super::{FxFsVerityFile, IS_UNNAMED_TEMPORARY, MAX_OPEN_COUNT, NO_MAPPER_KEY};
    use crate::fuchsia::node::{FxNode, GetResult};
    use crate::fuchsia::testing::{TestFixture, close_file_checked, open_file_checked};
    use fidl::endpoints::create_proxy;
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fxfs::object_handle::{ObjectHandle, WriteObjectHandle};
    use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
    use fxfs::object_store::{HandleOptions, ObjectStore};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    use vfs::ToObjectRequest;
    use vfs::file::File as _;
    use zx::Status;

    #[fuchsia::test(threads = 2)]
    async fn test_verity_file_vmo_flags_xattrs_link_into_and_zero_children() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let file = open_file_checked(
            &root,
            "verity_target",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload = vec![0x3Cu8; 8192];
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");
        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = attrs.id.expect("object id");
        close_file_checked(file).await;
        volume.dirent_cache().clear();

        let handle = ObjectStore::open_object(&volume, object_id, HandleOptions::default())
            .await
            .expect("open_object");
        handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![7, 7, 7, 7]),
                ..Default::default()
            })
            .await
            .expect("enable_verity");
        let GetResult::Placeholder(placeholder) = volume.cache().get_or_reserve(object_id).await
        else {
            panic!("expected cache slot to be free");
        };
        let verity_node = FxFsVerityFile::open(handle).await.expect("FxFsVerityFile::open");
        placeholder.commit(&(verity_node.clone() as Arc<dyn FxNode>));
        let opened = verity_node.clone().into_opened_node().expect("into_opened_node");
        let (verity_file, server_end) = create_proxy::<fio::FileMarker>();
        let flags = fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE;
        flags
            .to_object_request(server_end)
            .handle_async(async |object_request| {
                FxFsVerityFile::create_connection_async(
                    opened,
                    volume.scope().clone(),
                    flags,
                    object_request,
                )
                .await
            })
            .await;

        let read_back = verity_file
            .read(payload.len() as u64)
            .await
            .expect("read FIDL")
            .map_err(Status::err_from_raw)
            .expect("read verity_file");
        assert_eq!(read_back, payload);

        for _ in 0..2 {
            let (_, verity_attrs) = verity_file
                .get_attributes(
                    fio::NodeAttributesQuery::VERITY_ENABLED
                        | fio::NodeAttributesQuery::OPTIONS
                        | fio::NodeAttributesQuery::ROOT_HASH,
                )
                .await
                .expect("get_attributes FIDL")
                .expect("get_attributes verity");
            assert_eq!(verity_attrs.verity_enabled, Some(true));
            assert_eq!(verity_attrs.options.and_then(|o| o.salt), Some(vec![7, 7, 7, 7]));
            assert_eq!(verity_attrs.root_hash.as_ref().map(Vec::len), Some(32));
        }

        // Shared writable mappings (`READ | WRITE` without `PRIVATE_CLONE`) must be denied, and
        // `EXECUTE` mappings must report `NOT_SUPPORTED`.
        assert_eq!(
            verity_file
                .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::WRITE)
                .await
                .expect("get_backing_memory RW FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::ACCESS_DENIED)
        );
        assert_eq!(
            verity_node.get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::EXECUTE).await,
            Err(Status::NOT_SUPPORTED)
        );
        drop(verity_node);

        let ro_clone = verity_file
            .get_backing_memory(fio::VmoFlags::READ | fio::VmoFlags::PRIVATE_CLONE)
            .await
            .expect("get_backing_memory RO clone FIDL")
            .map_err(Status::err_from_raw)
            .expect("get_backing_memory RO clone");
        drop(ro_clone);

        let rw_clone = verity_file
            .get_backing_memory(
                fio::VmoFlags::READ | fio::VmoFlags::WRITE | fio::VmoFlags::PRIVATE_CLONE,
            )
            .await
            .expect("get_backing_memory RW clone FIDL")
            .map_err(Status::err_from_raw)
            .expect("get_backing_memory RW clone");
        fasync::unblock(move || {
            rw_clone.write(b"cow!", 0).expect("write to CoW clone");
        })
        .await;

        // Extended attributes (`Create`, `Replace`, `list`, `get`, `remove`) and
        // `update_attributes`.
        verity_file
            .set_extended_attribute(
                b"user.k",
                fio::ExtendedAttributeValue::Bytes(b"v1".to_vec()),
                fio::SetExtendedAttributeMode::Create,
            )
            .await
            .expect("set_xattr Create FIDL")
            .expect("set_xattr Create");
        verity_file
            .set_extended_attribute(
                b"user.k",
                fio::ExtendedAttributeValue::Bytes(b"v2".to_vec()),
                fio::SetExtendedAttributeMode::Replace,
            )
            .await
            .expect("set_xattr Replace FIDL")
            .expect("set_xattr Replace");
        let (xattr_iter, xattr_server) = create_proxy::<fio::ExtendedAttributeIteratorMarker>();
        verity_file.list_extended_attributes(xattr_server).expect("list_xattrs FIDL");
        let (chunk, last) = xattr_iter.get_next().await.expect("get_next FIDL").expect("get_next");
        assert!(last);
        assert_eq!(chunk, vec![b"user.k".to_vec()]);
        assert_eq!(
            verity_file
                .get_extended_attribute(b"user.k")
                .await
                .expect("get_xattr FIDL")
                .expect("get_xattr"),
            fio::ExtendedAttributeValue::Bytes(b"v2".to_vec())
        );
        verity_file
            .remove_extended_attribute(b"user.k")
            .await
            .expect("remove_xattr FIDL")
            .expect("remove_xattr");
        assert_eq!(
            verity_file
                .get_extended_attribute(b"user.k")
                .await
                .expect("get_xattr removed FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::NOT_FOUND)
        );

        verity_file
            .update_attributes(&fio::MutableNodeAttributes::default())
            .await
            .expect("empty update_attributes FIDL")
            .expect("empty update_attributes");
        assert_eq!(
            verity_file
                .update_attributes(&fio::MutableNodeAttributes {
                    encryption_policy: Some(fio::FscryptPolicy {
                        key_identifier: Some([1u8; 16]),
                        flags: Some(fio::FscryptPolicyFlags::empty()),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .await
                .expect("encryption_policy update_attributes FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::BAD_PATH)
        );
        assert_eq!(
            verity_file
                .enable_verity(&fio::VerificationOptions {
                    hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                    salt: Some(vec![]),
                    ..Default::default()
                })
                .await
                .expect("re-enable_verity FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::ALREADY_EXISTS)
        );

        // `LinkInto` normal and `REPLACE_EXISTING`, plus `NOT_FOUND` once unlinked.
        let other = open_file_checked(
            &root,
            "existing",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        close_file_checked(other).await;

        let token1 = root.get_token().await.expect("get_token FIDL").expect("get_token");
        verity_file
            .link_into(zx::Event::from(token1), "linked_new", &fio::LinkIntoOptions::default())
            .await
            .expect("link_into FIDL")
            .map_err(Status::err_from_raw)
            .expect("link_into");

        let token2 = root.get_token().await.expect("get_token FIDL").expect("get_token");
        verity_file
            .link_into(
                zx::Event::from(token2),
                "existing",
                &fio::LinkIntoOptions {
                    flags: Some(fio::LinkIntoFlags::REPLACE_EXISTING),
                    ..Default::default()
                },
            )
            .await
            .expect("link_into replace FIDL")
            .map_err(Status::err_from_raw)
            .expect("link_into replace");

        let token_bad = root.get_token().await.expect("get_token FIDL").expect("get_token");
        assert_eq!(
            verity_file
                .link_into(
                    zx::Event::from(token_bad),
                    "unknown_flags",
                    &fio::LinkIntoOptions {
                        flags: Some(fio::LinkIntoFlags::from_bits_retain(1 << 31)),
                        ..Default::default()
                    },
                )
                .await
                .expect("link_into bad flags FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::INVALID_ARGS)
        );

        // Hold a `READ` child VMO across unlinking all directory entries and closing the FIDL
        // connection: `VMO_ZERO_CHILDREN` must keep the `FxFsVerityFile` alive and readable until
        // the child VMO drops.
        let child_vmo = verity_file
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory READ FIDL")
            .map_err(Status::err_from_raw)
            .expect("get_backing_memory READ");

        for name in ["verity_target", "linked_new", "existing"] {
            root.unlink(name, &fio::UnlinkOptions::default())
                .await
                .expect("unlink FIDL")
                .expect("unlink");
        }
        volume.dirent_cache().clear();

        let token3 = root.get_token().await.expect("get_token FIDL").expect("get_token");
        assert_eq!(
            verity_file
                .link_into(
                    zx::Event::from(token3),
                    "after_unlink",
                    &fio::LinkIntoOptions::default()
                )
                .await
                .expect("link_into after unlink FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::NOT_FOUND)
        );

        close_file_checked(verity_file).await;
        assert!(
            volume.cache().get(object_id).is_some(),
            "child_vmo must keep unlinked FxFsVerityFile alive until VMO_ZERO_CHILDREN"
        );

        let (child_vmo, read_while_unlinked) = fasync::unblock(move || {
            let mut buf = vec![0u8; 8192];
            child_vmo.read(&mut buf, 0).expect("read child_vmo after unlink + close");
            (child_vmo, buf)
        })
        .await;
        assert_eq!(read_while_unlinked, payload);
        drop(child_vmo);

        while volume.cache().get(object_id).is_some() {
            fasync::Timer::new(Duration::from_millis(5)).await;
        }

        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_verity_file_empty_immutability_attributes_and_unnamed_temporary() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        // 1. Zero-byte verified file: `NO_MAPPER_KEY` VMO creation, empty read, and `Drop` without
        // driver-pager registration.
        let empty = open_file_checked(
            &root,
            "empty_verity",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let (_, empty_attrs) = empty
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let empty_id = empty_attrs.id.expect("empty object id");
        close_file_checked(empty).await;
        volume.dirent_cache().clear();

        let empty_handle = ObjectStore::open_object(&volume, empty_id, HandleOptions::default())
            .await
            .expect("open_object empty");
        empty_handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1, 2]),
                ..Default::default()
            })
            .await
            .expect("enable_verity empty");
        let GetResult::Placeholder(empty_placeholder) =
            volume.cache().get_or_reserve(empty_id).await
        else {
            panic!("expected empty cache slot to be free");
        };
        let empty_node =
            FxFsVerityFile::open(empty_handle).await.expect("FxFsVerityFile::open empty");
        assert_eq!(empty_node.mapper_key, NO_MAPPER_KEY);
        assert_eq!(empty_node.size, 0);
        empty_placeholder.commit(&(empty_node.clone() as Arc<dyn FxNode>));

        let (empty_proxy, server_end) = create_proxy::<fio::FileMarker>();
        let rw_flags = fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE;
        let opened_empty = empty_node.clone().into_opened_node().expect("into_opened_node empty");
        rw_flags
            .to_object_request(server_end)
            .handle_async(async |object_request| {
                FxFsVerityFile::create_connection_async(
                    opened_empty,
                    volume.scope().clone(),
                    rw_flags,
                    object_request,
                )
                .await
            })
            .await;

        assert_eq!(
            empty_proxy.read(16).await.expect("read empty FIDL").map_err(Status::err_from_raw),
            Ok(vec![])
        );

        // 2. Write, `resize`, and `allocate` must all fail with `ACCESS_DENIED` even on a
        // `PERM_WRITABLE` connection.
        assert_eq!(
            empty_proxy.write(&[1, 2, 3]).await.expect("write FIDL").map_err(Status::err_from_raw),
            Err(Status::ACCESS_DENIED)
        );
        assert_eq!(
            empty_proxy.resize(0).await.expect("resize FIDL").map_err(Status::err_from_raw),
            Err(Status::ACCESS_DENIED)
        );
        assert_eq!(
            empty_proxy
                .allocate(0, 4096, fio::AllocateMode::empty())
                .await
                .expect("allocate FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::ACCESS_DENIED)
        );

        // 3. Non-empty `update_attributes` commits: timestamp-only updates borrow metadata space
        // even when free space is exhausted, while non-timestamp updates require free space and
        // commit once space is available.
        let free_space_hold = fixture.fs().allocator().reserve_with(None, |limit| limit);
        empty_proxy
            .update_attributes(&fio::MutableNodeAttributes {
                modification_time: Some(123_456_789),
                ..Default::default()
            })
            .await
            .expect("timestamp update_attributes FIDL")
            .map_err(Status::err_from_raw)
            .expect("timestamp update_attributes should borrow space on full volume");
        assert_eq!(
            empty_proxy
                .update_attributes(&fio::MutableNodeAttributes {
                    mode: Some(0o100444),
                    ..Default::default()
                })
                .await
                .expect("mode update_attributes full FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::NO_SPACE)
        );
        drop(free_space_hold);

        empty_proxy
            .update_attributes(&fio::MutableNodeAttributes {
                mode: Some(0o100444),
                ..Default::default()
            })
            .await
            .expect("mode update_attributes FIDL")
            .map_err(Status::err_from_raw)
            .expect("mode update_attributes");

        let (mutable_attrs, _) = empty_proxy
            .get_attributes(
                fio::NodeAttributesQuery::MODIFICATION_TIME | fio::NodeAttributesQuery::MODE,
            )
            .await
            .expect("get_attributes updated FIDL")
            .expect("get_attributes updated");
        assert_eq!(mutable_attrs.modification_time, Some(123_456_789));
        assert_eq!(mutable_attrs.mode, Some(0o100444));

        drop(empty_node);
        close_file_checked(empty_proxy).await;
        assert!(volume.cache().get(empty_id).is_none());

        // 4. `mark_as_unnamed_temporary` followed by `link_into` clears the temporary graveyard
        // bits and prevents tombstoning on close.
        let store = volume.store();
        let root_dir = fixture.volume().root_dir();
        let keys = lock_keys![LockKey::object(store.store_object_id(), root_dir.object_id())];
        let mut transaction =
            store.new_transaction(keys, Options::default()).await.expect("new_transaction");
        let temp_handle = root_dir
            .directory()
            .create_child_unnamed_temporary_file(&mut transaction)
            .await
            .expect("create_child_unnamed_temporary_file");
        transaction.commit().await.expect("commit");
        let temp_id = temp_handle.object_id();

        let temp_payload = vec![0x7Bu8; 4096];
        let mut write_buf = temp_handle.allocate_buffer(temp_payload.len()).await;
        write_buf.as_mut_ptr_slice().copy_from_slice(&temp_payload);
        temp_handle
            .write_or_append(Some(0), write_buf.as_ref())
            .await
            .expect("write unnamed temporary");
        drop(write_buf);
        temp_handle
            .enable_verity(fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![9, 9]),
                ..Default::default()
            })
            .await
            .expect("enable_verity unnamed temporary");

        let GetResult::Placeholder(temp_placeholder) = volume.cache().get_or_reserve(temp_id).await
        else {
            panic!("expected temp cache slot to be free");
        };
        let temp_node =
            FxFsVerityFile::open(temp_handle).await.expect("FxFsVerityFile::open unnamed temp");
        temp_placeholder.commit(&(temp_node.clone() as Arc<dyn FxNode>));
        let opened_temp = temp_node.clone().into_opened_node().expect("into_opened_node temp");
        temp_node.mark_as_unnamed_temporary();
        assert_eq!(
            temp_node.open_count.load(Ordering::Relaxed) & IS_UNNAMED_TEMPORARY,
            IS_UNNAMED_TEMPORARY
        );

        let (temp_proxy, server_end) = create_proxy::<fio::FileMarker>();
        rw_flags
            .to_object_request(server_end)
            .handle_async(async |object_request| {
                FxFsVerityFile::create_connection_async(
                    opened_temp,
                    volume.scope().clone(),
                    rw_flags,
                    object_request,
                )
                .await
            })
            .await;

        let token = root.get_token().await.expect("get_token FIDL").expect("get_token");
        temp_proxy
            .link_into(zx::Event::from(token), "linked_temp", &fio::LinkIntoOptions::default())
            .await
            .expect("link_into temp FIDL")
            .map_err(Status::err_from_raw)
            .expect("link_into temp");
        assert_eq!(temp_node.open_count.load(Ordering::Relaxed) & IS_UNNAMED_TEMPORARY, 0);

        drop(temp_node);
        close_file_checked(temp_proxy).await;
        assert!(volume.cache().get(temp_id).is_none());

        let reopened = open_file_checked(
            &root,
            "linked_temp",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let read_back = reopened
            .read(temp_payload.len() as u64)
            .await
            .expect("read linked_temp FIDL")
            .map_err(Status::err_from_raw)
            .expect("read linked_temp");
        assert_eq!(read_back, temp_payload);
        close_file_checked(reopened).await;

        drop(root_dir);
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_verity_close_drops_zero_children_watch_for_inline_purge() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();
        let store = volume.store();
        let store_id = store.store_object_id();
        let payload = vec![0x5Au8; 64 * 1024];

        // Park the graveyard reaper on a placeholder object so any unlink that defers to the
        // graveyard cannot reclaim space asynchronously before we check `used_bytes`.
        let blocker = open_file_checked(
            &root,
            "blocker",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let (_, blocker_attrs) =
            blocker.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
        let blocker_oid = blocker_attrs.id.unwrap();
        let blocker_guard = fixture.fs().truncate_guard(store_id, blocker_oid).await;
        fixture.fs().graveyard().queue_trim(store_id, blocker_oid);

        let file = open_file_checked(
            &root,
            "verity_mapped",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let mut offset = 0;
        while offset < payload.len() {
            let end = (offset + fio::MAX_BUF as usize).min(payload.len());
            let written = file
                .write(&payload[offset..end])
                .await
                .expect("write FIDL")
                .map_err(Status::err_from_raw)
                .expect("write failed");
            offset += written as usize;
        }
        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        })
        .await
        .expect("enable_verity FIDL")
        .map_err(Status::err_from_raw)
        .expect("enable_verity failed");
        let (_, attrs) = file.get_attributes(fio::NodeAttributesQuery::ID).await.unwrap().unwrap();
        let oid = attrs.id.unwrap();
        close_file_checked(file).await;

        // Evict the cached `FxFile` and open the object directly as an `FxFsVerityFile`.
        volume.clear_caches();
        let handle = ObjectStore::open_object(&volume, oid, HandleOptions::default())
            .await
            .expect("open_object failed");
        let GetResult::Placeholder(placeholder) = volume.cache().get_or_reserve(oid).await else {
            panic!("expected cache slot to be free");
        };
        let verity_node = FxFsVerityFile::open(handle).await.expect("FxFsVerityFile::open failed");
        placeholder.commit(&(verity_node.clone() as Arc<dyn FxNode>));
        let opened = verity_node.clone().into_opened_node().expect("into_opened_node failed");

        let (verity_proxy, server_end) = create_proxy::<fio::FileMarker>();
        let flags = fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE;
        flags
            .to_object_request(server_end)
            .handle_async(async |object_request| {
                FxFsVerityFile::create_connection_async(
                    opened,
                    volume.scope().clone(),
                    flags,
                    object_request,
                )
                .await
            })
            .await;

        let vmo = verity_proxy
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory FIDL")
            .map_err(Status::err_from_raw)
            .expect("get_backing_memory failed");

        // Transfer the connection's open count to a direct `Node::close` call so `drop(vmo)` and
        // `Node::close` run back-to-back without yielding to the async executor.
        verity_node.open_count_add_one();
        close_file_checked(verity_proxy).await;
        assert_eq!(verity_node.open_count.load(Ordering::Relaxed) & MAX_OPEN_COUNT, 2);

        drop(vmo);
        vfs::node::Node::close(verity_node.clone());
        assert_eq!(verity_node.open_count.load(Ordering::Relaxed) & MAX_OPEN_COUNT, 0);
        drop(verity_node);

        let (_, info_before) = root.query_filesystem().await.unwrap();
        let used_before = info_before.unwrap().used_bytes;
        root.unlink("verity_mapped", &fio::UnlinkOptions::default())
            .await
            .expect("unlink FIDL")
            .map_err(Status::err_from_raw)
            .expect("unlink failed");

        assert_eq!(store.graveyard_entry(oid).await.unwrap(), None);
        let (_, info_after) = root.query_filesystem().await.unwrap();
        let used_after = info_after.unwrap().used_bytes;
        assert!(
            used_before.saturating_sub(used_after) >= payload.len() as u64,
            "expected inline purge of verity file (before={used_before}, after={used_after})"
        );

        drop(blocker_guard);
        close_file_checked(blocker).await;
        drop(volume);
        fixture.close().await;
    }
}
