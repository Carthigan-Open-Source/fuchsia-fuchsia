// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use block_server::callback_interface::{Interface, Request, Session, SessionManager};
use block_server::{DeviceInfo, Operation, ReadOptions, WriteOptions};
use std::borrow::Cow;
use std::sync::{Arc, OnceLock, Weak};

pub struct Data {
    pub info: DeviceInfo,
    pub block_size: u32,
    pub data: zx::Vmo,
    pub session_manager: OnceLock<Weak<SessionManager<Self>>>,
}

impl Data {
    fn handle_request(&self, request: &Request) -> Result<(), zx::Status> {
        match request.operation {
            Operation::Read { device_block_offset, block_count, vmo_offset, options, .. } => self
                .read(
                    device_block_offset,
                    block_count,
                    request.vmo.as_ref().unwrap(),
                    vmo_offset,
                    options,
                ),
            Operation::Write { device_block_offset, block_count, vmo_offset, options, .. } => self
                .write(
                    device_block_offset,
                    block_count,
                    request.vmo.as_ref().unwrap(),
                    vmo_offset,
                    options,
                ),
            Operation::Flush => Ok(()),
            Operation::Trim { device_block_offset, block_count } => {
                self.trim(device_block_offset, block_count)
            }
            Operation::CloseVmo
            | Operation::StartDecompressedRead { .. }
            | Operation::ContinueDecompressedRead { .. } => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    fn read(
        &self,
        device_block_offset: u64,
        block_count: u32,
        vmo: &zx::Vmo,
        vmo_offset: u64,
        opts: ReadOptions,
    ) -> Result<(), zx::Status> {
        if opts.inline_crypto.is_enabled {
            return Err(zx::Status::IO);
        }

        if let Some(max) = self.info.max_transfer_blocks().as_ref() {
            // Requests should be split up by the core library
            assert!(block_count <= max.get());
        }
        if device_block_offset
            .checked_add(block_count as u64)
            .is_none_or(|end| end > self.info.block_count().unwrap())
        {
            Err(zx::Status::OUT_OF_RANGE)
        } else {
            let data = self.data.read_to_vec(
                device_block_offset * self.block_size as u64,
                block_count as u64 * self.block_size as u64,
            )?;
            vmo.write(&data[..], vmo_offset)
        }
    }

    fn write(
        &self,
        device_block_offset: u64,
        block_count: u32,
        vmo: &zx::Vmo,
        vmo_offset: u64,
        opts: WriteOptions,
    ) -> Result<(), zx::Status> {
        if opts.inline_crypto.is_enabled {
            return Err(zx::Status::IO);
        }
        if let Some(max) = self.info.max_transfer_blocks().as_ref() {
            // Requests should be split up by the core library
            assert!(block_count <= max.get());
        }
        if device_block_offset
            .checked_add(block_count as u64)
            .is_none_or(|end| end > self.info.block_count().unwrap())
        {
            Err(zx::Status::OUT_OF_RANGE)
        } else {
            let data = vmo.read_to_vec(vmo_offset, block_count as u64 * self.block_size as u64)?;
            self.data.write(&data[..], device_block_offset * self.block_size as u64)
        }
    }

    fn trim(&self, device_block_offset: u64, block_count: u32) -> Result<(), zx::Status> {
        if device_block_offset
            .checked_add(block_count as u64)
            .is_none_or(|end| end > self.info.block_count().unwrap())
        {
            Err(zx::Status::OUT_OF_RANGE)
        } else {
            Ok(())
        }
    }
}

impl Interface for Data {
    type Orchestrator = SessionManager<Self>;

    fn get_info(&self) -> Cow<'_, DeviceInfo> {
        Cow::Borrowed(&self.info)
    }

    fn spawn_session(&self, session: Arc<Session<Self>>) {
        std::thread::spawn(move || session.run());
    }

    fn on_requests(&self, requests: &[Request]) {
        let Some(sm) = self.session_manager.get().and_then(Weak::upgrade) else {
            return;
        };
        for request in requests {
            let status = self.handle_request(request);
            sm.complete_request(request.request_id, status);
        }
    }
}
