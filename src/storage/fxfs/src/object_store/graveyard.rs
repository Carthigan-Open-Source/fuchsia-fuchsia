// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::FxfsError;
use crate::filesystem::FxFilesystem;
use crate::log::*;
use crate::lsm_tree::Query;
use crate::lsm_tree::merge::{Merger, MergerIterator};
use crate::lsm_tree::types::{ItemRef, LayerIterator};
use crate::object_store::object_record::{
    ObjectAttributes, ObjectKey, ObjectKeyData, ObjectKind, ObjectValue, Timestamp,
};
use crate::object_store::transaction::{Mutation, Transaction};
use crate::object_store::{AttributeId, ObjectStore, ReservedId};
use anyhow::{Context, Error, anyhow, bail};
use fuchsia_async::{self as fasync};
use fuchsia_sync::Mutex;
use futures::StreamExt;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use fxfs_trace::{TraceFutureExt, trace_future_args};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

enum ReaperTask {
    None,
    Pending(UnboundedReceiver<Message>),
    Running(fasync::Task<()>),
}

/// A graveyard exists as a place to park objects that should be deleted when they are no longer in
/// use.  How objects enter and leave the graveyard is up to the caller to decide.  The intention is
/// that at mount time, any objects in the graveyard will get removed.  Each object store has a
/// directory like object that contains a list of the objects within that store that are part of the
/// graveyard.  A single instance of this Graveyard struct manages *all* stores.
///
/// Tombstoning (purging) an object or attribute in the graveyard deallocates its extents, removes
/// its graveyard entry, and inserts an LSM-tree tombstone record (`ObjectValue::None`) that deletes
/// all remaining records for the object or attribute during compaction.
pub struct Graveyard {
    filesystem: Weak<FxFilesystem>,
    reaper_task: Mutex<ReaperTask>,
    channel: UnboundedSender<Message>,
}

enum Message {
    // Tombstone the object identified by <store-id>, <object-id>, Option<attribute-id>. If
    // <attribute-id> is Some, tombstone just the attribute instead of the entire object.
    Tombstone(u64, u64, Option<AttributeId>),

    // Trims the identified object.
    Trim(u64, u64),

    // When the flush message is processed, notifies sender.  This allows the receiver to know
    // that all preceding tombstone messages have been processed.
    Flush(oneshot::Sender<()>),
}

#[fxfs_trace::trace]
impl Graveyard {
    /// Creates a new instance of the graveyard manager.
    pub fn new(filesystem: Weak<FxFilesystem>) -> Arc<Self> {
        let (sender, receiver) = unbounded();
        Arc::new(Graveyard {
            filesystem,
            reaper_task: Mutex::new(ReaperTask::Pending(receiver)),
            channel: sender,
        })
    }

    /// Creates a graveyard object in `store`.  Returns the object ID for the graveyard object.
    pub async fn create(
        transaction: &mut Transaction<'_>,
        store: &ObjectStore,
    ) -> Result<u64, Error> {
        let reserved_object_id = store.get_next_object_id(transaction).await?;
        Ok(Self::create_with_id(transaction, store, reserved_object_id))
    }

    /// Creates a graveyard object in `store` with a pre-allocated object ID.
    pub fn create_with_id(
        transaction: &mut Transaction<'_>,
        store: &ObjectStore,
        reserved_object_id: ReservedId<'_>,
    ) -> u64 {
        let object_id = reserved_object_id.release().get();
        let now = Timestamp::now();
        transaction.add(
            store.store_object_id,
            Mutation::insert_object(
                ObjectKey::object(object_id),
                ObjectValue::Object {
                    kind: ObjectKind::Graveyard,
                    attributes: ObjectAttributes {
                        creation_time: now.clone(),
                        modification_time: now,
                        ..Default::default()
                    },
                    legacy_allocated_size: 0,
                },
            ),
        );
        object_id
    }

    /// Starts an asynchronous task to reap the graveyard for all entries older than
    /// |journal_offset| (exclusive).
    /// If a task is already started, this has no effect, even if that task was targeting an older
    /// |journal_offset|.
    pub fn reap_async(self: Arc<Self>) {
        let mut reaper_task = self.reaper_task.lock();
        if let ReaperTask::Pending(_) = &*reaper_task {
            if let ReaperTask::Pending(receiver) =
                std::mem::replace(&mut *reaper_task, ReaperTask::None)
            {
                *reaper_task = ReaperTask::Running(fasync::Task::spawn(
                    self.clone()
                        .reap_task(receiver)
                        .trace(trace_future_args!("Graveyard::reap_task")),
                ));
            } else {
                unreachable!();
            }
        }
    }

    /// Returns a future which completes when the ongoing reap task (if it exists) completes.
    pub async fn wait_for_reap(&self) {
        self.channel.close_channel();
        let task = std::mem::replace(&mut *self.reaper_task.lock(), ReaperTask::None);
        if let ReaperTask::Running(task) = task {
            task.await;
        }
    }

    async fn reap_task(self: Arc<Self>, mut receiver: UnboundedReceiver<Message>) {
        // Wait and process reap requests.
        while let Some(message) = receiver.next().await {
            match message {
                Message::Tombstone(store_id, object_id, attribute_id) => {
                    let Some(fs) = self.filesystem.upgrade() else {
                        return;
                    };
                    let res = if let Some(attribute_id) = attribute_id {
                        fs.tombstone_attribute(store_id, object_id, attribute_id).await
                    } else {
                        fs.tombstone_object(store_id, object_id, None).await
                    };
                    if let Err(e) = res {
                        error!(
                            error:? = e,
                            store_id,
                            oid = object_id,
                            attribute_id;
                            "Tombstone error"
                        );
                    }
                }
                Message::Trim(store_id, object_id) => {
                    let Some(fs) = self.filesystem.upgrade() else {
                        return;
                    };
                    if let Err(e) = Self::trim(&fs, store_id, object_id).await {
                        error!(error:? = e, store_id, oid = object_id; "Trim error");
                    }
                }
                Message::Flush(sender) => {
                    let _ = sender.send(());
                }
            }
        }
    }

    /// Performs the initial mount-time reap for the given store.  This will queue all items in the
    /// graveyard.  Concurrently adding more entries to the graveyard will lead to undefined
    /// behaviour: the entries might or might not be immediately tombstoned, so callers should wait
    /// for this to return before changing to a state where more entries can be added.  Once this
    /// has returned, entries will be tombstoned in the background.
    #[trace]
    pub async fn initial_reap(self: &Arc<Self>, store: &ObjectStore) -> Result<usize, Error> {
        if store.filesystem().options().skip_initial_reap {
            return Ok(0);
        }
        let mut count = 0;
        let mut tombstones = 0usize;
        let mut attributes = 0usize;
        let mut trims = 0usize;
        let store_id = store.store_object_id();
        let mut messages = Vec::new();
        {
            let layer_set = store.tree().layer_set();
            let mut merger = layer_set.merger();
            let graveyard_object_id = store.graveyard_directory_object_id();
            let mut iter = Self::iter(graveyard_object_id, &mut merger).await?;
            let mut queued_objects = BTreeSet::new();
            while let Some(info) = iter.get() {
                let object_id = info.object_id();
                match (info.kind(), info.value()) {
                    (GraveyardEntryKind::Object, ObjectValue::Some) => {
                        queued_objects.insert((store_id, object_id));
                        messages.push(Message::Tombstone(store_id, object_id, None));
                        tombstones += 1;
                    }
                    (GraveyardEntryKind::Attribute(attribute_id), ObjectValue::Some) => {
                        // If the object is already queued for tombstone, don't queue any attributes
                        // under it as well. The object tombstone will clean up any attributes as
                        // well as their graveyard entries.
                        if !queued_objects.contains(&(store_id, object_id)) {
                            messages.push(Message::Tombstone(
                                store_id,
                                object_id,
                                Some(attribute_id),
                            ));
                            attributes += 1;
                        }
                    }
                    (GraveyardEntryKind::Trim, ObjectValue::Some)
                    | (GraveyardEntryKind::Object, ObjectValue::Trim) => {
                        if !queued_objects.contains(&(store_id, object_id)) {
                            messages.push(Message::Trim(store_id, object_id));
                            trims += 1;
                        }
                    }
                    (GraveyardEntryKind::Attribute(_), ObjectValue::Trim) => {
                        return Err(anyhow!(
                            "Trim is not currently supported for a single attribute"
                        ));
                    }
                    _ => bail!(anyhow!(FxfsError::Inconsistent).context("Bad graveyard value")),
                }
                count += 1;
                iter.advance().await?;
            }
        }
        // Update the counter before enqueueing messages so an already-running reaper task cannot
        // decrement `graveyard_entries` before the full initial scan has been counted.
        if count > 0 {
            store.graveyard_entries.fetch_add(count as u64, Ordering::Relaxed);
        }
        for message in messages {
            let _ = self.channel.unbounded_send(message);
        }
        if count > 0 {
            info!(
                store_id,
                entries = count,
                tombstones,
                attributes,
                trims;
                "Graveyard initial reap queued"
            );
        }
        Ok(count)
    }
    /// Queues an object in the graveyard for asynchronous tombstoning (see
    /// [`FxFilesystem::tombstone_object`]).
    pub fn queue_tombstone_object(&self, store_id: u64, object_id: u64) {
        let _ = self.channel.unbounded_send(Message::Tombstone(store_id, object_id, None));
    }

    /// Queues an object's attribute in the graveyard for asynchronous tombstoning (see
    /// [`FxFilesystem::tombstone_attribute`]).
    pub fn queue_tombstone_attribute(
        &self,
        store_id: u64,
        object_id: u64,
        attribute_id: AttributeId,
    ) {
        let _ = self.channel.unbounded_send(Message::Tombstone(
            store_id,
            object_id,
            Some(attribute_id),
        ));
    }

    /// Queues an object in the graveyard for asynchronous trimming (see [`ObjectStore::trim`]).
    pub fn queue_trim(&self, store_id: u64, object_id: u64) {
        let _ = self.channel.unbounded_send(Message::Trim(store_id, object_id));
    }

    /// Waits for all preceding queued tombstones to finish.
    pub async fn flush(&self) {
        let (sender, receiver) = oneshot::channel::<()>();
        self.channel.unbounded_send(Message::Flush(sender)).unwrap();
        receiver.await.unwrap();
    }

    async fn trim(fs: &FxFilesystem, store_id: u64, object_id: u64) -> Result<(), Error> {
        let store = fs
            .object_manager()
            .store(store_id)
            .with_context(|| format!("Failed to get store {}", store_id))?;
        let truncate_guard = fs.truncate_guard(store_id, object_id).await;
        // Check both `GraveyardTrimEntry` and `GraveyardEntry` (including `ObjectValue::Some`,
        // which can overwrite a pre-V68 `ObjectValue::Trim` if the file is unlinked while open;
        // see `ALLOCATED_SIZE_SPLIT_VERSION`).
        if store.graveyard_trim_entry(object_id).await?.is_none()
            && store.graveyard_entry(object_id).await?.is_none()
        {
            return Ok(());
        }
        store.trim(object_id, &truncate_guard).await.context("Failed to trim object")
    }

    /// Returns an iterator that will return graveyard entries skipping deleted ones.  Example
    /// usage:
    ///
    ///   let layer_set = graveyard.store().tree().layer_set();
    ///   let mut merger = layer_set.merger();
    ///   let mut iter = graveyard.iter(&mut merger).await?;
    ///
    pub async fn iter<'a, 'b>(
        graveyard_object_id: u64,
        merger: &'a mut Merger<'b, ObjectKey, ObjectValue>,
    ) -> Result<GraveyardIterator<'a, 'b>, Error> {
        Self::iter_from(merger, graveyard_object_id, 0).await
    }

    /// Like "iter", but seeks from a specific (store-id, object-id) tuple.  Example usage:
    ///
    ///   let layer_set = graveyard.store().tree().layer_set();
    ///   let mut merger = layer_set.merger();
    ///   let mut iter = graveyard.iter_from(&mut merger, (2, 3)).await?;
    ///
    async fn iter_from<'a, 'b>(
        merger: &'a mut Merger<'b, ObjectKey, ObjectValue>,
        graveyard_object_id: u64,
        from: u64,
    ) -> Result<GraveyardIterator<'a, 'b>, Error> {
        GraveyardIterator::new(
            graveyard_object_id,
            merger
                .query(Query::FullRange(&ObjectKey::graveyard_entry(graveyard_object_id, from)))
                .await?,
        )
        .await
    }
}

pub struct GraveyardIterator<'a, 'b> {
    object_id: u64,
    iter: MergerIterator<'a, 'b, ObjectKey, ObjectValue>,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum GraveyardEntryKind {
    Object,
    Attribute(AttributeId),
    Trim,
}

/// Contains information about a graveyard entry associated with a particular object or
/// attribute.
#[derive(Debug, PartialEq)]
pub struct GraveyardEntryInfo {
    object_id: u64,
    kind: GraveyardEntryKind,
    value: ObjectValue,
}

impl GraveyardEntryInfo {
    pub fn object_id(&self) -> u64 {
        self.object_id
    }

    pub fn kind(&self) -> GraveyardEntryKind {
        self.kind
    }

    pub fn attribute_id(&self) -> Option<AttributeId> {
        match self.kind {
            GraveyardEntryKind::Attribute(attribute_id) => Some(attribute_id),
            GraveyardEntryKind::Object | GraveyardEntryKind::Trim => None,
        }
    }

    pub fn value(&self) -> &ObjectValue {
        &self.value
    }
}

impl<'a, 'b> GraveyardIterator<'a, 'b> {
    async fn new(
        object_id: u64,
        iter: MergerIterator<'a, 'b, ObjectKey, ObjectValue>,
    ) -> Result<GraveyardIterator<'a, 'b>, Error> {
        let mut iter = GraveyardIterator { object_id, iter };
        iter.skip_deleted_entries().await?;
        Ok(iter)
    }

    async fn skip_deleted_entries(&mut self) -> Result<(), Error> {
        loop {
            match self.iter.get() {
                Some(ItemRef {
                    key: ObjectKey { object_id, .. },
                    value: ObjectValue::None,
                    ..
                }) if *object_id == self.object_id => {}
                _ => return Ok(()),
            }
            self.iter.advance().await?;
        }
    }

    pub fn get(&self) -> Option<GraveyardEntryInfo> {
        match self.iter.get() {
            Some(ItemRef {
                key: ObjectKey { object_id: oid, data: ObjectKeyData::GraveyardEntry { object_id } },
                value,
                ..
            }) if *oid == self.object_id => Some(GraveyardEntryInfo {
                object_id: *object_id,
                kind: GraveyardEntryKind::Object,
                value: value.clone(),
            }),
            Some(ItemRef {
                key:
                    ObjectKey {
                        object_id: oid,
                        data: ObjectKeyData::GraveyardAttributeEntry { object_id, attribute_id },
                    },
                value,
                ..
            }) if *oid == self.object_id => Some(GraveyardEntryInfo {
                object_id: *object_id,
                kind: GraveyardEntryKind::Attribute(*attribute_id),
                value: value.clone(),
            }),
            Some(ItemRef {
                key:
                    ObjectKey { object_id: oid, data: ObjectKeyData::GraveyardTrimEntry { object_id } },
                value,
                ..
            }) if *oid == self.object_id => Some(GraveyardEntryInfo {
                object_id: *object_id,
                kind: GraveyardEntryKind::Trim,
                value: value.clone(),
            }),
            _ => None,
        }
    }

    pub async fn advance(&mut self) -> Result<(), Error> {
        self.iter.advance().await?;
        self.skip_deleted_entries().await
    }
}

#[cfg(test)]
mod tests {
    use super::{Graveyard, GraveyardEntryInfo, GraveyardEntryKind, ObjectStore};
    use crate::errors::FxfsError;
    use crate::filesystem::{FxFilesystem, FxFilesystemBuilder};
    use crate::fsck::{FsckOptions, fsck, fsck_volume_with_options, fsck_with_options};
    use crate::hooks::Hooks;
    use crate::lsm_tree::Query;
    use crate::lsm_tree::types::LayerIterator;
    use crate::object_handle::ObjectHandle;
    use crate::object_store::data_object_handle::WRITE_ATTR_BATCH_SIZE;
    use crate::object_store::directory::{Directory, ReplacedChild, replace_child};
    use crate::object_store::journal::JournalOptions;
    use crate::object_store::object_record::{AttributeKey, ObjectValue};
    use crate::object_store::transaction::{Options, lock_keys};
    use crate::object_store::volume::root_volume;
    use crate::object_store::{
        AttributeId, HandleOptions, LockKey, MAX_INLINE_XATTR_SIZE, Mutation, NewChildStoreOptions,
        ObjectKey, SetExtendedAttributeMode, StoreOptions, Timestamp,
    };
    use assert_matches::assert_matches;
    use fxfs_insecure_crypto::new_insecure_crypt;
    use std::sync::Arc;
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;
    use test_case::test_case;

    const TEST_DEVICE_BLOCK_SIZE: u32 = 512;

    #[fuchsia::test]
    async fn test_graveyard() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();

        assert_eq!(root_store.graveyard_count(), 0);

        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let handle1 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        let handle2 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        transaction.commit().await.expect("commit failed");
        let id1 = handle1.object_id();
        let id2 = handle2.object_id();

        // Create and add two objects to the graveyard.
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        root_store.add_to_graveyard(&mut transaction, id1);
        root_store.add_to_graveyard(&mut transaction, id2);
        transaction.commit().await.expect("commit failed");

        assert_eq!(root_store.graveyard_count(), 2);

        // Check that we see the objects we added.
        {
            let layer_set = root_store.tree().layer_set();
            let mut merger = layer_set.merger();
            let mut iter = Graveyard::iter(root_store.graveyard_directory_object_id(), &mut merger)
                .await
                .expect("iter failed");
            assert_matches!(
                iter.get().expect("missing entry"),
                GraveyardEntryInfo { object_id, kind: GraveyardEntryKind::Object, value: ObjectValue::Some }
                if object_id == id1
            );
            iter.advance().await.expect("advance failed");
            assert_matches!(
                iter.get().expect("missing entry"),
                GraveyardEntryInfo { object_id, kind: GraveyardEntryKind::Object, value: ObjectValue::Some }
                if object_id == id2
            );
            iter.advance().await.expect("advance failed");
            assert_eq!(iter.get(), None);
        }

        // Remove one of the objects.
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        root_store.remove_from_graveyard(&mut transaction, id2);
        transaction.commit().await.expect("commit failed");

        assert_eq!(root_store.graveyard_count(), 1);

        // Check that the graveyard has been updated as expected.
        let layer_set = root_store.tree().layer_set();
        let mut merger = layer_set.merger();
        let mut iter = Graveyard::iter(root_store.graveyard_directory_object_id(), &mut merger)
            .await
            .expect("iter failed");
        assert_matches!(
            iter.get().expect("missing entry"),
            GraveyardEntryInfo { object_id, kind: GraveyardEntryKind::Object, value: ObjectValue::Some }
            if object_id == id1
        );
        iter.advance().await.expect("advance failed");
        assert_eq!(iter.get(), None);
    }

    #[fuchsia::test]
    async fn test_graveyard_count_replay() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let (device, _object_ids) = {
            let fs = FxFilesystemBuilder::new()
                .skip_initial_reap(true)
                .format(device)
                .await
                .expect("format failed");
            let root_store = fs.root_store();

            let mut object_ids = Vec::new();
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let handle1 = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            let handle2 = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            transaction.commit().await.expect("commit failed");
            object_ids.push(handle1.object_id());
            object_ids.push(handle2.object_id());

            // Create and add two objects to the graveyard.
            let mut transaction = fs
                .root_store()
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");

            root_store.add_to_graveyard(&mut transaction, object_ids[0]);
            root_store.add_to_graveyard(&mut transaction, object_ids[1]);
            transaction.commit().await.expect("commit failed");

            assert_eq!(root_store.graveyard_count(), 2);
            fs.close().await.expect("close failed");
            (fs.take_device().await, object_ids)
        };
        device.reopen(false);
        let device = {
            let fs =
                FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
            let root_store = fs.root_store();
            // Counter is 0 because initial_reap is not called for read-only mounts.
            assert_eq!(root_store.graveyard_count(), 0);

            // Now manually run it. This will count and queue (but the reaper isn't running).
            let count =
                fs.graveyard().initial_reap(&root_store).await.expect("initial_reap failed");
            let actual_count = root_store.graveyard_count();
            assert_eq!(count, 2, "initial_reap found wrong number of items (count={})", count);
            assert_eq!(
                actual_count, 2,
                "graveyard_count returned {} but initial_reap found {}",
                actual_count, count
            );

            fs.close().await.expect("close failed");
            fs.take_device().await
        };
        device.reopen(false);
        {
            // Now test the full flow where they are automatically reaped.
            let fs = FxFilesystem::open(device).await.expect("open failed");
            let root_store = fs.root_store();

            // They might or might not have been reaped yet.
            // Wait for the reaper to finish.
            fs.graveyard().wait_for_reap().await;

            // Now the count MUST be 0.
            assert_eq!(root_store.graveyard_count(), 0);
            fs.close().await.expect("close failed");
        }
    }

    #[fuchsia::test]
    async fn test_tombstone_attribute() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.commit().await.expect("commit failed");

        handle
            .write_attr(AttributeId::TEST_ID, &[0; 8192])
            .await
            .expect("failed to write attribute");
        let object_id = handle.object_id();
        let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    root_store.graveyard_directory_object_id(),
                    object_id,
                    AttributeId::TEST_ID,
                ),
                ObjectValue::Some,
            ),
        );

        transaction.commit().await.expect("commit failed");

        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        // On open, the filesystem will call initial_reap which will call queue_tombstone().
        let fs = FxFilesystem::open(device).await.expect("open failed");
        // `wait_for_reap` ensures that the Message::Tombstone is actually processed.
        fs.graveyard().wait_for_reap().await;
        let root_store = fs.root_store();

        let handle = ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
            .await
            .expect("failed to open object");

        assert_eq!(handle.read_attr(AttributeId::TEST_ID).await.expect("read_attr failed"), None);
        fsck(fs.clone()).await.expect("fsck failed");
    }

    #[fuchsia::test]
    async fn test_tombstone_attribute_and_object() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.commit().await.expect("commit failed");

        const ATTR_1: AttributeId = AttributeId::TEST_ID;
        const ATTR_2: AttributeId = AttributeId::TEST_ID.next();
        // With both of these it will test that both their graveyard entries got cleaned up in
        // trim_or_tombstone() via two different paths.
        handle.write_attr(ATTR_1, &[0; 8192]).await.expect("failed to write attribute");
        handle.write_attr(ATTR_2, &[0; 8192]).await.expect("failed to write attribute");
        let object_id = handle.object_id();
        let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    root_store.graveyard_directory_object_id(),
                    object_id,
                    ATTR_1,
                ),
                ObjectValue::Some,
            ),
        );
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    root_store.graveyard_directory_object_id(),
                    object_id,
                    ATTR_2,
                ),
                ObjectValue::Some,
            ),
        );
        transaction.commit().await.expect("commit failed");
        let mut transaction = handle.new_transaction().await.expect("new_transaction failed");
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_entry(root_store.graveyard_directory_object_id(), object_id),
                ObjectValue::Some,
            ),
        );
        transaction.commit().await.expect("commit failed");

        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        // On open, the filesystem will call initial_reap which will call queue_tombstone().
        let fs = FxFilesystem::open(device).await.expect("open failed");
        // `wait_for_reap` ensures that the two tombstone messages are processed.
        fs.graveyard().wait_for_reap().await;

        let root_store = fs.root_store();
        if let Err(e) =
            ObjectStore::open_object(&root_store, object_id, HandleOptions::default()).await
        {
            assert!(FxfsError::NotFound.matches(&e));
        } else {
            panic!("open_object succeeded");
        };
        fsck(fs.clone()).await.expect("fsck failed");
    }

    #[fuchsia::test]
    async fn test_tombstone_large_attribute() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let mut transaction = fs
            .root_store()
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");

        let handle = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("failed to create object");
        transaction.commit().await.expect("commit failed");

        let object_id = {
            let transaction = handle.new_transaction().await.expect("new_transaction failed");

            // Stop the background graveyard reaper before writing so the abort tombstone queued
            // when `transaction` is dropped below is not processed before `fs.close()`, mimicking
            // an unclean shutdown mid-write that `initial_reap` must clean up on reopen.
            fs.graveyard().wait_for_reap().await;

            // `write_new_attr` splits writes exceeding `WRITE_ATTR_BATCH_SIZE` into batches across
            // multiple transactions, adding the attribute to the graveyard in the first transaction
            // and removing it in the final (uncommitted) transaction.
            let _transaction = handle
                .write_new_attr(
                    transaction,
                    AttributeId::TEST_ID,
                    &vec![0; 3 * WRITE_ATTR_BATCH_SIZE],
                )
                .await
                .expect("failed to write attribute");

            handle.object_id()
            // Drop the transaction to simulate interrupting the attribute creation as well as to
            // release the transaction locks.
        };

        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        let fs =
            FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("failed to close filesystem");
        let device = fs.take_device().await;
        device.reopen(false);

        // On open, the filesystem will call initial_reap which will call queue_tombstone().
        let fs = FxFilesystem::open(device).await.expect("open failed");
        // `wait_for_reap` ensures that the two tombstone messages are processed.
        fs.graveyard().wait_for_reap().await;

        let root_store = fs.root_store();

        let handle = ObjectStore::open_object(&root_store, object_id, HandleOptions::default())
            .await
            .expect("failed to open object");

        assert_eq!(handle.read_attr(AttributeId::TEST_ID).await.expect("read_attr failed"), None);
        fsck(fs.clone()).await.expect("fsck failed");
    }

    async fn populate_store(store: &ObjectStore, graveyard: bool, object_count: usize) {
        let now = Timestamp::now();
        let graveyard_id = store.graveyard_directory_object_id();
        let batch_size = 100;
        for batch_start in (0..object_count).step_by(batch_size) {
            let mut transaction = store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let count = std::cmp::min(batch_size, object_count - batch_start);
            for i in 0..count {
                let oid = 1000 + (batch_start + i) as u64;
                if graveyard {
                    transaction.add(
                        store.store_object_id(),
                        Mutation::insert_object(
                            ObjectKey::graveyard_entry(graveyard_id, oid),
                            ObjectValue::Some,
                        ),
                    );
                }
                transaction.add(
                    store.store_object_id(),
                    Mutation::insert_object(
                        ObjectKey::object(oid),
                        ObjectValue::file(1, now, now, now, now, None, None),
                    ),
                );
                transaction.add(
                    store.store_object_id(),
                    Mutation::insert_object(
                        ObjectKey::attribute(oid, AttributeId::DATA, AttributeKey::Attribute),
                        ObjectValue::attribute(0, false),
                    ),
                );
            }
            transaction.commit().await.expect("commit failed");
        }
        store.flush().await.expect("flush failed");
    }

    // This test verifies that graveyard operations check for journal space before committing
    // transactions (skip_journal_checks: false). If compactions are paused, graveyard operations
    // will throttle when journal space runs low and wait for compactions to free space (invoking
    // the check space callback), rather than borrowing unbounded metadata space.
    #[fuchsia::test]
    async fn test_graveyard_borrowed_metadata_space_fails_compaction() {
        let reclaim_size = 32768;
        // 200,000 blocks of 512 bytes = 100 MiB device.
        let device = DeviceHolder::new(FakeDevice::new(200000, TEST_DEVICE_BLOCK_SIZE));
        let (mut hooks, fs_hooks) = Hooks::new();
        let fs = FxFilesystemBuilder::new()
            .hooks(fs_hooks)
            .journal_options(JournalOptions { reclaim_size, ..Default::default() })
            .format(device)
            .await
            .expect("format failed");

        let root_volume = root_volume(fs.clone()).await.expect("root_volume failed");
        let num_stores = 9;
        let objects_per_store = 2000;
        let mut stores = Vec::with_capacity(num_stores);

        for s in 0..num_stores {
            let store = root_volume
                .new_volume(&format!("test_{s}"), NewChildStoreOptions::default())
                .await
                .expect("new_volume failed");
            stores.push(store);
        }

        // Fill stores 0..n-1 with objects and graveyard markers for them.
        for store in &stores[0..num_stores - 1] {
            populate_store(store, true, objects_per_store).await;
        }

        // Last store is populated with surviving objects.
        let store_last = &stores[num_stores - 1];
        populate_store(store_last, false, objects_per_store).await;

        // Force a compaction so the journal is empty before compactions are paused.
        fs.journal().force_compact().await.expect("force_compact failed");

        // Pause compactions so the graveyard would accumulate journal usage past the reclaim limit
        // if compactions remain paused.
        fs.journal().pause_compactions().await;

        // Set a callback which will automatically unblock the journal and resume compactions when
        // waiting for journal space. The idea is that we don't want background compactions to run
        // while we are flushing the graveyard, but if the graveyard would block on the journal, we
        // want to unblock it.
        let journal_clone = fs.journal().clone();
        hooks.set_waiting_for_journal_space(move || {
            journal_clone.resume_compactions();
        });

        for store in &stores[0..num_stores - 1] {
            let store_id = store.store_object_id();
            for oid in 1000..1000 + objects_per_store as u64 {
                fs.graveyard().queue_tombstone_object(store_id, oid);
            }
        }
        fs.graveyard().flush().await;

        // Perform a transaction to store_last to trigger compaction.  If the graveyard properly
        // blocked on journal space, that should have triggered a blocking compaction and there
        // should be enough space.  If the graveyard did not ever block on journal space, this will
        // fail because there will be too much borrowed metadata space.
        let root_dir_last = Directory::open(store_last, store_last.root_directory_object_id())
            .await
            .expect("open root_dir_last failed");
        let mut transaction = store_last
            .new_transaction(
                lock_keys![LockKey::object(
                    store_last.store_object_id(),
                    root_dir_last.object_id()
                )],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        root_dir_last.create_child_file(&mut transaction, "trigger").await.expect("create failed");
        transaction.commit().await.expect("commit failed");

        fs.close().await.expect("close failed");
    }

    // Exercises `TrimResult::Done(Some(next))` and `TrimResult::Done(None)` for both live
    // (`exists() == false`) and staged graveyarded (`exists() == true`) out-of-line extended
    // attributes:
    // - `with_trailing_live_xattr = true`: live (64), staged graveyarded (65), live (66).
    // - `with_trailing_live_xattr = false`: live (64), trailing staged graveyarded (65).
    #[test_case(true; "with_trailing_live_xattr")]
    #[test_case(false; "with_trailing_graveyarded_xattr")]
    #[fuchsia::test]
    async fn test_tombstone_file_with_out_of_line_extended_attributes(
        with_trailing_live_xattr: bool,
    ) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        let root_dir = Directory::open(&root_store, root_store.root_directory_object_id())
            .await
            .expect("open root_dir failed");
        let strict_fsck = FsckOptions { fail_on_warning: true, ..Default::default() };

        let mut transaction = root_store
            .new_transaction(
                lock_keys![LockKey::object(root_store.store_object_id(), root_dir.object_id())],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        let file = root_dir
            .create_child_file(&mut transaction, "file_with_xattrs")
            .await
            .expect("create_child_file failed");
        let file_id = file.object_id();
        transaction.commit().await.expect("commit failed");

        file.set_extended_attribute(
            b"user.large1".to_vec(),
            vec![0x33; MAX_INLINE_XATTR_SIZE + 128],
            SetExtendedAttributeMode::Set,
        )
        .await
        .expect("set large1 xattr failed");

        let staged_attr = {
            let mut transaction = file.new_transaction().await.expect("new_transaction failed");
            let id = file
                .create_graveyarded_extended_attribute(
                    &mut transaction,
                    &vec![0x44; MAX_INLINE_XATTR_SIZE + 128],
                    |_| true,
                )
                .await
                .expect("create_graveyarded_extended_attribute failed");
            transaction.commit().await.expect("commit failed");
            id
        };
        assert_eq!(staged_attr, AttributeId::XATTR_RANGE_START.next());
        assert_eq!(root_store.graveyard_count(), 1);

        if with_trailing_live_xattr {
            file.set_extended_attribute(
                b"user.large2".to_vec(),
                vec![0x55; MAX_INLINE_XATTR_SIZE + 128],
                SetExtendedAttributeMode::Set,
            )
            .await
            .expect("set large2 xattr failed");
            assert_eq!(root_store.graveyard_count(), 1);
        }

        let mut transaction = root_store
            .new_transaction(
                lock_keys![
                    LockKey::object(root_store.store_object_id(), root_dir.object_id()),
                    LockKey::object(root_store.store_object_id(), file_id),
                ],
                Options::default(),
            )
            .await
            .expect("new_transaction failed");
        assert_matches!(
            replace_child(&mut transaction, None, (&root_dir, "file_with_xattrs"))
                .await
                .expect("replace_child failed"),
            ReplacedChild::Object(id) if id == file_id
        );
        transaction.commit().await.expect("commit failed");
        assert_eq!(root_store.graveyard_count(), 2);

        fsck_with_options(fs.clone(), &strict_fsck).await.expect("pre-tombstone fsck failed");

        fs.tombstone_object(root_store.store_object_id(), file_id, None)
            .await
            .expect("tombstone_object failed");
        assert_eq!(root_store.graveyard_count(), 0);
        assert_eq!(
            root_store.graveyard_entry(file_id).await.expect("graveyard_entry failed"),
            None
        );
        assert!(
            !root_store
                .tree()
                .exists(&ObjectKey::graveyard_attribute_entry(
                    root_store.graveyard_directory_object_id(),
                    file_id,
                    staged_attr,
                ))
                .await
                .expect("exists failed")
        );

        fsck_with_options(fs.clone(), &strict_fsck).await.expect("post-tombstone fsck failed");
        fs.close().await.expect("close failed");
    }

    #[test_case(false; "unencrypted")]
    #[test_case(true; "encrypted")]
    #[fuchsia::test]
    async fn test_reap_graveyarded_directory_with_extended_attributes(encrypted: bool) {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let strict_fsck = FsckOptions { fail_on_warning: true, ..Default::default() };
        let (device, store_id, dir_id) = {
            let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
            let (store_id, dir_id) = {
                let store = if encrypted {
                    let crypt = Arc::new(new_insecure_crypt());
                    let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
                    root_vol
                        .new_volume(
                            "encrypted",
                            NewChildStoreOptions {
                                options: StoreOptions {
                                    crypt: Some(crypt),
                                    ..StoreOptions::default()
                                },
                                ..Default::default()
                            },
                        )
                        .await
                        .expect("new_volume failed")
                } else {
                    fs.root_store()
                };
                let store_id = store.store_object_id();
                let root_dir = Directory::open(&store, store.root_directory_object_id())
                    .await
                    .expect("open root_dir failed");

                let mut transaction = store
                    .new_transaction(
                        lock_keys![LockKey::object(store_id, root_dir.object_id())],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                let dir = root_dir
                    .create_child_dir(&mut transaction, "dir")
                    .await
                    .expect("create_child_dir failed");
                let dir_id = dir.object_id();
                transaction.commit().await.expect("commit failed");

                dir.set_extended_attribute(
                    b"user.inline".to_vec(),
                    b"inline_val".to_vec(),
                    SetExtendedAttributeMode::Set,
                )
                .await
                .expect("set inline xattr failed");
                dir.set_extended_attribute(
                    b"user.large1".to_vec(),
                    vec![0x5a; MAX_INLINE_XATTR_SIZE + 128],
                    SetExtendedAttributeMode::Set,
                )
                .await
                .expect("set large1 xattr failed");
                dir.set_extended_attribute(
                    b"user.large2".to_vec(),
                    vec![0x6b; MAX_INLINE_XATTR_SIZE + 192],
                    SetExtendedAttributeMode::Set,
                )
                .await
                .expect("set large2 xattr failed");

                // Unlink without tombstoning to simulate a crash while the directory was still
                // open.
                let mut transaction = store
                    .new_transaction(
                        lock_keys![
                            LockKey::object(store_id, root_dir.object_id()),
                            LockKey::object(store_id, dir_id),
                        ],
                        Options::default(),
                    )
                    .await
                    .expect("new_transaction failed");
                assert_matches!(
                    replace_child(&mut transaction, None, (&root_dir, "dir"))
                        .await
                        .expect("replace_child failed"),
                    ReplacedChild::Object(id) if id == dir_id
                );
                transaction.commit().await.expect("commit failed");
                assert_eq!(store.graveyard_count(), 1);

                (store_id, dir_id)
            };

            fs.close().await.expect("close failed");
            (fs.take_device().await, store_id, dir_id)
        };

        // Pre-reap read-only fsck must succeed with the directory parked in the graveyard.
        device.reopen(false);
        let device = {
            let fs =
                FxFilesystemBuilder::new().read_only(true).open(device).await.expect("open failed");
            fsck_with_options(fs.clone(), &strict_fsck).await.expect("pre-reap fsck failed");
            if encrypted {
                let crypt = Arc::new(new_insecure_crypt());
                fsck_volume_with_options(&fs, &strict_fsck, store_id, Some(crypt))
                    .await
                    .expect("pre-reap fsck_volume failed");
            }
            fs.close().await.expect("close failed");
            fs.take_device().await
        };

        // Reopen read-write so mount-time `initial_reap` reaps the directory and its xattrs.
        device.reopen(false);
        let fs = FxFilesystem::open(device).await.expect("open failed");
        let crypt = encrypted.then(|| Arc::new(new_insecure_crypt()));
        let store = if let Some(crypt) = crypt.clone() {
            let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
            root_vol
                .volume("encrypted", StoreOptions { crypt: Some(crypt), ..StoreOptions::default() })
                .await
                .expect("open encrypted volume failed")
        } else {
            fs.root_store()
        };

        fs.graveyard().wait_for_reap().await;

        assert_eq!(store.graveyard_count(), 0);
        assert_eq!(store.graveyard_entry(dir_id).await.expect("graveyard_entry failed"), None);
        let err = Directory::open(&store, dir_id)
            .await
            .expect_err("reaped directory should not be openable");
        assert!(FxfsError::NotFound.matches(&err));

        let layer_set = store.tree().layer_set();
        let mut merger = layer_set.merger();
        let mut iter =
            merger.query(Query::FullRange(&ObjectKey::object(dir_id))).await.expect("query failed");
        while let Some(item) = iter.get() {
            if item.key.object_id != dir_id {
                break;
            }
            assert!(
                matches!(item.value, ObjectValue::None),
                "unexpected remaining record for reaped directory {dir_id}: {item:?}"
            );
            iter.advance().await.expect("advance failed");
        }

        fsck_with_options(fs.clone(), &strict_fsck).await.expect("post-reap fsck failed");
        if let Some(crypt) = crypt {
            fsck_volume_with_options(&fs, &strict_fsck, store_id, Some(crypt))
                .await
                .expect("post-reap fsck_volume failed");
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_graveyard_coexisting_entry_and_trim_entry() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let (device, oid) = {
            let fs = FxFilesystemBuilder::new()
                .skip_initial_reap(true)
                .format(device)
                .await
                .expect("format failed");
            let root_store = fs.root_store();
            let mut transaction = root_store
                .new_transaction(lock_keys![], Options::default())
                .await
                .expect("new_transaction failed");
            let handle = ObjectStore::create_object(
                &root_store,
                &mut transaction,
                HandleOptions::default(),
                None,
            )
            .await
            .expect("create_object failed");
            let oid = handle.object_id();
            root_store.add_to_graveyard(&mut transaction, oid);
            root_store.add_trim_to_graveyard(&mut transaction, oid);
            transaction.commit().await.expect("commit failed");
            assert_eq!(root_store.graveyard_count(), 2);
            fs.close().await.expect("close failed");
            (fs.take_device().await, oid)
        };
        device.reopen(false);

        let fs = FxFilesystemBuilder::new().open(device).await.expect("open failed");
        fs.graveyard().flush().await;
        let root_store = fs.root_store();
        assert_eq!(root_store.graveyard_entry(oid).await.unwrap(), None);
        assert_eq!(root_store.graveyard_trim_entry(oid).await.unwrap(), None);
        assert_eq!(root_store.graveyard_count(), 0);
        assert!(root_store.tree().find(&ObjectKey::object(oid)).await.unwrap().is_none());
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_graveyard_legacy_trim_value_reap_and_cleanup() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let (device, oid) = {
            let fs = FxFilesystemBuilder::new()
                .skip_initial_reap(true)
                .format(device)
                .await
                .expect("format failed");
            let root_store = fs.root_store();
            let root_dir = Directory::open(&root_store, root_store.root_directory_object_id())
                .await
                .expect("open root_dir failed");
            let mut transaction = root_store
                .new_transaction(
                    lock_keys![LockKey::object(root_store.store_object_id(), root_dir.object_id())],
                    Options::default(),
                )
                .await
                .expect("new_transaction failed");
            let handle = root_dir
                .create_child_file(&mut transaction, "legacy_trim")
                .await
                .expect("create_child_file failed");
            let oid = handle.object_id();
            transaction.add(
                root_store.store_object_id(),
                Mutation::replace_or_insert_object(
                    ObjectKey::graveyard_entry(root_store.graveyard_directory_object_id(), oid),
                    ObjectValue::Trim,
                ),
            );
            transaction.commit().await.expect("commit failed");
            assert_eq!(root_store.graveyard_count(), 1);
            fs.close().await.expect("close failed");
            (fs.take_device().await, oid)
        };
        device.reopen(false);

        let fs = FxFilesystemBuilder::new().open(device).await.expect("open failed");
        fs.graveyard().flush().await;
        let root_store = fs.root_store();
        assert_eq!(root_store.graveyard_entry(oid).await.unwrap(), None);
        assert_eq!(root_store.graveyard_count(), 0);
        assert!(root_store.tree().find(&ObjectKey::object(oid)).await.unwrap().is_some());
        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_graveyard_count_saturates_on_underflow() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();
        assert_eq!(root_store.graveyard_count(), 0);

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        root_store.remove_from_graveyard(&mut transaction, 100);
        root_store.remove_trim_from_graveyard(&mut transaction, 100);
        root_store.remove_attribute_from_graveyard(&mut transaction, 100, AttributeId(64));
        transaction.commit().await.expect("commit failed");

        assert_eq!(root_store.graveyard_count(), 0);
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_graveyard_count_encrypted_lock_unlock() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let crypt = Arc::new(new_insecure_crypt());
        let root_vol = root_volume(fs.clone()).await.expect("root_volume failed");
        let store = root_vol
            .new_volume(
                "encrypted",
                NewChildStoreOptions {
                    options: StoreOptions { crypt: Some(crypt.clone()), ..StoreOptions::default() },
                    ..Default::default()
                },
            )
            .await
            .expect("new_volume failed");

        // Add an object with coexisting object, attribute, and trim graveyard entries without
        // queueing a reap, then lock and unlock the encrypted store.
        let mut transaction = store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let handle =
            ObjectStore::create_object(&store, &mut transaction, HandleOptions::default(), None)
                .await
                .expect("create_object failed");
        let oid = handle.object_id();
        let attr_id = AttributeId(64);
        transaction.add(
            store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::attribute(oid, attr_id, AttributeKey::Attribute),
                ObjectValue::attribute(0, false),
            ),
        );
        store.add_to_graveyard(&mut transaction, oid);
        store.add_attribute_to_graveyard(&mut transaction, oid, attr_id);
        store.add_trim_to_graveyard(&mut transaction, oid);
        transaction.commit().await.expect("commit failed");
        assert_eq!(store.graveyard_count(), 3);

        // Locking resets the in-memory tree and must also reset `graveyard_entries`.
        store.lock().await.expect("lock failed");
        assert_eq!(store.graveyard_count(), 0);

        // Unlocking read-only and re-locking keeps the counter at 0.
        store.unlock_read_only(crypt.clone()).await.expect("unlock_read_only failed");
        assert_eq!(store.graveyard_count(), 0);
        store.lock_read_only();
        assert_eq!(store.graveyard_count(), 0);

        // Unlocking read-write runs `initial_reap` while `reap_task` is already running; all three
        // entries should be counted before reaping and cleared cleanly to 0.
        store.unlock(crypt.clone()).await.expect("unlock failed");
        fs.graveyard().flush().await;
        assert_eq!(store.graveyard_count(), 0);
        assert!(store.tree().find(&ObjectKey::object(oid)).await.unwrap().is_none());

        fsck(fs.clone()).await.expect("fsck failed");
        fsck_volume_with_options(
            &fs,
            &FsckOptions::default(),
            store.store_object_id(),
            Some(crypt),
        )
        .await
        .expect("fsck_volume failed");
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_initial_reap_error_does_not_increment_or_enqueue() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let obj1 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        let obj2 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        let oid1 = obj1.object_id();
        let oid2 = obj2.object_id();
        // `GraveyardEntry` sorts before `GraveyardAttributeEntry`, so `initial_reap` visits the
        // valid entry first and errors on the second invalid entry.
        root_store.add_to_graveyard(&mut transaction, oid1);
        transaction.add(
            root_store.store_object_id(),
            Mutation::replace_or_insert_object(
                ObjectKey::graveyard_attribute_entry(
                    root_store.graveyard_directory_object_id(),
                    oid2,
                    AttributeId(64),
                ),
                ObjectValue::Trim,
            ),
        );
        transaction.commit().await.expect("commit failed");

        let before = root_store.graveyard_count();
        assert!(fs.graveyard().initial_reap(&root_store).await.is_err());
        fs.graveyard().flush().await;
        assert_eq!(root_store.graveyard_count(), before);
        assert_eq!(root_store.graveyard_entry(oid1).await.unwrap(), Some(ObjectValue::Some));

        fs.close().await.expect("close failed");
    }

    #[fuchsia::test]
    async fn test_tombstone_attribute_after_object_tombstone_preserves_graveyard_count() {
        let device = DeviceHolder::new(FakeDevice::new(8192, TEST_DEVICE_BLOCK_SIZE));
        let fs = FxFilesystem::new_empty(device).await.expect("new_empty failed");
        let root_store = fs.root_store();

        let mut transaction = root_store
            .new_transaction(lock_keys![], Options::default())
            .await
            .expect("new_transaction failed");
        let obj1 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        let obj2 = ObjectStore::create_object(
            &root_store,
            &mut transaction,
            HandleOptions::default(),
            None,
        )
        .await
        .expect("create_object failed");
        let attr_id = AttributeId(64);
        transaction.add(
            root_store.store_object_id(),
            Mutation::insert_object(
                ObjectKey::attribute(obj1.object_id(), attr_id, AttributeKey::Attribute),
                ObjectValue::attribute(0, false),
            ),
        );
        root_store.add_to_graveyard(&mut transaction, obj1.object_id());
        root_store.add_attribute_to_graveyard(&mut transaction, obj1.object_id(), attr_id);
        root_store.add_to_graveyard(&mut transaction, obj2.object_id());
        transaction.commit().await.expect("commit failed");
        assert_eq!(root_store.graveyard_count(), 3);

        // Tombstoning obj1 removes both obj1 and its graveyarded attribute, leaving obj2.
        fs.tombstone_object(root_store.store_object_id(), obj1.object_id(), None)
            .await
            .expect("tombstone_object failed");
        assert_eq!(root_store.graveyard_count(), 1);

        // A stale queued `tombstone_attribute` for obj1 must bail out cleanly without
        // decrementing `graveyard_entries` (which would otherwise corrupt obj2's count).
        root_store
            .tombstone_attribute(obj1.object_id(), attr_id, Options::default())
            .await
            .expect("tombstone_attribute failed");
        assert_eq!(root_store.graveyard_count(), 1);

        fs.tombstone_object(root_store.store_object_id(), obj2.object_id(), None)
            .await
            .expect("tombstone_object failed");
        assert_eq!(root_store.graveyard_count(), 0);

        fsck(fs.clone()).await.expect("fsck failed");
        fs.close().await.expect("close failed");
    }
}
