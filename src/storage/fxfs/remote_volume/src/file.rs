// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::RemoteObjectStore;
use anyhow::Error;
use fidl_fuchsia_io as fio;
use futures::executor::block_on;
use fxfs::errors::FxfsError;
use fxfs::object_store::{
    HandleOptions, ObjectAttributes, ObjectKey, ObjectKind, ObjectStoreTrait, ObjectValue,
    StoreObjectHandle,
};
use std::sync::Arc;
use vfs::attributes;

/// The operations a file supports. The volume is read-only, so there are no write abilities.
const FILE_ABILITIES: fio::Operations =
    fio::Operations::GET_ATTRIBUTES.union(fio::Operations::READ_BYTES);

#[derive(Debug)]
pub struct RemoteFile {
    handle: StoreObjectHandle<RemoteObjectStore>,
}

impl RemoteFile {
    pub fn new(store: Arc<RemoteObjectStore>, object_id: u64) -> Arc<Self> {
        Arc::new(Self {
            handle: StoreObjectHandle::new(
                store,
                object_id,
                /* permanent_keys: */ false,
                HandleOptions::default(),
                /* trace: */ false,
            ),
        })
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
            },
            Immutable {
                protocols: fio::NodeProtocolKinds::FILE,
                abilities: FILE_ABILITIES,
                // TODO(https://fxbug.dev/570053552): Read content_size from the paged VMO once
                // files are backed by one.
                content_size: 0,
                storage_size: allocated_size,
                link_count: refs,
                id: object_id,
                change_time: change_time.as_nanos(),
            }
        ))
    }
}
