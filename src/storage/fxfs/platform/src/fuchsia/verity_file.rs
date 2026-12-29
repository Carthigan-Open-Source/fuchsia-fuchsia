// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::driver_pager::DriverPagerImpl;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::file::{
    PROPS_ATTRIBUTES, fscrypt_policy, link_file_into, validate_link_into_args,
};
use crate::fuchsia::node::{FxNode, OpenedNode, TryOpenFileResult};
use crate::fuchsia::pager::{
    MarkDirtyRange, PageInRange, PagerBacked, PagerPacketReceiverRegistration, create_child_vmo,
};
use crate::fuchsia::volume::{FxVolume, PurgeAction};
use anyhow::Error;
use event_listener::Event;
use fidl_fuchsia_io as fio;
use fxfs::errors::FxfsError;
use fxfs::filesystem::{Filesystem, SyncOptions};
use fxfs::object_handle::{ObjectHandle as _, ReadObjectHandle};
use fxfs::object_store::data_object_handle::FsverityDriverInfo;
use fxfs::object_store::transaction::ReservationOptions;
use fxfs::object_store::{
    AttributeId, DataObjectHandle, HandleOptions, LocalHandleOwner, ObjectDescriptor, ObjectStore,
    StoreObjectHandle, Timestamp,
};
use fxfs_macros::ToWeakNode;
use std::collections::hash_map::Entry as HashEntry;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use storage_device::buffer;
use vfs::directory::entry::{EntryInfo, GetEntryInfo};
use vfs::directory::entry_container::MutableDirectory;
use vfs::execution_scope::ExecutionScope;
use vfs::file::{
    FidlIoConnection, File, FileIo, FileOptions, GetVmo, ReplacementConnection, StreamIoConnection,
    SyncMode,
};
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

/// Registers a verified file's extents with the filesystem's [`DriverPagerImpl`], returning
/// `Ok(Some((mapper_key, vmo)))` if driver paging is supported for this file, `Ok(None)` if a
/// driver pager is present but this file's format or size exceeds driver-pager support (allowing
/// callers to fall back to in-process verification), or `Err(FxfsError::NotSupported)` when the
/// filesystem has no driver pager at all.
///
/// For 0-byte verified files, returns a read-only zero-size VMO with [`NO_MAPPER_KEY`].
pub(crate) async fn try_register_verity_with_driver_pager(
    fs: &dyn Filesystem,
    size: u64,
    driver_info: Option<&FsverityDriverInfo>,
) -> Result<Option<(u64, zx::Vmo)>, Error> {
    if size == 0 {
        let vmo = zx::Vmo::create(0)?;
        let vmo = vmo.replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)?;
        return Ok(Some((NO_MAPPER_KEY, vmo)));
    }
    let driver_pager = DriverPagerImpl::from_filesystem(fs).ok_or(FxfsError::NotSupported)?;
    let Some(info) = driver_info else {
        return Ok(None);
    };
    driver_pager.register_fsverity_file(info).await
}

/// Extracts [`FsverityDriverInfo`] from a verified `handle` and attempts to register it with the
/// filesystem's [`DriverPagerImpl`].
///
/// Returns `Ok(None)` if a driver pager is present but the file exceeds driver-pager limits, and
/// `Err(FxfsError::NotSupported)` when the filesystem has no driver pager.
pub(crate) async fn try_register_verity_handle<O: LocalHandleOwner>(
    handle: &DataObjectHandle<O>,
) -> Result<Option<(u64, zx::Vmo, u64)>, Error> {
    debug_assert!(handle.is_verified_file());
    let size = handle.get_size();
    let driver_info = if size == 0 { None } else { handle.fsverity_driver_info().await? };
    Ok(try_register_verity_with_driver_pager(
        handle.store().filesystem().as_ref(),
        size,
        driver_info.as_ref(),
    )
    .await?
    .map(|(mapper_key, vmo)| (mapper_key, vmo, size)))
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
pub(crate) async fn get_or_load_verity_descriptor<O, T>(
    handle: &StoreObjectHandle<O>,
    cache: &OnceLock<T>,
) -> Result<Option<(fio::VerificationOptions, Vec<u8>)>, Error>
where
    O: LocalHandleOwner,
    T: std::borrow::Borrow<(fio::VerificationOptions, Box<[u8]>)>
        + From<(fio::VerificationOptions, Box<[u8]>)>,
{
    if let Some(cached) = cache.get() {
        let (options, root_hash) = cached.borrow();
        return Ok(Some((options.clone(), root_hash.to_vec())));
    }
    let data_handle =
        ObjectStore::open_object(handle.owner(), handle.object_id(), HandleOptions::default())
            .await?;
    let Some((options, root_hash)) = data_handle.get_descriptor().await? else {
        return Ok(None);
    };
    let _ = cache.set((options.clone(), root_hash.clone().into_boxed_slice()).into());
    Ok(Some((options, root_hash)))
}

/// Driver-pager registration state lazily initialized when a verified file is opened for I/O.
struct DriverPagerBacking {
    mapper_key: u64,
    vmo: zx::Vmo,
    pager_packet_receiver_registration: OnceLock<PagerPacketReceiverRegistration<FxFsVerityFile>>,
}

/// Compact read-only file node for fsverity-enabled files paged directly by the block mapping
/// driver.
///
/// Unlike [`crate::fuchsia::file::FxFile`], `FxFsVerityFile` omits `PagedObjectHandle` dirty-page
/// and flush tracking, drops `DataObjectHandle`, and avoids creating an Fxfs pager VMO.
///
/// Driver-pager registration is deferred until a non-node connection is opened so metadata-only
/// operations (`PROTOCOL_NODE`, directory lookups, renames, unlinks) succeed on locked fscrypt
/// files and on volumes without a driver pager.
#[derive(ToWeakNode)]
pub struct FxFsVerityFile {
    handle: StoreObjectHandle<FxVolume>,
    backing: OnceLock<Box<DriverPagerBacking>>,
    open_count: AtomicUsize,
    size: u64,
    /// Number of 4 KiB blocks in `FsverityMetadata::F2fs(0..end)` (`0` for empty files or nodes
    /// constructed with pre-registered `backing`), avoiding a second `ObjectStore::open_object`
    /// during lazy driver-pager registration.
    metadata_blocks: u32,
    descriptor: OnceLock<Box<(fio::VerificationOptions, Box<[u8]>)>>,
}

// Verified files (such as APKs and shared libraries) can remain cached in `DirentCache` in large
// numbers; keep the per-file footprint compact.
static_assertions::const_assert!(size_of::<FxFsVerityFile>() <= 88);

impl FxFsVerityFile {
    /// Opens a verified [`DataObjectHandle`] as a lazily-registered [`FxFsVerityFile`].
    pub fn open(handle: DataObjectHandle<FxVolume>) -> Arc<Self> {
        debug_assert!(handle.is_verified_file());
        let size = handle.get_size();
        let metadata_blocks = handle.fsverity_f2fs_metadata_blocks().unwrap_or(0);
        Arc::new(Self {
            handle: handle.into_store_object_handle(),
            backing: OnceLock::new(),
            open_count: AtomicUsize::new(0),
            size,
            metadata_blocks,
            descriptor: OnceLock::new(),
        })
    }

    /// Creates a driver-paged [`FxFsVerityFile`] from precomputed [`FsverityDriverInfo`] before
    /// committing `enable_verity` on an open `FxFile`, returning `Ok(None)` if a driver pager is
    /// present but this file exceeds driver-pager support (so the caller can fall back to the
    /// existing verified `FxFile`).
    pub async fn open_with_driver_info(
        owner: Arc<FxVolume>,
        object_id: u64,
        size: u64,
        driver_info: Option<FsverityDriverInfo>,
    ) -> Result<Option<Arc<Self>>, Error> {
        let Some((mapper_key, vmo)) = try_register_verity_with_driver_pager(
            owner.store().filesystem().as_ref(),
            size,
            driver_info.as_ref(),
        )
        .await?
        else {
            return Ok(None);
        };
        let backing = OnceLock::from(Box::new(DriverPagerBacking {
            mapper_key,
            vmo,
            pager_packet_receiver_registration: OnceLock::new(),
        }));
        let store_handle =
            StoreObjectHandle::new(owner, object_id, HandleOptions::default(), false);
        Ok(Some(Arc::new(Self {
            handle: store_handle,
            backing,
            open_count: AtomicUsize::new(0),
            size,
            metadata_blocks: 0,
            descriptor: OnceLock::new(),
        })))
    }

    /// Ensures this file's extents are registered with the driver pager.
    ///
    /// Concurrent cold opens coalesce via `FxVolume::verity_registrations` so only one caller
    /// unwraps keys, scans extents, and registers with the driver pager.
    ///
    /// Returns [`FxfsError::NoKey`] for locked fscrypt files and [`FxfsError::NotSupported`] when
    /// no driver pager is available or the file cannot be driver-paged.
    pub(crate) async fn ensure_registered(&self) -> Result<(), Error> {
        loop {
            if self.backing.get().is_some() {
                return Ok(());
            }
            let wait_listener = {
                let mut in_flight = self.handle.owner().verity_registrations().lock();
                if self.backing.get().is_some() {
                    return Ok(());
                }
                match in_flight.entry(self.object_id()) {
                    HashEntry::Occupied(entry) => Some(entry.get().listen()),
                    HashEntry::Vacant(entry) => {
                        entry.insert(Arc::new(Event::new()));
                        None
                    }
                }
            };
            if let Some(listener) = wait_listener {
                listener.await;
                continue;
            }

            let _guard = scopeguard::guard((), |()| {
                let event =
                    self.handle.owner().verity_registrations().lock().remove(&self.object_id());
                if let Some(event) = event {
                    event.notify(usize::MAX);
                }
            });

            let (mapper_key, vmo) = if self.size == 0 {
                try_register_verity_with_driver_pager(
                    self.handle.store().filesystem().as_ref(),
                    0,
                    None,
                )
                .await?
                .ok_or(FxfsError::NotSupported)?
            } else {
                let metadata_size =
                    u64::from(self.metadata_blocks) * self.handle.block_size().get();
                let driver_info = self
                    .handle
                    .collect_fsverity_driver_info(AttributeId::DATA, self.size, metadata_size, None)
                    .await?;
                try_register_verity_with_driver_pager(
                    self.handle.store().filesystem().as_ref(),
                    self.size,
                    driver_info.as_ref(),
                )
                .await?
                .ok_or(FxfsError::NotSupported)?
            };
            if let Err(loser) = self.backing.set(Box::new(DriverPagerBacking {
                mapper_key,
                vmo,
                pager_packet_receiver_registration: OnceLock::new(),
            })) {
                // Another concurrent opener won the registration race; release our duplicate
                // mapping.
                unregister_verity_from_driver_pager(
                    self.handle.store().filesystem().as_ref(),
                    loser.mapper_key,
                );
            }
            return Ok(());
        }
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
        if flags.is_node() {
            return object_request
                .create_connection::<FidlIoConnection<_>, _>(scope, this.take(), flags)
                .await;
        }
        match this.ensure_registered().await {
            Ok(()) => {
                Self::record_open(&this);
                object_request
                    .create_connection::<StreamIoConnection<_>, _>(scope, this.take(), flags)
                    .await
            }
            Err(e)
                if matches!(e.root_cause().downcast_ref::<FxfsError>(), Some(FxfsError::NoKey)) =>
            {
                // Keep metadata-only `File` opens working when the fscrypt wrapping key is locked.
                // Data reads over this connection return `ACCESS_DENIED` rather than serving reads
                // over FIDL; clients must reopen after unlocking.
                object_request
                    .create_connection::<FidlIoConnection<_>, _>(scope, this.take(), flags)
                    .await
            }
            Err(e) => Err(map_to_status(e)),
        }
    }

    /// Creates a [`ReplacementConnection`] to switch an active `FxFile` connection over to `this`.
    pub fn replacement_connection(this: OpenedNode<Self>) -> ReplacementConnection {
        Self::record_open(&this);
        StreamIoConnection::replacement(this.take())
    }

    /// If this instance has not been tombstoned, returns an [`OpenedNode`] holding one open count.
    pub fn into_opened_node(self: Arc<Self>) -> Option<OpenedNode<Self>> {
        self.increment_open_count().then(|| OpenedNode(self))
    }

    /// Marks a newly switched verity node (holding at least one open count) as an unnamed
    /// temporary file inherited from `FxFile`.
    pub fn mark_as_unnamed_temporary(&self) {
        let old = self.open_count.fetch_or(IS_UNNAMED_TEMPORARY, Ordering::AcqRel);
        assert!(old & IS_UNNAMED_TEMPORARY == 0);
        assert!(old & MAX_OPEN_COUNT > 0);
    }

    pub(crate) fn is_purged(&self) -> bool {
        self.open_count.load(Ordering::Acquire) & TO_BE_PURGED != 0
    }

    #[must_use]
    fn increment_open_count(&self) -> bool {
        self.open_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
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
        if let Some(backing) = self.backing.get() {
            unregister_verity_from_driver_pager(
                self.handle.store().filesystem().as_ref(),
                backing.mapper_key,
            );
        }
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
        let old = self.open_count.fetch_sub(1, Ordering::AcqRel);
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
        if let Some(registration) =
            self.backing.get().and_then(|backing| backing.pager_packet_receiver_registration.get())
        {
            registration.stop_watching_for_zero_children();
        }
    }

    fn mark_to_be_purged(self: Arc<Self>) -> PurgeAction {
        let old = self.open_count.fetch_or(TO_BE_PURGED, Ordering::AcqRel);
        assert!(old & TO_BE_PURGED == 0);
        if old & MAX_OPEN_COUNT == 0 { PurgeAction::PurgeNow } else { PurgeAction::Defer }
    }

    fn backing_vmo(&self) -> Option<&zx::Vmo> {
        self.backing.get().map(|backing| &backing.vmo)
    }

    fn open_as_file(self: Arc<Self>) -> TryOpenFileResult {
        match self.into_opened_node() {
            Some(opened) => TryOpenFileResult::Opened(opened.into_dyn()),
            None => TryOpenFileResult::NotOpenable,
        }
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
        if self.open_count.load(Ordering::Acquire) & MAX_OPEN_COUNT == 1 {
            if let Some(registration) = self
                .backing
                .get()
                .and_then(|backing| backing.pager_packet_receiver_registration.get())
            {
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
            let state = self.open_count.load(Ordering::Acquire);
            let is_unnamed_temporary = state & IS_UNNAMED_TEMPORARY == IS_UNNAMED_TEMPORARY;
            if !is_unnamed_temporary && (state & TO_BE_PURGED != 0) {
                return Err(Status::NOT_FOUND);
            }
            Ok((is_unnamed_temporary, move || {
                if is_unnamed_temporary {
                    let old = self.open_count.fetch_and(!IS_UNNAMED_TEMPORARY, Ordering::AcqRel);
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
        if self.backing.get().is_none() {
            return Err(Status::ACCESS_DENIED);
        }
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

// Used only when `create_connection_async` falls back to `FidlIoConnection` (for `PROTOCOL_NODE`
// opens or locked fscrypt files). We intentionally do not serve verified reads over FIDL (even if
// the key is later unlocked); clients must reopen the file after unlocking.
impl FileIo for FxFsVerityFile {
    async fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<u64, Status> {
        Err(Status::ACCESS_DENIED)
    }

    async fn write_at(&self, _offset: u64, _content: &[u8]) -> Result<u64, Status> {
        Err(Status::ACCESS_DENIED)
    }

    async fn append(&self, _content: &[u8]) -> Result<(u64, u64), Status> {
        Err(Status::ACCESS_DENIED)
    }
}

impl PagerBacked for FxFsVerityFile {
    fn try_keep_open(self: Arc<Self>) -> Result<OpenedNode<Self>, Arc<Self>> {
        if self
            .open_count
            .try_update(Ordering::AcqRel, Ordering::Acquire, |old| {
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
        self.backing
            .get()
            .expect("verity backing must be registered before PagerBacked::pager_packet_receiver_registration")
            .pager_packet_receiver_registration
            .get_or_init(|| {
                // Registering with the Fxfs pager port is deferred until `get_backing_memory`
                // actually needs `VMO_ZERO_CHILDREN` notifications. `get_backing_memory` runs on a
                // live connection holding an open count, and `FxVolume::get_or_load_node` inserts
                // the node into `NodeCache` before returning any `OpenedNode` (removing it only in
                // `Drop`), so recovering `Arc<Self>` from `NodeCache` avoids `Arc::new_cyclic` on
                // every open.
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
        &self.backing.get().expect("verity backing must be registered before PagerBacked::vmo").vmo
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
        &self.backing.get().expect("verity backing must be registered before GetVmo::get_vmo").vmo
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
    use crate::fuchsia::dirent_cache::DirentCacheKey;
    use crate::fuchsia::file::{FlushType, FxFile};
    use crate::fuchsia::node::{FxNode, GetResult};
    use crate::fuchsia::pager::PagerBacked as _;
    use crate::fuchsia::testing::{
        Hooks, TestFixture, TestFixtureOptions, close_file_checked, open_file, open_file_checked,
    };
    use anyhow::anyhow;
    use fidl::endpoints::create_proxy;
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use futures::future::join_all;
    use fxfs::errors::FxfsError;
    use fxfs::object_handle::{ObjectHandle, WriteObjectHandle};
    use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
    use fxfs::object_store::{HandleOptions, ObjectStore};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use vfs::ToObjectRequest;
    use vfs::file::File as _;
    use zx::Status;

    #[fuchsia::test(threads = 2)]
    async fn test_fxfile_to_verity_file_transition_and_lifecycle() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();
        let root_id = fixture.volume().root_dir().object_id();

        let file = open_file_checked(
            &root,
            "foo",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload = vec![0x5Au8; 8192];
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");

        let (_, immutable_attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = immutable_attrs.id.expect("object id");

        let weak_fxfile = Arc::downgrade(
            &volume
                .cache()
                .get(object_id)
                .unwrap()
                .into_any()
                .downcast::<FxFile>()
                .expect("expected FxFile in NodeCache before enable_verity"),
        );
        assert!(volume.dirent_cache().lookup(&(root_id, "foo", false)).is_some());

        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        })
        .await
        .expect("enable_verity FIDL")
        .expect("enable_verity");

        // `enable_verity` must immediately drop `FxFile` by replacing the active VFS connection,
        // replace `NodeCache` with `FxFsVerityFile`, and evict `DirentCache` while keeping `file`
        // open against `FxFsVerityFile`.
        assert!(
            weak_fxfile.upgrade().is_none(),
            "FxFile must be closed and dropped immediately when VFS replaces the connection",
        );
        assert!(volume.dirent_cache().lookup(&(root_id, "foo", false)).is_none());
        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());
        let pre_verity_read = file
            .read_at(payload.len() as u64, 0)
            .await
            .expect("read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("read_at on pre-verity handle");
        assert_eq!(pre_verity_read, payload);
        let file2 = open_file_checked(
            &root,
            "foo",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());
        assert!(
            volume
                .dirent_cache()
                .lookup(&(root_id, "foo", false))
                .expect("expected FxFsVerityFile in DirentCache")
                .into_any()
                .is::<FxFsVerityFile>()
        );

        close_file_checked(file2).await;
        volume.dirent_cache().clear();
        assert!(
            volume.cache().get(object_id).is_some(),
            "open pre-verity FxFile must keep replacement FxFsVerityFile pinned in NodeCache"
        );
        close_file_checked(file).await;
        assert!(volume.cache().get(object_id).is_none());

        // Reopening once all pre-verity handles have closed must construct `FxFsVerityFile` and
        // allow caching it in `DirentCache`.
        let verity_file = open_file_checked(
            &root,
            "foo",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());
        assert!(
            volume
                .dirent_cache()
                .lookup(&(root_id, "foo", false))
                .expect("expected FxFsVerityFile in DirentCache")
                .into_any()
                .is::<FxFsVerityFile>()
        );

        let opened_by_id = volume.open_file_by_id(object_id).await.expect("open_file_by_id");
        assert!(opened_by_id.is::<FxFsVerityFile>());
        drop(opened_by_id);

        // Querying `OPTIONS | ROOT_HASH` twice exercises lazy loading and `OnceLock` caching.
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
            assert_eq!(verity_attrs.options.and_then(|o| o.salt), Some(vec![1, 2, 3, 4]));
            assert_eq!(verity_attrs.root_hash.as_ref().map(Vec::len), Some(32));
        }

        // Hard-linking and unlinking while open must preserve `FxFile` link_count semantics.
        let dst_token = root.get_token().await.expect("get_token FIDL").expect("get_token");
        Status::ok(root.link("foo", dst_token.into(), "bar").await.expect("link FIDL"))
            .expect("link");

        let (_, attrs) = verity_file
            .get_attributes(fio::NodeAttributesQuery::LINK_COUNT)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        assert_eq!(attrs.link_count, Some(2));

        root.unlink("foo", &fio::UnlinkOptions::default())
            .await
            .expect("unlink foo FIDL")
            .expect("unlink foo");
        root.unlink("bar", &fio::UnlinkOptions::default())
            .await
            .expect("unlink bar FIDL")
            .expect("unlink bar");

        let (_, attrs_unlinked) = verity_file
            .get_attributes(fio::NodeAttributesQuery::LINK_COUNT)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        assert_eq!(attrs_unlinked.link_count, Some(0));

        let read_back = verity_file
            .read(payload.len() as u64)
            .await
            .expect("read FIDL")
            .map_err(Status::err_from_raw)
            .expect("read unlinked verity file");
        assert_eq!(read_back, payload);

        close_file_checked(verity_file).await;
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_enable_verity_rejects_mapped_file_and_supports_empty_file() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let file = open_file_checked(
            &root,
            "mapped",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file.write(&vec![0xA5u8; 4096])
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");

        let child_vmo = file
            .get_backing_memory(fio::VmoFlags::READ)
            .await
            .expect("get_backing_memory FIDL")
            .map_err(Status::err_from_raw)
            .expect("get_backing_memory");

        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![5, 6, 7, 8]),
            ..Default::default()
        };

        assert_eq!(
            file.enable_verity(&verity_options)
                .await
                .expect("enable_verity FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::UNAVAILABLE)
        );

        drop(child_vmo);

        // Having a second open connection (with no active child VMO) must still allow
        // `enable_verity` to succeed. The stale connection must reject `get_backing_memory` with
        // `BAD_STATE`, report `ALREADY_EXISTS` on `enable_verity`, and allow `clone` without
        // panicking.
        let second_open = open_file_checked(
            &root,
            "mapped",
            fio::PERM_READABLE | fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file.enable_verity(&verity_options)
            .await
            .expect("enable_verity FIDL")
            .map_err(Status::err_from_raw)
            .expect("enable_verity with second unmapped connection");

        assert_eq!(
            second_open
                .get_backing_memory(fio::VmoFlags::READ)
                .await
                .expect("get_backing_memory FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::BAD_STATE)
        );
        assert_eq!(
            second_open
                .enable_verity(&verity_options)
                .await
                .expect("enable_verity FIDL")
                .map_err(Status::err_from_raw),
            Err(Status::ALREADY_EXISTS)
        );
        let (cloned_proxy, cloned_server) = create_proxy::<fio::FileMarker>();
        second_open.clone(cloned_server.into_channel().into()).expect("clone FIDL");
        close_file_checked(cloned_proxy).await;

        let read_back = file
            .read_at(4096, 0)
            .await
            .expect("read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("read_at");
        assert_eq!(read_back, vec![0xA5u8; 4096]);

        close_file_checked(second_open).await;
        close_file_checked(file).await;

        let empty = open_file_checked(
            &root,
            "empty",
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

        empty
            .enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1, 2]),
                ..Default::default()
            })
            .await
            .expect("enable_verity empty FIDL")
            .expect("enable_verity empty");
        assert!(volume.cache().get(empty_id).unwrap().into_any().is::<FxFsVerityFile>());
        assert_eq!(
            empty.read(16).await.expect("read empty FIDL").map_err(Status::err_from_raw),
            Ok(vec![])
        );

        close_file_checked(empty).await;
        drop(volume);
        fixture.close().await;
    }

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
        let verity_node = FxFsVerityFile::open(handle);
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
        let empty_node = FxFsVerityFile::open(empty_handle);
        assert!(empty_node.backing.get().is_none());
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
        assert_eq!(empty_node.backing.get().expect("backing registered").mapper_key, NO_MAPPER_KEY);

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
        let temp_node = FxFsVerityFile::open(temp_handle);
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
        let verity_node = FxFsVerityFile::open(handle);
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

    #[fuchsia::test(threads = 2)]
    async fn test_enable_verity_blocks_stale_dirent_cache_and_waits_concurrent_opens() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();
        let root_id = fixture.volume().root_dir().object_id();

        let payload: Vec<u8> = (0u32..8192).map(|i| (i.wrapping_mul(37) & 0xff) as u8).collect();
        let file = open_file_checked(
            &root,
            "bar",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");
        file.sync().await.expect("sync FIDL").map_err(Status::err_from_raw).expect("sync");

        let (_, immutable_attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = immutable_attrs.id.expect("object id");

        // Hold an extra `Arc<FxFile>` across `enable_verity` (simulating a concurrent
        // `flush_all_files`, `lookup`, or `rename_impl` holding a transient reference).
        let stale_fxfile: Arc<dyn FxNode> = volume.cache().get(object_id).expect("cached FxFile");
        assert!(stale_fxfile.clone().into_any().is::<FxFile>());

        // Hold the commit lock so `enable_verity` pauses after setting `VERITY_TRANSITION` and
        // preparing the replacement `FxFsVerityFile`, before committing on disk.
        let commit_guard = fixture.fs().lock_commits().await;
        let enable_task = fasync::Task::spawn(async move {
            file.enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![5, 6, 7, 8]),
                ..Default::default()
            })
            .await
            .expect("enable_verity FIDL")
            .expect("enable_verity");
            file
        });

        while !stale_fxfile.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // Before commit, the existing `"bar"` entry stays in `DirentCache` (so a rollback does not
        // thrash the cache), while `DirentCache::insert` still rejects inserting `stale_fxfile`
        // under any new key.
        assert!(volume.dirent_cache().lookup(&(root_id, "bar", false)).is_some());
        volume.dirent_cache().insert(
            DirentCacheKey::new(root_id, "bar_alias".to_owned(), false),
            stale_fxfile.clone(),
        );
        assert!(volume.dirent_cache().lookup(&(root_id, "bar_alias", false)).is_none());

        // Concurrent opens via `FxDirectory::lookup` and `FxVolume::open_file_by_id` must wait for
        // `enable_verity` to finish rather than attaching to the obsolete `FxFile`.
        let (file, read_conn, opened_by_id) = {
            let options = fio::Options::default();
            let mut open_read = std::pin::pin!(open_file_checked(
                &root,
                "bar",
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                &options,
            ));
            let mut open_truncate = std::pin::pin!(open_file(
                &root,
                "bar",
                fio::PERM_WRITABLE | fio::Flags::FILE_TRUNCATE | fio::Flags::PROTOCOL_FILE,
                &options,
            ));
            let mut open_by_id = std::pin::pin!(volume.open_file_by_id(object_id));

            assert!(futures::poll!(open_read.as_mut()).is_pending());
            assert!(futures::poll!(open_truncate.as_mut()).is_pending());
            assert!(futures::poll!(open_by_id.as_mut()).is_pending());
            fasync::Timer::new(Duration::from_millis(20)).await;
            assert!(futures::poll!(open_read.as_mut()).is_pending());
            assert!(futures::poll!(open_truncate.as_mut()).is_pending());
            assert!(futures::poll!(open_by_id.as_mut()).is_pending());

            // Release the commit lock so `enable_verity` finishes with `stale_fxfile` still alive.
            drop(commit_guard);
            let file = enable_task.await;

            let read_conn = open_read.await;
            assert!(
                open_truncate.await.is_err(),
                "concurrent truncate open must fail on verity file"
            );
            let opened_by_id = open_by_id.await.expect("concurrent open_file_by_id");
            (file, read_conn, opened_by_id)
        };

        let read_data = read_conn
            .read_at(payload.len() as u64, 0)
            .await
            .expect("read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("read_at on concurrent open");
        assert_eq!(read_data, payload);
        assert!((*opened_by_id).clone().into_any().is::<FxFsVerityFile>());

        // Stale `FxFile` must still be rejected by `DirentCache::insert` after completion, while
        // `DirentCache` holds the replacement `FxFsVerityFile`.
        volume
            .dirent_cache()
            .insert(DirentCacheKey::new(root_id, "bar".to_owned(), false), stale_fxfile.clone());
        assert!(
            volume
                .dirent_cache()
                .lookup(&(root_id, "bar", false))
                .expect("expected FxFsVerityFile in DirentCache")
                .into_any()
                .is::<FxFsVerityFile>()
        );

        drop(stale_fxfile);
        drop(opened_by_id);
        close_file_checked(read_conn).await;
        close_file_checked(file).await;
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_misbehaving_stale_stream_after_enable_verity_fails_cleanly() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let payload: Vec<u8> = (0u32..8192).map(|i| (i.wrapping_mul(13) & 0xff) as u8).collect();
        let file = open_file_checked(
            &root,
            "baz",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");
        close_file_checked(file).await;

        // Evict `DirentCache` so `FxFile` drops and reopening creates a fresh VMO with zero
        // resident pages (ensuring a `zx::Stream` read triggers a pager fault).
        volume.dirent_cache().clear();

        let file = open_file_checked(
            &root,
            "baz",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let (_, immutable_attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = immutable_attrs.id.expect("object id");

        let info = file.describe().await.expect("describe FIDL");
        let stale_stream = info.stream.expect("expected zx::Stream from Describe");
        let stale_fxfile = volume
            .cache()
            .get(object_id)
            .expect("cached FxFile")
            .into_any()
            .downcast::<FxFile>()
            .expect("expected FxFile");

        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![9, 10, 11, 12]),
            ..Default::default()
        })
        .await
        .expect("enable_verity FIDL")
        .expect("enable_verity");

        // A lingering `FxFile` after `enable_verity` must reject `try_keep_open` so the pager
        // never dispatches new `aligned_read` calls on it.
        assert!(stale_fxfile.clone().try_keep_open().is_err());

        // Reading an uncached page from the retained pre-verity `zx::Stream` while `FxFile` is
        // still alive must fail immediately with `BAD_STATE` rather than panicking or hanging.
        let (stale_stream, read_while_alive) = fasync::unblock(move || {
            let res = stale_stream.read_at_to_vec(zx::StreamReadOptions::empty(), 0, 4096);
            (stale_stream, res)
        })
        .await;
        assert_eq!(read_while_alive, Err(Status::BAD_STATE));

        // Dropping `stale_fxfile` and reading again via the stale `zx::Stream` must still fail
        // immediately with `BAD_STATE` (pager VMO was detached, so it cannot hang).
        drop(stale_fxfile);
        let read_after_drop = fasync::unblock(move || {
            stale_stream.read_at_to_vec(zx::StreamReadOptions::empty(), 4096, 4096)
        })
        .await;
        assert_eq!(read_after_drop, Err(Status::BAD_STATE));

        // Reading through the replaced FIDL connection must still return verified data.
        let verified_data = file
            .read_at(payload.len() as u64, 0)
            .await
            .expect("read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("read_at after enable_verity");
        assert_eq!(verified_data, payload);

        close_file_checked(file).await;
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_enable_verity_commit_failure_rolls_back_cleanly() {
        let (mut hooks, fs_hooks) = Hooks::new();
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions { hooks: Some(fs_hooks), ..Default::default() },
        )
        .await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();
        let root_id = fixture.volume().root_dir().object_id();

        let payload: Vec<u8> = (0u32..8192).map(|i| (i.wrapping_mul(29) & 0xff) as u8).collect();
        let file = open_file_checked(
            &root,
            "rollback",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");
        file.sync().await.expect("sync FIDL").map_err(Status::err_from_raw).expect("sync");

        let (_, immutable_attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = immutable_attrs.id.expect("object id");

        let original_node = volume.cache().get(object_id).expect("cached FxFile");
        assert!(original_node.clone().into_any().is::<FxFile>());

        // Fail the next transaction commit right after `prepare` has built `FsverityDriverInfo`
        // and registered the candidate `FxFsVerityFile` with the driver pager.
        let fail_next_commit = Arc::new(AtomicBool::new(true));
        let fail_flag = fail_next_commit.clone();
        hooks.set_pre_commit(move |_| {
            if fail_flag.swap(false, Ordering::Relaxed) {
                return Err(anyhow!(FxfsError::NoSpace));
            }
            Ok(())
        });

        let err = file
            .enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1, 2, 3, 4]),
                ..Default::default()
            })
            .await
            .expect("enable_verity FIDL")
            .map_err(Status::err_from_raw)
            .expect_err("enable_verity should fail when commit fails");
        assert_eq!(err, Status::NO_SPACE);
        assert!(!fail_next_commit.load(Ordering::Relaxed));

        // Caches must still hold the original `FxFile` and `VERITY_TRANSITION` must be cleared.
        let cached_node = volume.cache().get(object_id).expect("FxFile still in NodeCache");
        assert!(Arc::ptr_eq(&original_node, &cached_node));
        let dirent_node =
            volume.dirent_cache().lookup(&(root_id, "rollback", false)).expect("still cached");
        assert!(Arc::ptr_eq(&original_node, &dirent_node));

        // Concurrent opens, clones, and writes must all succeed normally after rollback.
        let reopened = open_file_checked(
            &root,
            "rollback",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let (cloned, server_end) = create_proxy::<fio::FileMarker>();
        file.clone(server_end.into_channel().into()).expect("clone FIDL");
        let opened_by_id = volume.open_file_by_id(object_id).await.expect("open_file_by_id");
        assert!((*opened_by_id).clone().into_any().is::<FxFile>());

        let extra = vec![0xABu8; 4096];
        file.write_at(&extra, payload.len() as u64)
            .await
            .expect("write_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("write_at after rollback");

        drop(opened_by_id);
        drop(original_node);
        drop(cached_node);
        drop(dirent_node);
        close_file_checked(cloned).await;
        close_file_checked(reopened).await;

        // Retrying `enable_verity` now must succeed and swap caches to `FxFsVerityFile`.
        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        })
        .await
        .expect("retry enable_verity FIDL")
        .expect("retry enable_verity");

        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());
        assert!(volume.dirent_cache().lookup(&(root_id, "rollback", false)).is_none());

        let mut expected = payload;
        expected.extend_from_slice(&extra);
        let mut read_back = Vec::new();
        for offset in (0..expected.len()).step_by(4096) {
            let chunk = file
                .read_at(4096, offset as u64)
                .await
                .expect("read_at FIDL")
                .map_err(Status::err_from_raw)
                .expect("read_at");
            read_back.extend_from_slice(&chunk);
        }
        assert_eq!(read_back, expected);

        close_file_checked(file).await;
        drop(volume);
        drop(hooks);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_enable_verity_succeeds_with_internal_refs() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let file = open_file_checked(
            &root,
            "internal_refs",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload: Vec<u8> = (0u32..4096).map(|i| (i % 251) as u8).collect();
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

        let fx_file = volume.cache().get_file(object_id).expect("FxFile should be cached");

        // Hold all three kinds of transient internal `OpenedNode` references simultaneously:
        // - `into_opened_node` (background flush / `flush_all_files` / `minimize_memory`)
        // - `open_file_by_id` (profile replay)
        // - `try_keep_open` (in-flight pager packet)
        let flush_ref = fx_file.clone().into_opened_node().expect("into_opened_node");
        let profile_ref = volume.open_file_by_id(object_id).await.expect("open_file_by_id");
        let pager_ref = fx_file.clone().try_keep_open().ok().expect("try_keep_open");

        // `enable_verity` must succeed even while concurrent `OpenedNode` references are held.
        file.enable_verity(&fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![1, 2, 3, 4]),
            ..Default::default()
        })
        .await
        .expect("enable_verity FIDL")
        .expect("enable_verity must succeed despite internal OpenedNode refs");

        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());

        // Duplicating an already-held `OpenedNode` after `VERITY_TRANSITION` is set (matching
        // `PagerRangeInner::clone` / `PagedObjectHandle::mark_dirty`) must not panic.
        let pager_ref_dup = pager_ref.dup();
        drop(pager_ref_dup);

        // A late-running internal flush on the replaced `FxFile` must no-op cleanly without
        // modifying the verified file or failing.
        FxFile::flush(&flush_ref, FlushType::Sync).await.expect("late flush should no-op");

        // Read back through the replacement connection to verify the flushed payload is intact.
        let read_back = file
            .read_at(payload.len() as u64, 0)
            .await
            .expect("read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("read_at");
        assert_eq!(read_back, payload);

        // Dropping the stale internal refs after transition must not leak dirty reservations or
        // interfere with unlinking/purging the replacement `FxFsVerityFile`.
        drop(pager_ref);
        drop(profile_ref);
        drop(flush_ref);
        drop(fx_file);

        root.unlink("internal_refs", &fio::UnlinkOptions::default())
            .await
            .expect("unlink FIDL")
            .expect("unlink");
        close_file_checked(file).await;
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_enable_verity_drains_in_flight_flush() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let file = open_file_checked(
            &root,
            "concurrent_flush",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload: Vec<u8> = (0u32..8192).map(|i| ((i * 7) % 251) as u8).collect();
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

        let fxfile = volume
            .cache()
            .get_file(object_id)
            .expect("expected FxFile in NodeCache before enable_verity");

        // Hold the commit lock so `flush_all_files` pauses inside `PagedObjectHandle::flush`
        // (holding `OpenedNode<FxFile>` and `truncate_guard`) while `enable_verity` enters
        // `VerityTransition` and blocks waiting for the flush to drain.
        let commit_guard = fixture.fs().lock_commits().await;
        let flush_volume = volume.clone();
        let flush_task = fasync::Task::spawn(async move {
            flush_volume.flush_all_files(FlushType::Sync).await;
        });

        while fxfile.open_count() < 2 {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        let enable_task = fasync::Task::spawn(async move {
            file.enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![5, 6, 7, 8]),
                ..Default::default()
            })
            .await
            .expect("enable_verity FIDL")
            .expect("enable_verity should succeed concurrently with flush_all_files");
            file
        });

        while !fxfile.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        drop(fxfile);

        drop(commit_guard);
        let file = enable_task.await;
        flush_task.await;

        assert!(volume.cache().get(object_id).unwrap().into_any().is::<FxFsVerityFile>());

        let mut read_back = Vec::new();
        for offset in (0..payload.len()).step_by(4096) {
            let chunk = file
                .read_at(4096, offset as u64)
                .await
                .expect("read_at FIDL")
                .map_err(Status::err_from_raw)
                .expect("read_at");
            read_back.extend_from_slice(&chunk);
        }
        assert_eq!(read_back, payload);

        close_file_checked(file).await;
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 4)]
    async fn test_link_waits_for_verity_transition_and_tombstoned_waiter_does_not_hang() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        // 1. Hard-linking a dirty file while `enable_verity` is in `VerityTransition` must wait
        //    for the transition rather than skipping `flush_cached_file_if_dirty`.
        let file = open_file_checked(
            &root,
            "link_src",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload = vec![0x42u8; 8192];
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
        let fxfile = volume
            .cache()
            .get_file(object_id)
            .expect("expected FxFile in NodeCache before enable_verity");

        let commit_guard = fixture.fs().lock_commits().await;
        let enable_task = fasync::Task::spawn(async move {
            file.enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1, 2, 3, 4]),
                ..Default::default()
            })
            .await
            .expect("enable_verity FIDL")
            .expect("enable_verity");
            file
        });

        while !fxfile.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        drop(fxfile);

        let (status, token) = root.deprecated_get_token().await.expect("get_token FIDL");
        Status::ok(status).expect("get_token");
        let mut link_fut = std::pin::pin!(root.link("link_src", token.unwrap().into(), "link_dst"));
        assert!(futures::poll!(&mut link_fut).is_pending());

        drop(commit_guard);
        let file = enable_task.await;
        Status::ok(link_fut.await.expect("link FIDL")).expect("link should succeed");

        let linked = open_file_checked(
            &root,
            "link_dst",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let mut read_back = Vec::new();
        for offset in (0..payload.len()).step_by(4096) {
            let chunk = linked
                .read_at(4096, offset as u64)
                .await
                .expect("read_at FIDL")
                .map_err(Status::err_from_raw)
                .expect("read_at");
            read_back.extend_from_slice(&chunk);
        }
        assert_eq!(read_back, payload);
        close_file_checked(linked).await;
        close_file_checked(file).await;

        // 2. Waiting on a tombstoned `FxFile` whose `Arc` still keeps it in `NodeCache` must
        //    return immediately rather than hanging on `verity_transition_event`.
        let doomed = open_file_checked(
            &root,
            "doomed",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let (_, doomed_attrs) = doomed
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let doomed_id = doomed_attrs.id.expect("doomed object id");
        let doomed_node = volume.cache().get(doomed_id).expect("expected doomed FxFile in cache");
        root.unlink("doomed", &fio::UnlinkOptions::default())
            .await
            .expect("unlink FIDL")
            .map_err(Status::err_from_raw)
            .expect("unlink");
        close_file_checked(doomed).await;
        // Wait for connection teardown to transition `doomed_node` to `State::Tombstoned`.
        while volume.cache().get_file(doomed_id).is_some_and(|f| f.open_count() > 0) {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }
        assert!(volume.cache().is_cached(doomed_node.as_ref()));
        assert!(!doomed_node.is_verity_transition());
        volume.wait_for_verity_transition(doomed_node).await;

        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_ensure_registered_single_flight_coalesces_concurrent_opens() {
        let verity_options = fio::VerificationOptions {
            hash_algorithm: Some(fio::HashAlgorithm::Sha256),
            salt: Some(vec![7, 8, 9, 10]),
            ..Default::default()
        };
        let payload_a = vec![0x33u8; 8192];
        let payload_b = vec![0x44u8; 8192];

        let device = {
            let fixture = TestFixture::new().await;
            let root = fixture.root();
            for (name, data) in [("file_a", &payload_a), ("file_b", &payload_b)] {
                let file = open_file_checked(
                    &root,
                    name,
                    fio::Flags::FLAG_MAYBE_CREATE
                        | fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::PROTOCOL_FILE,
                    &Default::default(),
                )
                .await;
                file.write(data)
                    .await
                    .expect("write FIDL")
                    .map_err(Status::err_from_raw)
                    .expect("write");
                file.enable_verity(&verity_options)
                    .await
                    .expect("enable_verity FIDL")
                    .map_err(Status::err_from_raw)
                    .expect("enable_verity");
                close_file_checked(file).await;
            }
            fixture.close().await
        };

        let fixture =
            TestFixture::open(device, TestFixtureOptions { format: false, ..Default::default() })
                .await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        // Open `"file_a"` with `PROTOCOL_NODE` first so it enters `NodeCache` cold without
        // registering with the driver pager yet.
        let node_proxy = open_file_checked(
            &root,
            "file_a",
            fio::Flags::PROTOCOL_NODE | fio::Flags::PERM_GET_ATTRIBUTES,
            &Default::default(),
        )
        .await;
        let (_, attrs_a) = node_proxy
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let oid_a = attrs_a.id.expect("oid_a");
        let verity_a = volume
            .cache()
            .get(oid_a)
            .expect("expected file_a in NodeCache")
            .into_any()
            .downcast::<FxFsVerityFile>()
            .expect("expected FxFsVerityFile");
        assert!(verity_a.backing.get().is_none());
        assert!(verity_a.metadata_blocks > 0);

        // Run 8 concurrent `ensure_registered` calls on the cold node. The first caller holds the
        // per-volume single-flight entry across its awaits while the other 7 wait on the `Event`.
        let results = join_all((0..8).map(|_| verity_a.ensure_registered())).await;
        for res in results {
            res.expect("concurrent ensure_registered failed");
        }
        assert!(volume.verity_registrations().lock().is_empty());
        let key_a = verity_a.backing.get().expect("backing registered").mapper_key;
        assert_ne!(key_a, NO_MAPPER_KEY);

        // Opening and registering a second cold file immediately afterward must receive the very
        // next sequential `mapper_key`, proving only one `CreateVmo` registration ran for `file_a`.
        let file_b = open_file_checked(
            &root,
            "file_b",
            fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
            &Default::default(),
        )
        .await;
        let (_, attrs_b) = file_b
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let oid_b = attrs_b.id.expect("oid_b");
        let verity_b = volume
            .cache()
            .get(oid_b)
            .expect("expected file_b in NodeCache")
            .into_any()
            .downcast::<FxFsVerityFile>()
            .expect("expected FxFsVerityFile");
        let key_b = verity_b.backing.get().expect("backing registered").mapper_key;
        assert_eq!(key_b, key_a + 1, "expected single-flight coalescing to consume only 1 key");

        // Verify data reads back cleanly from `"file_a"` after lazy single-flight registration.
        let file_a = open_file_checked(
            &root,
            "file_a",
            fio::Flags::PROTOCOL_FILE | fio::PERM_READABLE,
            &Default::default(),
        )
        .await;
        let mut read_a = Vec::new();
        for offset in (0..payload_a.len()).step_by(4096) {
            let chunk = file_a
                .read_at(4096, offset as u64)
                .await
                .expect("read_at FIDL")
                .map_err(Status::err_from_raw)
                .expect("read_at");
            read_a.extend_from_slice(&chunk);
        }
        assert_eq!(read_a, payload_a);

        close_file_checked(file_a).await;
        close_file_checked(file_b).await;
        node_proxy
            .close()
            .await
            .expect("node close FIDL")
            .map_err(Status::err_from_raw)
            .expect("node close");
        drop(verity_a);
        drop(verity_b);
        drop(volume);
        fixture.close().await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_enable_verity_allows_pre_commit_pager_reads_and_rolls_back_cleanly() {
        let fixture = TestFixture::new().await;
        let root = fixture.root();
        let volume = fixture.volume().volume().clone();

        let file = open_file_checked(
            &root,
            "pre_commit_read",
            fio::Flags::FLAG_MAYBE_CREATE
                | fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let sibling = open_file_checked(
            &root,
            "pre_commit_read",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            &Default::default(),
        )
        .await;
        let payload = vec![0x5Au8; 8192];
        file.write(&payload)
            .await
            .expect("write FIDL")
            .map_err(Status::err_from_raw)
            .expect("write");
        file.sync().await.expect("sync FIDL").map_err(Status::err_from_raw).expect("sync");

        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await
            .expect("get_attributes FIDL")
            .expect("get_attributes");
        let object_id = attrs.id.expect("object id");
        let fxfile = volume.cache().get_file(object_id).expect("expected FxFile in NodeCache");

        // Evict clean resident pages so the sibling read below must fault through `try_keep_open`.
        fxfile.vmo().op_range(zx::VmoOp::DONT_NEED, 0, payload.len() as u64).expect("dont_need");

        // Block commits so `enable_verity` parks in `State::VerityTransition` before committing.
        let commit_guard = fixture.fs().lock_commits().await;
        let enable_task = fasync::Task::spawn(async move {
            file.enable_verity(&fio::VerificationOptions {
                hash_algorithm: Some(fio::HashAlgorithm::Sha256),
                salt: Some(vec![1, 2, 3, 4]),
                ..Default::default()
            })
            .await
            .expect("enable_verity FIDL")
            .map_err(Status::err_from_raw)
            .expect("enable_verity");
            file
        });

        while !fxfile.is_verity_transition() {
            fasync::Timer::new(Duration::from_millis(1)).await;
        }

        // A sibling read faulting cold pages while `enable_verity` is in `State::VerityTransition`
        // must succeed instead of failing with `BAD_STATE`.
        let chunk = sibling
            .read_at(4096, 0)
            .await
            .expect("sibling read_at FIDL")
            .map_err(Status::err_from_raw)
            .expect("pre-commit sibling read should succeed during VerityTransition");
        assert_eq!(chunk, vec![0x5Au8; 4096]);

        drop(commit_guard);
        let file = enable_task.await;
        // Post-commit, `fxfile` is `State::Replaced`, so `try_keep_open` must reject new faults.
        assert!(fxfile.try_keep_open().is_err());

        close_file_checked(sibling).await;
        close_file_checked(file).await;
        drop(volume);
        fixture.close().await;
    }
}
