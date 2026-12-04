// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::callback_interface::{Interface, Request, Session, SessionManager};
use crate::verifier::Verifier;
use crate::{BlockInfo, DeviceInfo};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_storage_block as fblock;
use mapping::{Extent, Extents, MappingCommand, RawMappingCommand};
use std::borrow::Cow;
use std::sync::Arc;
use vmo_fifo::{Alignment, SyncSender};

pub struct MockInterface {
    pub request_sender: std::sync::mpsc::Sender<Request>,
}

impl MockInterface {
    pub fn new(request_sender: std::sync::mpsc::Sender<Request>) -> Self {
        Self { request_sender }
    }
}

impl Interface for MockInterface {
    type Orchestrator = SessionManager<Self>;

    fn get_info(&self) -> Cow<'_, DeviceInfo> {
        Cow::Owned(DeviceInfo::Block(BlockInfo { block_count: 1024, ..Default::default() }))
    }

    fn spawn_session(&self, session: Arc<Session<Self>>) {
        std::thread::spawn(move || {
            session.run();
        });
    }

    fn on_requests(&self, requests: &[Request]) {
        for request in requests {
            self.request_sender.send(request.clone()).unwrap();
        }
    }

    fn on_open_mapper_session(
        &self,
        _mapping_vmo: &zx::Vmo,
        delivery_queue: zx::Vmo,
    ) -> Result<Verifier, zx::Status> {
        Verifier::new(delivery_queue)
    }
}

pub async fn open_mapped_vmo(
    mapper_proxy: &fblock::MapperProxy,
) -> (fblock::MapperSessionProxy, zx::Vmo) {
    const PAGE_SIZE: u64 = 4096;
    let (session_proxy, session_server) = create_proxy::<fblock::MapperSessionMarker>();
    let mapping_vmo = zx::Vmo::create(65536).unwrap();
    mapper_proxy
        .open_session(
            session_server,
            mapping_vmo.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
            None,
            None,
        )
        .await
        .unwrap()
        .unwrap();
    let (key, paged_vmo) = session_proxy
        .create_vmo(PAGE_SIZE, fblock::CreateVmoOptions::empty())
        .await
        .unwrap()
        .unwrap();

    let extents = vec![Extent::try_new(0..PAGE_SIZE, Some(0)).unwrap()];
    let encoded_extents = Extents::try_new(&extents, 0).unwrap();
    let mut sender =
        SyncSender::<RawMappingCommand>::new(mapping_vmo, Alignment::SIZE_8B, 256).unwrap();
    let mut payload = sender.reserve_payload(8).unwrap();
    for (mut chunk, val) in
        payload.data().chunks_mut(8).zip(Extents::encode_extents(&encoded_extents))
    {
        chunk.copy_from_slice(&val.to_le_bytes());
    }
    let cmd = MappingCommand::Mappings {
        key,
        offset: payload.offset() as u32,
        stored_size: PAGE_SIZE,
        uncompressed_size: PAGE_SIZE,
        device_offset: 0,
        metadata_count: 0,
        extent_count: 1,
        encrypted: false,
    };
    payload.commit(cmd.into()).unwrap();

    (session_proxy, paged_vmo)
}
