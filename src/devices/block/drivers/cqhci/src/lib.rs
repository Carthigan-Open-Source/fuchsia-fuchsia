// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::pin::pin;
use std::rc::Rc;
use std::sync::{Arc, Weak};

use crate::command_queue::{CommandQueue, CommandQueueHost, ResumeHandle, TaskStatusReceiver};
use crate::partition::EmmcPartition;
use block_server::callback_interface::SessionManager;
use block_server::{BlockServer, RequestId};
use cqhci_config::Config;
use fdf_component::{Driver, DriverContext, DriverError, Node, ServiceInstance, driver_register};
use fdf_fidl::DriverChannel;
use fdf_power::{Suspendable, SuspendableDriver};
use fidl::endpoints::{ServiceMarker as _, ServiceRequest as _};
use fidl_fuchsia_driver_token as ftoken;
use fidl_fuchsia_hardware_block_volume as fvolume;
use fidl_fuchsia_hardware_inlineencryption as finlineencryption;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_power_system as fpower;
use fidl_fuchsia_storage_block as fblock;
use fidl_fuchsia_storage_block::BlockInfo;
use fidl_next::DiscoverableService as _;
use fidl_next_fuchsia_hardware_cqhci::{self as cqhci, EmmcPartitionId};
use fidl_next_fuchsia_hardware_inlineencryption as finlineencryption_next;
use fidl_next_fuchsia_hardware_rpmb as rpmb;
use fuchsia_async as fasync;
use fuchsia_async::scope::ScopeActiveGuard;
use fuchsia_async::{Scope, ScopeHandle};
use fuchsia_component::directory::Directory as _;
use fuchsia_component::server::{FidlServiceMember, ServiceFs};
use fuchsia_sync::Mutex;
use futures::{FutureExt as _, StreamExt as _};
use log::{debug, error, info, warn};

mod command_queue;
mod partition;
mod transfer_manager;

#[cfg(test)]
mod tests;

pub fn partition_name(id: EmmcPartitionId) -> &'static str {
    match id {
        EmmcPartitionId::UserDataPartition => "user",
        EmmcPartitionId::BootPartition1 => "boot1",
        EmmcPartitionId::BootPartition2 => "boot2",
    }
}

async fn handle_token_requests(
    token: Rc<zx::Event>,
    mut requests: ftoken::NodeTokenRequestStream,
) -> Result<(), anyhow::Error> {
    while let Some(request) = requests.next().await {
        match request? {
            ftoken::NodeTokenRequest::Get { responder } => {
                responder.send(
                    token.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(zx::Status::into_raw),
                )?;
            }
        }
    }
    Ok(())
}

/// Probes upstream `inline_crypto` service member presence without opening a persistent
/// `DriverDevice` channel when unsupported or unused.
async fn probe_inline_encryption_support(incoming: &fdf_component::Incoming) -> bool {
    let path = format!(
        "/svc/{}/{}/inline_crypto",
        cqhci::Service::SERVICE_NAME,
        fuchsia_component::DEFAULT_SERVICE_INSTANCE,
    );
    let (client_end, server_end) = fidl::endpoints::create_endpoints::<fio::NodeMarker>();
    if incoming.open(&path, fio::Flags::PROTOCOL_NODE, server_end.into_channel()).is_err() {
        return false;
    }
    client_end.into_proxy().query().await.is_ok()
}

/// Returns false if further `evict_key_slot` calls on `client` would be futile
/// (e.g. upstream returned `ZX_ERR_NOT_SUPPORTED` or closed the channel).
async fn evict_slot_best_effort(
    client: &fidl_next::Client<finlineencryption_next::DriverDevice, DriverChannel>,
    slot: u8,
) -> bool {
    match client.evict_key_slot(slot).await {
        Ok(Ok(_)) => true,
        Ok(Err(status)) => {
            if status == zx::Status::NOT_SUPPORTED {
                return false;
            }
            warn!("Failed to evict key slot {slot}: {status}");
            true
        }
        Err(err) => {
            if !matches!(
                err,
                fidl_next::Error::Protocol(
                    fidl_next::ProtocolError::PeerClosed
                        | fidl_next::ProtocolError::PeerClosedWithEpitaph(_)
                )
            ) {
                warn!(err:?; "Transport error when evicting key slot {slot}");
            }
            false
        }
    }
}

/// Manages per-client `fuchsia.hardware.inlineencryption.Device` connections.
///
/// Uses a dedicated sibling [`Scope`] (separate from `CqhciDriver::scope`) with
/// [`ScopeActiveGuard`] cooperative cancellation so driver teardown drains `CqhciDriver::scope` and
/// active block I/O before evicting hardware key slots and waiting for `EvictKeySlot` to finish.
struct InlineEncryptionManager {
    service: ServiceInstance<cqhci::Service>,
    partition_server: Arc<PartitionServer>,
    scope: ScopeHandle,
}

impl InlineEncryptionManager {
    fn new(
        service: ServiceInstance<cqhci::Service>,
        partition_server: Arc<PartitionServer>,
    ) -> (Self, Scope) {
        let scope = Scope::new_with_name("inline_encryption");
        let handle = scope.to_handle();
        (Self { service, partition_server, scope: handle }, scope)
    }

    fn spawn_connection_handler(self: &Arc<Self>, stream: finlineencryption::DeviceRequestStream) {
        let Some(guard) = self.scope.active_guard() else {
            return;
        };
        let this = Arc::clone(self);
        self.scope.spawn(async move {
            this.run_connection(guard, stream).await;
        });
    }

    async fn run_connection(
        self: Arc<Self>,
        guard: ScopeActiveGuard,
        stream: finlineencryption::DeviceRequestStream,
    ) {
        // Avoid opening an upstream DriverDevice channel if shutdown cancelled the scope before
        // this task was first polled.
        if guard.is_cancelled() {
            return;
        }
        let (client_end, server_end) = fdf_fidl::create_channel();
        if let Err(error) = self.service.inline_crypto(server_end) {
            error!(error:?; "Failed to connect to InlineCrypto protocol");
            return;
        }
        let (client, join_handle) = client_end.spawn_full();
        let mut programmed_slots = Vec::new();
        if let Err(error) =
            self.serve_requests(&guard, &client, &mut programmed_slots, stream).await
            && !error.is_closed()
        {
            warn!(error:?; "Inline encryption FIDL error");
        }
        // `stream` has been dropped, so the downstream `Device` channel is now closed.
        if !programmed_slots.is_empty() {
            // If driver shutdown cancels the scope, `CommandQueue` and `PartitionServer` have
            // already drained, so we can skip `Epoch::global()` (which is shared across the driver
            // host) and evict slots immediately.
            futures::future::select(
                pin!(self.partition_server.server.revoke_key_slots(&programmed_slots)),
                pin!(guard.on_cancel()),
            )
            .await;
            for slot in programmed_slots {
                if !evict_slot_best_effort(&client, slot).await {
                    break;
                }
            }
        }
        drop(client);
        let _ = join_handle.await;
        drop(guard);
    }

    async fn serve_requests(
        &self,
        guard: &ScopeActiveGuard,
        client: &fidl_next::Client<finlineencryption_next::DriverDevice, DriverChannel>,
        programmed_slots: &mut Vec<u8>,
        mut stream: finlineencryption::DeviceRequestStream,
    ) -> Result<(), fidl::Error> {
        let mut cancelled = pin!(guard.on_cancel().fuse());
        loop {
            let request = futures::select_biased! {
                () = cancelled => return Ok(()),
                req = stream.next().fuse() => match req {
                    Some(req) => req?,
                    None => return Ok(()),
                },
            };
            match request {
                finlineencryption::DeviceRequest::ProgramKey {
                    wrapped_key,
                    data_unit_size,
                    responder,
                } => match client.program_key_slot(wrapped_key, data_unit_size).await {
                    Ok(Ok(response)) => {
                        let slot = response.slot;
                        match self.partition_server.server.register_key_slot(slot) {
                            Ok(key_token) => {
                                if !programmed_slots.contains(&slot) {
                                    programmed_slots.push(slot);
                                }
                                responder.send(Ok(key_token))?;
                            }
                            Err(status) => {
                                error!(status:?; "Failed to register key slot {slot}");
                                if !programmed_slots.contains(&slot) {
                                    evict_slot_best_effort(client, slot).await;
                                }
                                responder.send(Err(status.into_raw()))?;
                            }
                        }
                    }
                    Ok(Err(status)) => {
                        if status == zx::Status::NO_RESOURCES {
                            debug!("ProgramKeySlot exhausted hardware slots");
                        } else {
                            warn!("ProgramKeySlot failed: {status}");
                        }
                        responder.send(Err(status.into_raw()))?;
                    }
                    Err(error) => {
                        error!(error:?; "Transport error when sending ProgramKeySlot");
                        let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                        return Ok(());
                    }
                },
                finlineencryption::DeviceRequest::DeriveRawSecret { wrapped_key, responder } => {
                    match client.derive_raw_secret(wrapped_key).await {
                        Ok(Ok(response)) => responder.send(Ok(&response.secret))?,
                        Ok(Err(status)) => {
                            warn!("DeriveRawSecret failed: {status}");
                            responder.send(Err(status.into_raw()))?;
                        }
                        Err(error) => {
                            error!(error:?; "Transport error when sending DeriveRawSecret");
                            let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

struct PartitionServer {
    server: BlockServer<SessionManager<EmmcPartition>>,
}

impl PartitionServer {
    fn new(
        block_info: BlockInfo,
        partition: EmmcPartitionId,
        command_queue: Weak<CommandQueue>,
    ) -> Self {
        Self {
            server: BlockServer::new(
                block_info.block_size,
                Arc::new(SessionManager::new(
                    Arc::new(EmmcPartition::new(partition, command_queue, block_info)),
                    block_info.block_size,
                )),
            ),
        }
    }

    fn shutdown(&self) {
        self.server.session_manager().terminate();
    }
}

impl TaskStatusReceiver for PartitionServer {
    fn complete(&self, request_id: RequestId, status: Result<(), zx::Status>) {
        self.server.session_manager().complete_request(request_id, status);
    }
}

struct CqhciDriver {
    _node: Node,
    // This scope handles incoming FIDL requests.  Tasks in this scope may retain strong references
    // to [`Self::command_queue`].
    scope: Scope,
    partitions: Arc<Mutex<BTreeMap<String, Arc<PartitionServer>>>>,
    command_queue: Arc<CommandQueue>,
    inline_encryption_scope: Option<Scope>,
    resume_handle: Cell<Option<ResumeHandle>>,
    suspend_enabled: bool,
}

driver_register!(Suspendable<CqhciDriver>);

#[cfg(test)]
pub(crate) static SHUTTING_DOWN_FLAG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

struct RpmbService {
    scope: Scope,
    command_queue: Weak<CommandQueue>,
}

impl rpmb::ServiceHandler for RpmbService {
    fn device(&self, server_end: fidl_next::ServerEnd<rpmb::Rpmb>) {
        if let Some(command_queue) = self.command_queue.upgrade() {
            server_end.spawn_on(RpmbConnection { command_queue }, &self.scope);
        }
    }
}

struct RpmbConnection {
    command_queue: Arc<CommandQueue>,
}

impl rpmb::RpmbServerHandler for RpmbConnection {
    async fn get_device_info(
        &mut self,
        responder: fidl_next::Responder<rpmb::rpmb::GetDeviceInfo>,
    ) {
        match self.command_queue.get_rpmb_info().await {
            Ok(info) => {
                if let Err(error) = responder.respond(info).await {
                    log::warn!(error:?; "Failed to send rpmb GetDeviceInfo response");
                }
            }
            Err(status) => {
                log::warn!("Failed to get rpmb info: {}", status);
            }
        }
    }

    async fn request(
        &mut self,
        request: fidl_next::Request<rpmb::rpmb::Request>,
        responder: fidl_next::Responder<rpmb::rpmb::Request>,
    ) {
        self.command_queue.rpmb_request(
            request.payload().request,
            async |result: Result<(), zx::Status>| {
                if let Err(error) = match result {
                    Ok(()) => responder.respond(()).await,
                    Err(status) => responder.respond_err(status).await,
                } {
                    log::warn!(error:?; "Failed to send rpmb response");
                };
            },
        );
    }
}

#[cfg(not(test))]
fn get_cqhci_client(
    service: &ServiceInstance<cqhci::Service>,
) -> Result<Box<dyn CommandQueueHost>, zx::Status> {
    let (cqhci_client_end, cqhci_server_end) = fdf_fidl::create_channel();
    service.cqhci(cqhci_server_end).map_err(|error| {
        error!(error:?; "Failed to connect to Cqhci protocol");
        zx::Status::INVALID_ARGS
    })?;
    Ok(Box::new(cqhci_client_end.spawn()))
}

/// Inject a fake instance of CommandQueueHost for testing hooks.
/// We do this in order to substitute fake MMIOs for testing purposes.
#[cfg(test)]
fn get_cqhci_client(
    _service: &ServiceInstance<cqhci::Service>,
) -> Result<Box<dyn CommandQueueHost>, zx::Status> {
    Ok(tests::TestCommandQueueHost::global())
}

impl Driver for CqhciDriver {
    const NAME: &str = "cqhci";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let config = context.take_config::<Config>().map_err(|error| {
            error!(error:?; "Failed to take config");
            error
        })?;
        info!(config:?; "cqhci driver starting");
        let suspend_enabled = config.suspend_enabled;
        let (cqhci_service, cqhci, rpmb) = {
            let service: ServiceInstance<cqhci::Service> =
                context.incoming.service().connect_next().inspect_err(|status| {
                    error!(status:?; "Failed to connect to Cqhci service");
                })?;
            let (rpmb_client_end, rpmb_server_end) = fdf_fidl::create_channel();
            service.rpmb(rpmb_server_end).map_err(|error| {
                error!(error:?; "Failed to connect to Rpmb protocol");
                zx::Status::INVALID_ARGS
            })?;
            let rpmb = rpmb_client_end.spawn();
            let cqhci = get_cqhci_client(&service)?;
            (service, cqhci, rpmb)
        };

        let host_info = cqhci.info().await.inspect_err(|status| {
            error!(status:?; "Failed to get host info");
        })?;

        if suspend_enabled && let Some(token) = context.take_power_element_token() {
            configure_power_management(&context, token).await.inspect_err(|error| {
                error!(error:?; "Failed to configure power management");
            })?;
            info!("Configured power management successfully (cqhci)");
        }

        let mut fs = ServiceFs::new();
        let scope = Scope::new();
        let vmar = context.vmar();

        let (command_queue, partitions_by_id) = CommandQueue::initialize(
            &vmar,
            cqhci,
            rpmb,
            host_info,
            move |weak_cq, host_info, device_flags| {
                let mut partitions = BTreeMap::new();
                for partition in &host_info.partitions {
                    let block_info = fblock::BlockInfo {
                        block_count: partition.block_count,
                        block_size: partition.block_size,
                        max_transfer_size: host_info.sdmmc_host_info.max_transfer_size,
                        flags: device_flags,
                    };
                    let partition_server =
                        Arc::new(PartitionServer::new(block_info, partition.id, weak_cq.clone()));
                    partitions.insert(partition.id, partition_server);
                }
                partitions
            },
        )
        .await
        .inspect_err(|error| {
            error!(error:?; "Failed to initialize command queueing");
        })?;

        let supports_inline_encryption = if command_queue.supports_inline_crypto() {
            let available = probe_inline_encryption_support(&context.incoming).await;
            if !available {
                warn!(
                    "Controller supports inline encryption, \
                     but parent InlineCrypto service is unavailable"
                );
            }
            available
        } else {
            false
        };
        let (inline_encryption, inline_encryption_scope) = supports_inline_encryption
            .then(|| partitions_by_id.get(&EmmcPartitionId::UserDataPartition).cloned())
            .flatten()
            .map(|user_partition| {
                let (manager, scope) = InlineEncryptionManager::new(cqhci_service, user_partition);
                (Arc::new(manager), scope)
            })
            .unzip();

        let mut partitions = BTreeMap::new();
        {
            let mut svc_dir = fs.dir("svc");
            let mut volume_service_dir = svc_dir.dir(fvolume::ServiceMarker::SERVICE_NAME);
            for (id, partition) in partitions_by_id {
                let name = partition_name(id);
                let mut instance_dir = volume_service_dir.dir(name);
                let register = move |request| (request, name.to_string());
                let expose_inline_encryption =
                    id == EmmcPartitionId::UserDataPartition && inline_encryption.is_some();
                for &member in fvolume::ServiceRequest::member_names() {
                    if member != "inline_encryption" || expose_inline_encryption {
                        instance_dir
                            .add_service_at(member, FidlServiceMember::new(register, member));
                    }
                }
                partitions.insert(name.to_string(), partition);
            }
        }
        let partitions = Arc::new(Mutex::new(partitions));
        let partitions_clone = partitions.clone();

        fs.dir("svc").add_fidl_next_service_instance::<rpmb::Service, _>(
            "default",
            RpmbService { scope: scope.new_child(), command_queue: Arc::downgrade(&command_queue) },
        );

        context.serve_outgoing(&mut fs)?;

        let node = context.take_node()?;
        let node_token = context.take_node_token().map(Rc::new);
        let driver = CqhciDriver {
            _node: node,
            scope,
            partitions,
            command_queue,
            inline_encryption_scope,
            resume_handle: Cell::default(),
            suspend_enabled,
        };
        driver.scope.spawn_local(async move {
            fs.for_each_concurrent(None, move |(request, partition_name)| {
                let partitions_clone = partitions_clone.clone();
                let node_token = node_token.clone();
                let inline_encryption = inline_encryption.clone();
                async move {
                    match request {
                        fvolume::ServiceRequest::Volume(requests) => {
                            let partition = partitions_clone.lock().get(&partition_name).cloned();
                            if let Some(partition_server) = partition {
                                if let Err(error) =
                                    partition_server.server.handle_requests(requests).await
                                {
                                    error!(
                                        error:?;
                                        "Failed to handle requests for part {partition_name}"
                                    );
                                }
                            } else {
                                error!("Invalid partition {partition_name}");
                            }
                        }
                        fvolume::ServiceRequest::Mapper(requests) => {
                            let partition = partitions_clone.lock().get(&partition_name).cloned();
                            if let Some(partition_server) = partition {
                                if let Err(error) =
                                    partition_server.server.handle_mapper_requests(requests).await
                                {
                                    error!(
                                        error:?;
                                        "Failed to handle mapper requests \
                                         for part {partition_name}"
                                    );
                                }
                            } else {
                                error!("Invalid partition {partition_name}");
                            }
                        }
                        fvolume::ServiceRequest::InlineEncryption(requests) => {
                            if let Some(manager) = &inline_encryption {
                                manager.spawn_connection_handler(requests);
                            } else {
                                error!("Inline encryption not supported by part {partition_name}");
                            }
                        }
                        fvolume::ServiceRequest::Token(stream) => {
                            if let Some(token) = node_token {
                                if let Err(error) = handle_token_requests(token, stream).await {
                                    error!(
                                        error:?;
                                        "Failed to handle token requests \
                                            for part {partition_name}"
                                    );
                                }
                            } else {
                                error!("Node token wasn't provided by framework");
                            }
                        }
                    }
                }
            })
            .await;
        });

        info!("cqhci driver started");
        Ok(driver)
    }

    async fn stop(self) {
        info!("cqhci driver stopping");
        #[cfg(test)]
        SHUTTING_DOWN_FLAG.store(true, std::sync::atomic::Ordering::SeqCst);

        let Self {
            _node,
            scope,
            partitions,
            command_queue,
            inline_encryption_scope,
            resume_handle,
            suspend_enabled: _,
        } = self;
        // This will resume if currently suspended.
        let resume_handle = resume_handle.take();
        if let Some(resume_handle) = resume_handle {
            let _ = resume_handle.resume().await;
        }
        command_queue.shutdown().await;
        debug!("cqhci shut down");

        // Cancel FIDL request handling before terminating sessions so new OpenSession calls cannot
        // race SessionManager::terminate().
        scope.cancel().await;
        debug!("scope cancelled");

        {
            let partitions = std::mem::take(&mut *partitions.lock());
            for (_, partition_server) in partitions {
                fasync::unblock(move || {
                    partition_server.shutdown();
                })
                .await;
            }
        }
        debug!("sessions closed");

        if let Some(inline_encryption_scope) = inline_encryption_scope {
            inline_encryption_scope.cancel().await;
        }
        debug_assert!(Arc::strong_count(&command_queue) == 1);
        command_queue.unpin_buffers();
        info!("cqhci driver stopped");
    }
}

impl SuspendableDriver for CqhciDriver {
    async fn suspend(&self) {
        match self.command_queue.suspend().await {
            Ok(resume_handle) => {
                self.resume_handle.set(Some(resume_handle));
            }
            Err(error) => {
                error!(error:?; "Failed to suspend CQHCI");
            }
        }
    }

    async fn resume(&self) {
        let resume_handle = self.resume_handle.take();
        if let Some(resume_handle) = resume_handle {
            if let Err(error) = resume_handle.resume().await {
                error!(error:?; "Failed to resume CQHCI");
            }
        } else {
            warn!("Nothing to resume because not suspended");
        }
    }

    fn suspend_enabled(&self) -> bool {
        self.suspend_enabled
    }
}

/// Sets up the command queuing driver as the main dependency for the CPU element so that we
/// properly record this driver as needing to be functioning in order to handle blob page requests
/// (which most executable code relies on).  When command queuing is enabled, it is the top-level
/// driver so it is responsible for setting up this relationship.  The command queuing driver is the
/// root of a dependency tree (i.e. it is dependent on its parent driver and it might have further
/// dependencies) which the power framework manages.
async fn configure_power_management(
    context: &DriverContext,
    token: zx::Event,
) -> Result<(), zx::Status> {
    let cpu_element_manager =
        context.incoming.connect_protocol::<fpower::CpuElementManagerProxy>()?;
    cpu_element_manager
        .add_execution_state_dependency(
            fpower::CpuElementManagerAddExecutionStateDependencyRequest {
                dependency_token: Some(token),
                power_level: Some(1),
                ..Default::default()
            },
        )
        .await
        .map_err(|error| {
            error!(error:?; "CpuElementManager FIDL error");
            zx::Status::INTERNAL
        })?
        .map_err(|error| {
            error!(error:?; "CpuElementManager domain error");
            match error {
                fpower::AddExecutionStateDependencyError::InvalidArgs => zx::Status::INVALID_ARGS,
                fpower::AddExecutionStateDependencyError::BadState => zx::Status::BAD_STATE,
                _ => zx::Status::INTERNAL,
            }
        })
}
