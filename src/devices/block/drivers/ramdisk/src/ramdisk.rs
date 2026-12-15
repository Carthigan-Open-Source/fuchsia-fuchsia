// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use block_server::callback_interface::{Interface, Request, Session, SessionManager};
use block_server::{BlockServer, DeviceInfo, Operation, RequestId, WriteFlags};
use fidl::endpoints::{DiscoverableProtocolMarker, RequestStream};
use fidl_fuchsia_driver_token as ftoken;
use fidl_fuchsia_hardware_ramdisk as framdisk;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block::{BlockRequestStream, MapperRequestStream};
use fuchsia_async as fasync;
use fuchsia_sync::Mutex;
use futures::TryStreamExt;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::thread::Builder;
use vfs::ExecutionScope;
use vfs::directory::helper::DirectlyMutable;
use vfs::directory::serve_on;
use vfs::directory::simple::Simple;
use vfs::service::endpoint;
use zx::{self, Status};

pub struct Ramdisk {
    ramdisk: Arc<RamdiskInner>,
    block_server: Arc<BlockServer<SessionManager<RamdiskInner>>>,
}

impl Drop for Ramdisk {
    fn drop(&mut self) {
        // Mark closed and drain queued requests before `terminate_async()` so no concurrent
        // `on_requests` call can enqueue a request after teardown drains the queue. Completions
        // happen outside `self.state` and before `self.block_server` drops.
        let completions = {
            let mut state = self.ramdisk.state.lock();
            state.closed = true;
            self.ramdisk.drain_deferred_locked(&mut state)
        };
        let session_manager = self.block_server.session_manager();
        complete_requests(session_manager, completions);
        session_manager.terminate_async();
    }
}

fn complete_requests(
    session_manager: &SessionManager<RamdiskInner>,
    completions: Vec<(RequestId, Result<(), Status>)>,
) {
    for (request_id, status) in completions {
        session_manager.complete_request(request_id, status);
    }
}

enum IoOp {
    Read,
    Write { fua: bool },
}

/// A read or write request (or the remaining suffix of one split at `pre_sleep_write_block_count`).
///
/// Intentionally omits `Arc<SessionManager>` to avoid a reference cycle when queued inside
/// `RamdiskState::deferred_requests`.
struct IoRequest {
    request_id: RequestId,
    vmo: Arc<zx::Vmo>,
    device_block_offset: u64,
    block_count: u32,
    vmo_offset: u64,
    op: IoOp,
}

impl IoRequest {
    fn is_write(&self) -> bool {
        matches!(self.op, IoOp::Write { .. })
    }

    fn advance(&mut self, blocks: u32, block_size: u32) {
        self.block_count -= blocks;
        self.device_block_offset += blocks as u64;
        self.vmo_offset += blocks as u64 * block_size as u64;
    }
}

struct RamdiskState {
    block_counts: framdisk::BlockWriteCounts,
    pre_sleep_write_block_count: Option<u64>,
    blocks_written_since_last_barrier: Vec<u64>,
    flags: framdisk::RamdiskFlag,
    /// Requests queued while asleep with `RESUME_ON_WAKE` set, drained in FIFO order when the
    /// ramdisk wakes, gets a non-zero `SleepAfter` budget, stops resuming on wake, or drops.
    deferred_requests: VecDeque<IoRequest>,
    /// Set by `Ramdisk::drop` so racing FIFO callbacks fail with `CANCELED` instead of queuing.
    closed: bool,
}

struct RamdiskInner {
    scope: ExecutionScope,
    block_size: u32,
    block_count: u64,
    vmo: zx::Vmo,
    state: Mutex<RamdiskState>,
    partition_info: block_server::PartitionInfo,
    node_token: Option<zx::Event>,
    /// Stored as `Weak` to break the `Arc` cycle with `SessionManager`; only upgraded in
    /// `Interface::on_requests`, which does not receive a `SessionManager` reference.
    session_manager: Weak<SessionManager<Self>>,
}

impl Ramdisk {
    pub fn new(
        scope: ExecutionScope,
        vmo: zx::Vmo,
        partition_info: block_server::PartitionInfo,
        block_size: u32,
        node_token: Option<zx::Event>,
    ) -> Result<Ramdisk, Status> {
        let block_count = partition_info.block_count;

        let state = Mutex::new(RamdiskState {
            block_counts: framdisk::BlockWriteCounts { received: 0, successful: 0, failed: 0 },
            pre_sleep_write_block_count: None,
            blocks_written_since_last_barrier: Vec::new(),
            flags: framdisk::RamdiskFlag::empty(),
            deferred_requests: VecDeque::new(),
            closed: false,
        });

        let session_manager = Arc::new_cyclic(|weak_session_manager| {
            let ramdisk = Arc::new(RamdiskInner {
                scope,
                block_size,
                block_count,
                vmo,
                state,
                partition_info,
                node_token,
                session_manager: weak_session_manager.clone(),
            });
            SessionManager::new(ramdisk, block_size)
        });
        let ramdisk = session_manager.interface().clone();
        let block_server = Arc::new(BlockServer::new(block_size, session_manager));

        Ok(Self { ramdisk, block_server })
    }

    pub fn token_request_handler(
        &self,
    ) -> impl Fn(ExecutionScope, fasync::Channel) + Send + Sync + 'static {
        let ramdisk = self.ramdisk.clone();
        move |_scope, channel| {
            let requests = ftoken::NodeTokenRequestStream::from_channel(channel);
            let ramdisk_clone = ramdisk.clone();
            ramdisk.scope.spawn(async move {
                let _ = requests
                    .try_for_each(|request| {
                        let ramdisk = ramdisk_clone.clone();
                        async move {
                            match request {
                                ftoken::NodeTokenRequest::Get { responder } => {
                                    let token = ramdisk
                                        .node_token
                                        .as_ref()
                                        .map(|t| t.duplicate_handle(zx::Rights::SAME_RIGHTS))
                                        .transpose();
                                    let res = match token {
                                        Ok(Some(t)) => Ok(t),
                                        Ok(None) => Err(zx::Status::NOT_FOUND.into_raw()),
                                        Err(s) => Err(s.into_raw()),
                                    };
                                    let _ = responder.send(res);
                                    Ok(())
                                }
                            }
                        }
                    })
                    .await;
            });
        }
    }

    pub fn block_request_handler(
        &self,
    ) -> impl Fn(ExecutionScope, fasync::Channel) + Send + Sync + 'static {
        let ramdisk = self.ramdisk.clone();
        let block_server = self.block_server.clone();
        move |_scope, channel| {
            let requests = BlockRequestStream::from_channel(channel);
            let block_server = block_server.clone();
            ramdisk.scope.spawn(async move {
                if let Err(error) = block_server.handle_requests(requests).await {
                    log::error!(error:?; "handle_requests failed");
                }
            });
        }
    }

    pub fn mapper_request_handler(
        &self,
    ) -> impl Fn(ExecutionScope, fasync::Channel) + Send + Sync + 'static {
        let ramdisk = self.ramdisk.clone();
        let block_server = self.block_server.clone();
        move |_scope, channel| {
            let requests = MapperRequestStream::from_channel(channel);
            let block_server = block_server.clone();
            ramdisk.scope.spawn(async move {
                if let Err(error) = block_server.handle_mapper_requests(requests).await {
                    log::error!(error:?; "handle_mapper_requests failed");
                }
            });
        }
    }

    pub fn serve(
        &self,
        scope: &ExecutionScope,
        server_end: fidl::endpoints::ServerEnd<fio::DirectoryMarker>,
    ) {
        let svc_dir = Simple::new();
        let block_server = self.block_server.clone();
        svc_dir
            .add_entry(
                fidl_fuchsia_hardware_ramdisk::RamdiskMarker::PROTOCOL_NAME,
                endpoint(move |_scope, channel| {
                    let block_server_clone = block_server.clone();
                    let stream = framdisk::RamdiskRequestStream::from_channel(channel);
                    block_server.session_manager().interface().scope.spawn(async move {
                        let session_manager = block_server_clone.session_manager();
                        let _ = stream
                            .try_for_each(|request| {
                                session_manager
                                    .interface()
                                    .handle_ramdisk_request(session_manager, request)
                            })
                            .await;
                    });
                }),
            )
            .unwrap();

        svc_dir
            .add_entry(
                fidl_fuchsia_storage_block::BlockMarker::PROTOCOL_NAME,
                endpoint(self.block_request_handler()),
            )
            .unwrap();

        svc_dir
            .add_entry(
                fidl_fuchsia_storage_block::MapperMarker::PROTOCOL_NAME,
                endpoint(self.mapper_request_handler()),
            )
            .unwrap();

        let dir = Simple::new();
        dir.add_entry("svc", svc_dir).unwrap();

        serve_on(dir, fio::PERM_READABLE, scope.clone(), server_end);
    }
}

impl RamdiskInner {
    fn read_impl(
        &self,
        vmo: &zx::Vmo,
        block_count: u32,
        device_block_offset: u64,
        vmo_offset: u64,
    ) -> Result<(), Status> {
        let length = block_count as u64 * self.block_size as u64;
        let offset = device_block_offset * self.block_size as u64;
        vmo.write(&self.vmo.read_to_vec(offset, length)?, vmo_offset)
    }

    fn write_impl(
        &self,
        state: &mut RamdiskState,
        vmo: &zx::Vmo,
        block_count: u32,
        device_block_offset: u64,
        vmo_offset: u64,
        fua: bool,
    ) -> Result<(), Status> {
        let block_count = block_count as u64;
        let length = (block_count * self.block_size as u64) as usize;
        let offset = device_block_offset * self.block_size as u64;

        let buf = vmo.read_to_vec(vmo_offset, length as u64)?;
        let result = self.vmo.write(&buf, offset);

        if result.is_err() {
            state.block_counts.failed += block_count;
            return result;
        }

        state.block_counts.successful += block_count;
        if let Some(count) = &mut state.pre_sleep_write_block_count {
            *count = count.saturating_sub(block_count);
        }

        // If force-unit-access was set, pretend these blocks were written and
        // flushed so that they don't get discarded if the discard feature is
        // used.
        if !fua {
            state
                .blocks_written_since_last_barrier
                .extend(device_block_offset..device_block_offset + block_count);
        }

        Ok(())
    }

    fn should_fail_requests(&self, state: &RamdiskState) -> bool {
        state.pre_sleep_write_block_count == Some(0)
            && !state.flags.contains(framdisk::RamdiskFlag::RESUME_ON_WAKE)
    }

    async fn handle_ramdisk_request(
        &self,
        session_manager: &SessionManager<Self>,
        request: framdisk::RamdiskRequest,
    ) -> Result<(), fidl::Error> {
        // Deferred requests are executed under `self.state` and completed after releasing the lock
        // so `complete_request` never writes to a session FIFO while holding `self.state`.
        match request {
            framdisk::RamdiskRequest::SetFlags { flags, responder } => {
                // If `RESUME_ON_WAKE` is cleared while asleep, fail already-queued requests
                // immediately rather than leaving them parked until `Wake`.
                let completions = {
                    let mut state = self.state.lock();
                    state.flags = flags;
                    if self.should_fail_requests(&state) {
                        self.drain_deferred_locked(&mut state)
                    } else {
                        Vec::new()
                    }
                };
                complete_requests(session_manager, completions);
                responder.send()?;
            }
            framdisk::RamdiskRequest::Wake { responder } => {
                // Discard unflushed pre-sleep blocks and reset counters before resuming deferred
                // requests so queued writes are applied on top of the post-wake disk state.
                let completions = {
                    let mut state = self.state.lock();
                    if state.flags.contains(framdisk::RamdiskFlag::DISCARD_NOT_FLUSHED_ON_WAKE) {
                        let fill = vec![0xaf; self.block_size as usize];
                        let discard_all =
                            !state.flags.contains(framdisk::RamdiskFlag::DISCARD_RANDOM);
                        for block in state
                            .blocks_written_since_last_barrier
                            .drain(..)
                            .filter(|_| discard_all || rand::random())
                        {
                            let offset = block * self.block_size as u64;
                            self.vmo.write(&fill, offset).unwrap();
                        }
                    }
                    state.block_counts =
                        framdisk::BlockWriteCounts { received: 0, successful: 0, failed: 0 };
                    state.pre_sleep_write_block_count = None;
                    self.drain_deferred_locked(&mut state)
                };
                complete_requests(session_manager, completions);
                responder.send()?;
            }
            framdisk::RamdiskRequest::SleepAfter { count, responder } => {
                // A non-zero budget resumes deferred requests in FIFO order up to `count`, leaving
                // any remaining requests or partial suffix queued once the budget reaches zero.
                let completions = {
                    let mut state = self.state.lock();
                    state.block_counts =
                        framdisk::BlockWriteCounts { received: 0, successful: 0, failed: 0 };
                    state.pre_sleep_write_block_count = Some(count);
                    if count > 0 { self.drain_deferred_locked(&mut state) } else { Vec::new() }
                };
                complete_requests(session_manager, completions);
                responder.send()?;
            }
            framdisk::RamdiskRequest::GetBlockCounts { responder } => {
                let counts = self.state.lock().block_counts;
                responder.send(&counts)?;
            }
        }
        Ok(())
    }

    fn execute_io_locked(
        &self,
        state: &mut RamdiskState,
        req: &IoRequest,
        block_count: u32,
    ) -> Result<(), Status> {
        match req.op {
            IoOp::Read => {
                self.read_impl(&req.vmo, block_count, req.device_block_offset, req.vmo_offset)
            }
            IoOp::Write { fua } => self.write_impl(
                state,
                &req.vmo,
                block_count,
                req.device_block_offset,
                req.vmo_offset,
                fua,
            ),
        }
    }

    /// Executes as much of `req` as `state.pre_sleep_write_block_count` permits.
    ///
    /// Returns `Some(status)` if `req` is complete (succeeded, failed, or canceled), or `None` if
    /// the ramdisk is asleep with `RESUME_ON_WAKE` set and the remaining suffix in `req` must be
    /// queued in `state.deferred_requests`.
    fn run_io_locked(
        &self,
        state: &mut RamdiskState,
        req: &mut IoRequest,
    ) -> Option<Result<(), Status>> {
        if state.closed {
            return Some(Err(Status::CANCELED));
        }
        if req.block_count == 0 {
            return Some(Ok(()));
        }
        let to_execute = match state.pre_sleep_write_block_count {
            Some(0) => 0,
            Some(count) if req.is_write() => (req.block_count as u64).min(count) as u32,
            _ => req.block_count,
        };
        if to_execute > 0 {
            if let Err(status) = self.execute_io_locked(state, req, to_execute) {
                return Some(Err(status));
            }
            req.advance(to_execute, self.block_size);
            if req.block_count == 0 {
                return Some(Ok(()));
            }
        }

        // Remaining blocks hit `pre_sleep_write_block_count == Some(0)`.
        if state.flags.contains(framdisk::RamdiskFlag::RESUME_ON_WAKE) {
            None
        } else {
            if req.is_write() {
                state.block_counts.failed += req.block_count as u64;
            }
            Some(Err(Status::UNAVAILABLE))
        }
    }

    /// Drains `state.deferred_requests` in FIFO order until empty or re-deferred at a zero budget,
    /// returning completions to dispatch after dropping `self.state`.
    fn drain_deferred_locked(
        &self,
        state: &mut RamdiskState,
    ) -> Vec<(RequestId, Result<(), Status>)> {
        let mut completions = Vec::new();
        while let Some(mut req) = state.deferred_requests.pop_front() {
            match self.run_io_locked(state, &mut req) {
                Some(status) => completions.push((req.request_id, status)),
                None => {
                    state.deferred_requests.push_front(req);
                    break;
                }
            }
        }
        completions
    }

    /// Handles a read or write without blocking the session FIFO thread.
    ///
    /// Keeps the shutdown check, counter and budget updates, VMO I/O, and queueing under a single
    /// `self.state` lock so concurrent FIFO sessions and `Ramdisk` FIDL handlers cannot interleave
    /// mid-request. Every call guarantees a matching `session_manager.complete_request` either
    /// inline here, when a `Ramdisk` FIDL call drains the queue, or in `Ramdisk::drop`.
    fn handle_io(
        &self,
        session_manager: &SessionManager<Self>,
        mut req: IoRequest,
        pre_barrier: bool,
    ) {
        if req.device_block_offset >= self.block_count
            || self.block_count - req.device_block_offset < req.block_count as u64
        {
            session_manager.complete_request(req.request_id, Err(Status::OUT_OF_RANGE));
            return;
        }

        let request_id = req.request_id;
        let completion = {
            let mut state = self.state.lock();
            if state.closed {
                Some(Err(Status::CANCELED))
            } else {
                if req.is_write() {
                    state.block_counts.received += req.block_count as u64;
                    if pre_barrier {
                        state.blocks_written_since_last_barrier.clear();
                    }
                }
                let result = self.run_io_locked(&mut state, &mut req);
                if result.is_none() {
                    state.deferred_requests.push_back(req);
                }
                result
            }
        };
        if let Some(status) = completion {
            session_manager.complete_request(request_id, status);
        }
    }

    fn handle_flush(&self) -> Result<(), Status> {
        let mut state = self.state.lock();
        if self.should_fail_requests(&state) {
            Err(Status::UNAVAILABLE)
        } else {
            state.blocks_written_since_last_barrier.clear();
            Ok(())
        }
    }
}

impl Interface for RamdiskInner {
    type Orchestrator = SessionManager<Self>;

    fn get_info(&self) -> Cow<'_, DeviceInfo> {
        Cow::Owned(DeviceInfo::Partition(self.partition_info.clone()))
    }

    fn spawn_session(&self, session: Arc<Session<Self>>) {
        Builder::new()
            .name("ramdisk-session".to_string())
            .spawn(move || session.run())
            .expect("failed to spawn ramdisk-session thread");
    }

    fn on_requests(&self, requests: &[Request]) {
        let Some(session_manager) = self.session_manager.upgrade() else {
            return;
        };
        for request in requests {
            match request.operation {
                Operation::Read { device_block_offset, block_count, vmo_offset, .. } => {
                    self.handle_io(
                        &session_manager,
                        IoRequest {
                            request_id: request.request_id,
                            vmo: request.vmo.clone().expect("vmo is always present for Read"),
                            device_block_offset,
                            block_count,
                            vmo_offset,
                            op: IoOp::Read,
                        },
                        /* pre_barrier */ false,
                    );
                }
                Operation::Write {
                    device_block_offset, block_count, vmo_offset, options, ..
                } => {
                    self.handle_io(
                        &session_manager,
                        IoRequest {
                            request_id: request.request_id,
                            vmo: request.vmo.clone().expect("vmo is always present for Write"),
                            device_block_offset,
                            block_count,
                            vmo_offset,
                            op: IoOp::Write {
                                fua: options.flags.contains(WriteFlags::FORCE_ACCESS),
                            },
                        },
                        options.flags.contains(WriteFlags::PRE_BARRIER),
                    );
                }
                Operation::Flush => {
                    session_manager.complete_request(request.request_id, self.handle_flush());
                }
                Operation::Trim { .. }
                | Operation::CloseVmo
                | Operation::StartDecompressedRead { .. }
                | Operation::ContinueDecompressedRead { .. } => {
                    session_manager
                        .complete_request(request.request_id, Err(Status::NOT_SUPPORTED));
                }
            }
        }
    }
}
