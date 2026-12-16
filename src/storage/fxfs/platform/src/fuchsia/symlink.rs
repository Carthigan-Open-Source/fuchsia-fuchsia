// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::directory::FxDirectory;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::node::FxNode;
use crate::fuchsia::volume::FxVolume;
use anyhow::Error;
use fidl_fuchsia_io as fio;
use fxfs::errors::FxfsError;
use fxfs::lsm_tree::Query;
use fxfs::lsm_tree::types::{ItemRef, LayerIterator};
use fxfs::object_handle::ObjectProperties;
use fxfs::object_store::transaction::{LockKey, Options, lock_keys};
use fxfs::object_store::{
    AttributeId, AttributeKey, DirType, FSCRYPT_KEY_ID, HandleOptions, ObjectAttributes,
    ObjectDescriptor, ObjectKey, ObjectKeyData, ObjectKind, ObjectStoreTrait, ObjectValue,
    StoreObjectHandle,
};
use fxfs_crypto::WrappingKeyId;
use fxfs_macros::ToWeakNode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use vfs::attributes;
use vfs::directory::entry::{EntryInfo, GetEntryInfo};
use vfs::directory::entry_container::MutableDirectory;
use vfs::name::Name;
use vfs::node::Node;
use vfs::symlink::Symlink;

// We use the top-bit of `open_count` to indicate that the symlink needs to be purged.
const TO_BE_PURGED: u64 = 1 << 63;

#[derive(ToWeakNode)]
pub struct FxSymlink {
    handle: StoreObjectHandle<FxVolume>,
    open_count: AtomicU64,
}

impl FxSymlink {
    pub fn new(volume: Arc<FxVolume>, object_id: u64) -> Self {
        Self {
            handle: StoreObjectHandle::new(
                volume,
                object_id,
                HandleOptions::default(),
                /* trace: */ false,
            ),
            open_count: AtomicU64::new(0),
        }
    }

    async fn get_properties(&self) -> Result<ObjectProperties, Error> {
        let store = self.handle.store();
        let item = store
            .tree()
            .find(&ObjectKey::object(self.object_id()))
            .await?
            .ok_or(FxfsError::NotFound)?;
        match item.value {
            ObjectValue::Object {
                kind: ObjectKind::Symlink { refs, link },
                attributes:
                    ObjectAttributes {
                        creation_time,
                        modification_time,
                        posix_attributes,
                        access_time,
                        change_time,
                        ..
                    },
                legacy_allocated_size,
            } => Ok(ObjectProperties {
                refs,
                allocated_size: store
                    .get_allocated_size(self.object_id(), legacy_allocated_size)
                    .await?,

                // For POSIX compatibility we report the target length as file size.
                data_attribute_size: link.len() as u64,
                creation_time,
                modification_time,
                access_time,
                change_time,
                sub_dirs: 0,
                posix_attributes,
                dir_type: DirType::Normal,
            }),
            ObjectValue::Object {
                kind: ObjectKind::EncryptedSymlink { refs, link },
                attributes:
                    ObjectAttributes {
                        creation_time,
                        modification_time,
                        posix_attributes,
                        access_time,
                        change_time,
                        ..
                    },
                legacy_allocated_size,
            } => {
                let link_len = self.handle.read_encrypted_symlink(link.into_vec()).await?.len();
                Ok(ObjectProperties {
                    refs,
                    allocated_size: store
                        .get_allocated_size(self.object_id(), legacy_allocated_size)
                        .await?,

                    // For POSIX compatibility we report the target length as file size.
                    data_attribute_size: link_len as u64,
                    creation_time,
                    modification_time,
                    access_time,
                    change_time,
                    sub_dirs: 0,
                    posix_attributes,
                    dir_type: DirType::Normal,
                })
            }
            ObjectValue::Object {
                kind: ObjectKind::NonInlineSymlink { refs },
                attributes:
                    ObjectAttributes {
                        creation_time,
                        modification_time,
                        posix_attributes,
                        access_time,
                        change_time,
                        ..
                    },
                legacy_allocated_size,
            } => {
                // We don't take a transaction lock here because the lifetime of the symlink object
                // (and its records in the LSM tree) is guaranteed for as long as this FxSymlink
                // handle is open. Even if the symlink is unlinked, it is kept in the graveyard
                // until the handle is closed, meaning its object ID and records are stable.
                //
                // Both fscrypt and non-fscrypt spilled symlinks use `NonInlineSymlink`. Advance
                // through `ObjectKeyData::Keys` (which sorts between `Object` and `Attribute`) to
                // check whether `FSCRYPT_KEY_ID` is present:
                // - For non-fscrypt symlinks, `ObjectValue::Attribute { size }` is the exact
                //   plaintext target length, avoiding any disk read for `get_properties`.
                // - For fscrypt symlinks, `AttributeId::DATA` holds the padded fscrypt symlink
                //   ciphertext written raw. We must read the raw ciphertext via
                //   `read_raw_attr_from_iter` (avoiding data-mode `Cipher::decrypt`) and pass it
                //   to `read_encrypted_symlink` so that `get_properties` reports either the
                //   unpadded decrypted length (when unlocked) or the `ProxyFilename` length (when
                //   locked).
                let layer_set = store.tree().layer_set();
                let mut merger = layer_set.merger();
                let mut iter =
                    merger.query(Query::FullRange(&ObjectKey::keys(self.object_id()))).await?;
                let mut is_fscrypt = false;
                let size = loop {
                    match iter.get() {
                        Some(ItemRef {
                            key: ObjectKey { object_id, data: ObjectKeyData::Keys },
                            value: ObjectValue::Keys(keys),
                            ..
                        }) if *object_id == self.object_id() => {
                            is_fscrypt = keys.get(FSCRYPT_KEY_ID).is_some();
                        }
                        Some(ItemRef {
                            key:
                                ObjectKey {
                                    object_id,
                                    data:
                                        ObjectKeyData::Attribute(
                                            AttributeId::DATA,
                                            AttributeKey::Attribute,
                                        ),
                                },
                            value: ObjectValue::Attribute { size, .. },
                            ..
                        }) if *object_id == self.object_id() => break *size,
                        _ => return Err(FxfsError::Inconsistent.into()),
                    }
                    iter.advance().await?;
                };
                let data_attribute_size = if is_fscrypt {
                    let link = self.handle.read_raw_attr_from_iter(iter).await?.into_vec();
                    self.handle.read_encrypted_symlink(link).await?.len() as u64
                } else {
                    size
                };
                Ok(ObjectProperties {
                    refs,
                    allocated_size: store
                        .get_allocated_size(self.object_id(), legacy_allocated_size)
                        .await?,

                    // For POSIX compatibility we report the target length as file size.
                    data_attribute_size,
                    creation_time,
                    modification_time,
                    access_time,
                    change_time,
                    sub_dirs: 0,
                    posix_attributes,
                    dir_type: DirType::Normal,
                })
            }
            ObjectValue::None => Err(FxfsError::NotFound.into()),
            _ => Err(FxfsError::NotFile.into()),
        }
    }
    pub fn to_be_purged(&self) -> bool {
        (self.open_count.load(Ordering::Relaxed) & TO_BE_PURGED) != 0
    }

    async fn fscrypt_wrapping_key_id(&self) -> Result<Option<WrappingKeyId>, zx::Status> {
        let store = self.handle.store();
        if !store.is_encrypted() {
            return Ok(None);
        }
        match store
            .tree()
            .find_map(&ObjectKey::keys(self.object_id()), |item| match item.value {
                ObjectValue::Keys(keys) => {
                    Ok(keys.get(FSCRYPT_KEY_ID).and_then(|k| k.wrapping_key_id()))
                }
                _ => Err(zx::Status::IO_DATA_INTEGRITY),
            })
            .await
            .map_err(map_to_status)?
        {
            Some(res) => res,
            None => Ok(None),
        }
    }
}

impl Symlink for FxSymlink {
    async fn read_target(&self) -> Result<Vec<u8>, zx::Status> {
        self.handle.read_symlink().await.map_err(map_to_status)
    }
}

impl GetEntryInfo for FxSymlink {
    fn entry_info(&self) -> EntryInfo {
        EntryInfo::new(self.object_id(), fio::DirentType::Symlink)
    }
}

impl Node for FxSymlink {
    async fn get_attributes(
        &self,
        requested_attributes: fio::NodeAttributesQuery,
    ) -> Result<fio::NodeAttributes2, zx::Status> {
        let mut props = self.get_properties().await.map_err(map_to_status)?;

        if requested_attributes.contains(fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE) {
            self.handle
                .store()
                .update_access_time(self.object_id(), &mut props)
                .await
                .map_err(map_to_status)?;
        }

        let link_count = if self.to_be_purged() && props.refs == 1 { 0 } else { props.refs };

        Ok(attributes!(
            requested_attributes,
            Mutable {
                creation_time: props.creation_time.as_nanos(),
                modification_time: props.modification_time.as_nanos(),
                access_time: props.access_time.as_nanos(),
                mode: props.posix_attributes.map(|a| a.mode),
                uid: props.posix_attributes.map(|a| a.uid),
                gid: props.posix_attributes.map(|a| a.gid),
                rdev: props.posix_attributes.map(|a| a.rdev),
                selinux_context: self
                    .handle
                    .get_inline_selinux_context()
                    .await
                    .map_err(map_to_status)?,
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::SYMLINK,
                abilities: fio::Operations::GET_ATTRIBUTES | fio::Operations::UPDATE_ATTRIBUTES,
                content_size: props.data_attribute_size,
                storage_size: props.allocated_size,
                link_count: link_count,
                id: self.object_id(),
                change_time: props.change_time.as_nanos(),
                verity_enabled: false,
            }
        ))
    }

    async fn link_into(
        self: Arc<Self>,
        destination_dir: Arc<dyn MutableDirectory>,
        name: Name,
        options: fio::LinkIntoOptions,
    ) -> Result<(), zx::Status> {
        let flags = options.flags.unwrap_or_default();
        if flags.has_unknown_bits() {
            return Err(zx::Status::INVALID_ARGS);
        }
        if !(flags - fio::LinkIntoFlags::REPLACE_EXISTING).is_empty() {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let replace = flags.contains(fio::LinkIntoFlags::REPLACE_EXISTING);

        let dir = destination_dir
            .into_any()
            .downcast::<FxDirectory>()
            .map_err(|_| zx::Status::INVALID_ARGS)?;
        let object_id = self.object_id();

        if replace {
            let extra_keys = [LockKey::object(dir.store().store_object_id(), object_id)];
            let replace_context = dir
                .directory()
                .acquire_context_for_replace(None, &name, false, &extra_keys)
                .await
                .map_err(map_to_status)?;
            if dir.directory().wrapping_key_id().is_some() {
                dir.check_fscrypt_policy_equivalence(self.fscrypt_wrapping_key_id().await?)?;
            }
            if self.to_be_purged() {
                return Err(zx::Status::NOT_FOUND);
            }
            dir.link_object_into_allowing_replacement(
                replace_context,
                &name,
                object_id,
                ObjectDescriptor::Symlink,
                false,
                || {},
            )
            .await
        } else {
            let store = dir.store();
            let transaction = store
                .new_transaction(
                    lock_keys![
                        LockKey::object(store.store_object_id(), dir.object_id()),
                        LockKey::object(store.store_object_id(), object_id),
                    ],
                    Options::default(),
                )
                .await
                .map_err(map_to_status)?;
            if dir.directory().wrapping_key_id().is_some() {
                dir.check_fscrypt_policy_equivalence(self.fscrypt_wrapping_key_id().await?)?;
            }
            if self.to_be_purged() {
                return Err(zx::Status::NOT_FOUND);
            }
            dir.link_object_into(
                transaction,
                &name,
                object_id,
                ObjectDescriptor::Symlink,
                false,
                || {},
            )
            .await
        }
    }

    fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
        Ok(self.handle.owner().filesystem_info_for_volume())
    }

    async fn list_extended_attributes(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
        self.handle.list_extended_attributes().await.map_err(map_to_status)
    }

    async fn get_extended_attribute(&self, name: Vec<u8>) -> Result<Vec<u8>, zx::Status> {
        self.handle.get_extended_attribute(name).await.map_err(map_to_status)
    }

    async fn set_extended_attribute(
        &self,
        name: Vec<u8>,
        value: Vec<u8>,
        mode: fio::SetExtendedAttributeMode,
    ) -> Result<(), zx::Status> {
        self.handle.set_extended_attribute(name, value, mode.into()).await.map_err(map_to_status)
    }

    async fn remove_extended_attribute(&self, name: Vec<u8>) -> Result<(), zx::Status> {
        self.handle.remove_extended_attribute(name).await.map_err(map_to_status)
    }

    fn will_clone(&self) {
        self.open_count_add_one();
    }

    fn close(self: Arc<Self>) {
        self.open_count_sub_one();
    }
}

impl Drop for FxSymlink {
    fn drop(&mut self) {
        let volume = self.handle.owner();
        volume.cache().remove(self);
    }
}

impl FxNode for FxSymlink {
    fn object_id(&self) -> u64 {
        self.handle.object_id()
    }

    fn parent(&self) -> Option<Arc<FxDirectory>> {
        None
    }

    fn set_parent(&self, _parent: Arc<FxDirectory>) {}
    fn open_count_add_one(&self) {
        let old = self.open_count.fetch_add(1, Ordering::Relaxed);
        assert!(old != TO_BE_PURGED && (old & !TO_BE_PURGED) != TO_BE_PURGED - 1);
    }
    fn open_count_sub_one(self: Arc<Self>) {
        let old = self.open_count.fetch_sub(1, Ordering::Relaxed);
        assert!(old & !TO_BE_PURGED > 0);
        if old == 1 | TO_BE_PURGED {
            let store = self.handle.store();
            store.filesystem().queue_tombstone_object(store.store_object_id(), self.object_id());
        }
    }

    fn object_descriptor(&self) -> ObjectDescriptor {
        ObjectDescriptor::Symlink
    }

    fn mark_to_be_purged(self: Arc<Self>) {
        let old = self.open_count.fetch_or(TO_BE_PURGED, Ordering::Relaxed);
        assert!(old & TO_BE_PURGED == 0);
        if old == 0 {
            let store = self.handle.store();
            store.filesystem().queue_tombstone_object(store.store_object_id(), self.object_id());
        }
    }
}
