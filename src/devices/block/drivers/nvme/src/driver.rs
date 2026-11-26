// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! DFv2 NVMe driver entry point, outgoing VFS volume service hosting, and deadlock-free stop.

use crate::controller::{AcquiredResources, DriverMmio, NVME_PCI_BAR, NvmeController, map_bar0};
use crate::io_processor::{IoProcessorDropGuard, map_fidl_err};
use crate::namespace::{Namespace, NamespaceServer};
use fdf_component::{
    Driver, DriverContext, DriverError, Node, NodeBuilder, ServiceInstance, ServiceOffer,
};
use fidl::endpoints::{ClientEnd, RequestStream as _, ServerEnd, ServiceMarker as _};
use fidl_fuchsia_driver_framework::NodeControllerMarker;
use fidl_fuchsia_driver_token::NodeTokenRequestStream;
use fidl_fuchsia_hardware_block_volume as fvolume;
use fidl_fuchsia_inspect::InspectSinkMarker;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_block::{BlockRequestStream, MapperRequestStream};
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci as fpci;
use fuchsia_async::{self as fasync, Scope, ScopeHandle, Timer};
use fuchsia_inspect::Inspector;
use futures::future::{FusedFuture as _, FutureExt as _};
use futures::select_biased;
use log::{debug, error, warn};
use std::pin::pin;
use std::sync::Arc;
use vfs::directory::helper::DirectlyMutable as _;
use vfs::execution_scope::ExecutionScope;
use zx::{BootDuration, BootInstant, Event, Status};

/// Bounded drain deadline in `NvmeDriver::stop` while waiting for active namespace I/O (`5 s`).
const NAMESPACE_DRAIN_TIMEOUT: BootDuration = BootDuration::from_seconds(5);

#[derive(Clone, Copy)]
enum VolumeEndpoint {
    Volume,
    Mapper,
    Token,
}

fn build_volume_instance_dir(
    ns_server: &Arc<NamespaceServer>,
    node_token: &Option<Arc<Event>>,
    service_scope: &ScopeHandle,
) -> Arc<vfs::directory::immutable::Simple> {
    let instance_dir = vfs::directory::immutable::simple();
    for &(member, kind) in &[
        ("volume", VolumeEndpoint::Volume),
        ("mapper", VolumeEndpoint::Mapper),
        ("token", VolumeEndpoint::Token),
    ] {
        let ns = Arc::clone(ns_server);
        let token = node_token.clone();
        let service_scope = service_scope.clone();
        instance_dir
            .add_entry(
                member,
                vfs::service::endpoint(move |_vfs_scope, channel| {
                    let ns = Arc::clone(&ns);
                    let token = token.clone();
                    service_scope.spawn(async move {
                        let request = match kind {
                            VolumeEndpoint::Volume => fvolume::ServiceRequest::Volume(
                                BlockRequestStream::from_channel(channel),
                            ),
                            VolumeEndpoint::Mapper => fvolume::ServiceRequest::Mapper(
                                MapperRequestStream::from_channel(channel),
                            ),
                            VolumeEndpoint::Token => fvolume::ServiceRequest::Token(
                                NodeTokenRequestStream::from_channel(channel),
                            ),
                        };
                        ns.serve_volume_service(request, token.as_deref()).await;
                    });
                }),
            )
            .expect("unique volume service member");
    }
    instance_dir
}

/// DFv2 NVMe driver entry point and owned framework handles.
pub struct NvmeDriver {
    // Must remain declared BEFORE `outgoing_scope`, `service_scope`, and `controller` so Rust's
    // top-to-bottom field drop order wakes any blocked session or `Mapper` pager threads and
    // quarantines live I/O DMA before `service_scope` synchronously joins `Mapper` pager threads
    // and `controller` drops.
    _io_drop_guard: IoProcessorDropGuard<DriverMmio>,
    outgoing_scope: ExecutionScope,
    service_scope: Scope,
    controller: Arc<NvmeController>,
    _inspect_scope: Scope,
    _parent_node: Node,
    _root_node: Node,
    _root_controller: ClientEnd<NodeControllerMarker>,
    _namespace_controllers: Vec<ClientEnd<NodeControllerMarker>>,
}

impl NvmeDriver {
    /// Returns the controller instance.
    #[cfg(test)]
    pub fn controller(&self) -> &Arc<NvmeController> {
        &self.controller
    }

    /// Returns the driver's [`Inspector`].
    #[cfg(test)]
    pub fn inspector(&self) -> &Inspector {
        self.controller.inspector()
    }

    fn publish_inspect(
        context: &DriverContext,
        inspector: &Inspector,
        inspect_scope: &Scope,
    ) -> Result<(), Status> {
        let client: ClientEnd<InspectSinkMarker> =
            context.incoming.connect_protocol().map_err(|err| {
                error!("Failed to connect to InspectSink: {err}");
                Status::INTERNAL
            })?;
        crate::inspect::publish_inspect(client, Self::NAME, inspector, inspect_scope)
    }

    fn connect_pci(context: &DriverContext) -> Result<Client<fpci::Device>, Status> {
        let service: ServiceInstance<fpci::Service> =
            context.incoming.service().instance("pci").connect_next().map_err(|err| {
                error!("Failed to connect to PCI service instance: {err}");
                Status::NOT_FOUND
            })?;
        let (client_end, server_end) = fidl_next::fuchsia::create_channel();
        service.device(server_end).map_err(|err| {
            error!("Failed to connect to PCI device protocol: {err}");
            Status::NOT_FOUND
        })?;
        Ok(client_end.spawn())
    }

    async fn acquire_pci_resources(context: &DriverContext) -> Result<AcquiredResources, Status> {
        let pci = Self::connect_pci(context)?;
        let bar = pci.get_bar(NVME_PCI_BAR).await.map_err(map_fidl_err)??.result;
        let fpci::BarResult::Vmo(vmo) = bar.result else {
            return Err(Status::WRONG_TYPE);
        };
        let bar0_mmio = map_bar0(vmo, bar.size)?;
        let bti = pci.get_bti(0).await.map_err(map_fidl_err)??.bti;
        Ok(AcquiredResources { pci, bar0_mmio, bti })
    }

    async fn terminate_all_namespaces(namespaces: &[(u32, Arc<NamespaceServer>)]) {
        let tasks: Vec<_> = namespaces
            .iter()
            .map(|(_nsid, ns_server)| {
                let ns = Arc::clone(ns_server);
                fasync::unblock(move || ns.terminate())
            })
            .collect();
        for task in tasks {
            task.await;
        }
    }
}

impl Driver for NvmeDriver {
    const NAME: &str = "nvme";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let node_token = context.take_node_token().map(Arc::new);
        let parent_node = context.take_node()?;
        let resources = Self::acquire_pci_resources(&context).await?;

        let (root_node_client, root_controller) = parent_node
            .add_owned_child(NodeBuilder::new(Self::NAME).build())
            .await
            .map_err(|status| {
                error!("Failed to add nvme root child node: {status}");
                DriverError::from(status)
            })?;
        let root_node = Node::from(root_node_client.into_proxy());

        let controller = NvmeController::init(resources).await?;

        let inspect_scope = Scope::new_with_name("nvme-inspect");
        if let Err(status) = Self::publish_inspect(&context, controller.inspector(), &inspect_scope)
        {
            warn!("Failed to publish InspectSink, continuing without remote inspect: {status}");
        }

        let Some(outgoing_dir) = context.start_args.outgoing_dir.take() else {
            error!("Tried to serve on outgoing directory but it wasn't available");
            controller.teardown().await;
            return Err(Status::INVALID_ARGS.into());
        };
        let outgoing_dir = ServerEnd::<fio::DirectoryMarker>::new(outgoing_dir.into_untyped());

        let service_scope = Scope::new_with_name("nvme-volume-services");
        let service_handle = service_scope.to_handle();

        let outgoing_root = vfs::directory::immutable::simple();
        let svc_dir = vfs::directory::immutable::simple();
        let volume_service_dir = vfs::directory::immutable::simple();
        svc_dir
            .add_entry(fvolume::ServiceMarker::SERVICE_NAME, volume_service_dir.clone())
            .expect("unique volume service dir");
        outgoing_root.add_entry("svc", svc_dir).expect("unique svc dir");

        for (nsid, ns_server) in controller.namespaces() {
            let ns_name = Namespace::name(*nsid);
            volume_service_dir
                .add_entry(
                    &ns_name,
                    build_volume_instance_dir(ns_server, &node_token, &service_handle),
                )
                .expect("unique namespace service instance");
        }

        let outgoing_scope = ExecutionScope::new();
        vfs::directory::serve_on(
            outgoing_root,
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE,
            outgoing_scope.clone(),
            outgoing_dir,
        );

        // Bind `io_drop_guard` after `service_scope` and `outgoing_scope` so reverse-declaration
        // drop order aborts any blocked session/mapper threads first if `start` is cancelled while
        // awaiting `add_child`.
        let io_drop_guard = controller.create_drop_guard();

        let mut namespace_controllers = Vec::with_capacity(controller.namespaces().len());
        for (nsid, _ns_server) in controller.namespaces() {
            let ns_name = Namespace::name(*nsid);
            let offer = ServiceOffer::<fvolume::ServiceMarker>::new()
                .named_default_instance(ns_name.clone())
                .build_zircon_offer();
            let child_args = NodeBuilder::new(ns_name.clone()).add_offer(offer).build();
            match root_node.add_child(child_args).await {
                Ok(ns_controller) => namespace_controllers.push(ns_controller),
                Err(status) => {
                    error!("Failed to add child node {ns_name}: {status}");
                    outgoing_scope.shutdown();
                    outgoing_scope.wait().await;
                    Self::terminate_all_namespaces(controller.namespaces()).await;
                    controller.teardown().await;
                    service_scope.cancel().await;
                    Self::terminate_all_namespaces(controller.namespaces()).await;
                    controller.release_bti_quarantine();
                    return Err(status.into());
                }
            }
        }

        Ok(Self {
            _io_drop_guard: io_drop_guard,
            outgoing_scope,
            service_scope,
            controller,
            _inspect_scope: inspect_scope,
            _parent_node: parent_node,
            _root_node: root_node,
            _root_controller: root_controller,
            _namespace_controllers: namespace_controllers,
        })
    }

    async fn stop(self) {
        debug!("Preparing to stop NVMe driver");

        // 1. Shut down the outgoing VFS directory scope so no new `Volume`, `Mapper`, or `Token`
        //    directory opens can arrive, while keeping `service_scope` alive so active
        //    `MapperSession` pager threads are not synchronously joined on `LocalExecutor` before
        //    wedged hardware commands have been drained or aborted.
        self.outgoing_scope.shutdown();
        self.outgoing_scope.wait().await;

        let mut terminate_fut =
            pin!(Self::terminate_all_namespaces(self.controller.namespaces()).fuse());

        // 2. Wait up to a bounded deadline for active sessions and any remaining internal I/O
        //    commands to drain while the I/O interrupt thread and watchdog are still active.
        let drain_deadline = BootInstant::after(NAMESPACE_DRAIN_TIMEOUT);
        let sessions_drained = if self.controller.is_removed_or_fatal() {
            false
        } else {
            let mut timeout_fut = pin!(Timer::new(drain_deadline).fuse());
            select_biased! {
                _ = terminate_fut => true,
                _ = timeout_fut => {
                    warn!("Timed out waiting for namespace sessions to drain before teardown");
                    false
                }
            }
        };

        self.controller.io_processor().close_submissions();
        let drained = if sessions_drained && !self.controller.is_removed_or_fatal() {
            self.controller.io_processor().wait_until_drained_or_halted(drain_deadline).await
                && !self.controller.is_removed_or_fatal()
        } else {
            false
        };

        // 3. Stop the I/O interrupt thread and watchdog, delete I/O queues when healthy and
        //    drained, perform normal NVMe controller shutdown and DMA teardown, and fail any wedged
        //    in-flight FIFO and `Mapper` requests with `Status::PEER_CLOSED`.
        self.controller.stop_controller(drained).await;

        // 4. Now that submissions are closed and any wedged `Mapper` reads have been failed,
        //    cancelling `service_scope` drops active `Block` and `Mapper` tasks without blocking
        //    `LocalExecutor` on wedged pager threads.
        self.service_scope.to_handle().cancel().await;

        if !terminate_fut.is_terminated() {
            terminate_fut.await;
        }

        // 5. Terminate any session opened on an already-connected `Block` stream between step 1 and
        //    step 4 (matching `ufs`). Because submissions were closed in step 2, any such session
        //    cannot have hardware I/O in flight and terminates immediately.
        Self::terminate_all_namespaces(self.controller.namespaces()).await;

        // 6. Sweep BTI quarantine again once `service_scope` and all namespace sessions have
        //    completed teardown, releasing any quarantined `PinnedBufferAllocator` PMTs dropped
        //    during step 4 or step 5 after `stop_controller` confirmed DMA halted.
        self.controller.release_bti_quarantine();
    }
}
