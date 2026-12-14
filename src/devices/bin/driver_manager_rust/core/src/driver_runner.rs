// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::bootup_tracker::BootupTracker;
use crate::driver_host_runner::DriverHostRunner;
use crate::memory_attribution::MemoryAttributor;
use crate::offer_injection::OfferInjector;
use crate::runner::Runner;
use crate::{DriverRunnerBridge, LoaderServiceFactory, perform_bfs, to_collection};
use driver_manager_bind::BindManagerHandle;
use driver_manager_composite::CompositeNodeSpecManager;
use driver_manager_devfs::Devfs;
use driver_manager_driver_host::{DriverHost, DriverHostComponent};
use driver_manager_node::Node;
use driver_manager_shutdown::NodeRemovalTracker;
use driver_manager_types::Collection;
use driver_manager_utils::DictionaryUtil;
use fidl::endpoints::{ServerEnd, create_endpoints};
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_decl as fdecl;
use fidl_fuchsia_driver_crash as fcrash;
use fidl_fuchsia_driver_development as fdd;
use fidl_fuchsia_driver_framework as fdf;
use fidl_fuchsia_driver_host as fdh;
use fidl_fuchsia_driver_index as fdi;
use fidl_fuchsia_driver_token as fdt;
use fidl_fuchsia_io as fio;
use fuchsia_async as fasync;
use fuchsia_component::client::connect_to_protocol_at_dir_root;
use fuchsia_component::server::{ServiceFs, ServiceObjLocal};
use fuchsia_inspect as inspect;
use fuchsia_inspect::ArrayProperty;
use futures::StreamExt;
use futures::channel::oneshot;
use log::{debug, error, info, warn};
use rand::rngs::StdRng;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use vfs::execution_scope::ExecutionScope;

pub struct DriverRunner {
    pub(crate) driver_index: fdi::DriverIndexProxy,
    pub(crate) dictionary_util: Rc<DictionaryUtil>,
    loader_service_factory: LoaderServiceFactory,
    pub(crate) root_node: Rc<Node>,
    pub bind_manager: BindManagerHandle,
    pub(crate) composite_node_spec_manager: CompositeNodeSpecManager,
    runner: Runner,
    driver_host_runner: Rc<DriverHostRunner>,
    pub(crate) removal_tracker: Rc<RefCell<NodeRemovalTracker>>,
    pub bootup_tracker: Rc<BootupTracker>,
    driver_hosts: RefCell<Vec<Weak<dyn DriverHost>>>,
    pub devfs: Arc<Devfs>,
    pub(crate) memory_attributor: Rc<MemoryAttributor>,
    launcher: Option<fidl_fuchsia_driver_loader::DriverHostLauncherProxy>,
    pub(crate) enable_test_shutdown_delays: bool,
    pub(crate) shutdown_test_rng: Rc<RefCell<StdRng>>,
    pub(crate) scope: fasync::Scope,
}

impl DriverRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        realm: fcomponent::RealmProxy,
        introspector: fcomponent::IntrospectorProxy,
        dictionary_util: DictionaryUtil,
        driver_index: fdi::DriverIndexProxy,
        loader_service_factory: LoaderServiceFactory,
        enable_test_shutdown_delays: bool,
        offer_injector: OfferInjector,
        devfs: Arc<Devfs>,
    ) -> Rc<Self> {
        Rc::new_cyclic(|weak_driver_runner| {
            let bind_manager_bridge = Box::new(DriverRunnerBridge(weak_driver_runner.clone()));
            let bind_manager = BindManagerHandle::new(bind_manager_bridge);

            let composite_manager_bridge = Box::new(DriverRunnerBridge(weak_driver_runner.clone()));
            let composite_node_spec_manager =
                CompositeNodeSpecManager::new(composite_manager_bridge);

            let bootup_tracker = BootupTracker::new(bind_manager.clone());

            let root_node = Node::new(
                "dev",
                Weak::new(),
                Box::new(DriverRunnerBridge(weak_driver_runner.clone())),
            );
            root_node.setup_devfs_for_root_node(devfs.root_node());

            let runner = Runner::new(realm.clone(), introspector, offer_injector);
            let driver_host_runner = DriverHostRunner::new(realm);
            let removal_tracker = NodeRemovalTracker::new();
            let memory_attributor = Rc::new(MemoryAttributor::new());

            Self {
                driver_index,
                dictionary_util: Rc::new(dictionary_util),
                loader_service_factory,
                root_node,
                bind_manager,
                composite_node_spec_manager,
                runner,
                driver_host_runner,
                removal_tracker,
                bootup_tracker,
                driver_hosts: RefCell::new(Vec::new()),
                devfs,
                memory_attributor,
                launcher: None,
                enable_test_shutdown_delays,
                shutdown_test_rng: Rc::new(RefCell::new(rand::make_rng())),
                scope: fasync::Scope::new_with_name("driver_runner"),
            }
        })
    }

    pub fn register_notifier(self: &Rc<Self>) -> Result<(), anyhow::Error> {
        let (client, server) = create_endpoints();
        self.driver_index.set_notifier(client)?;
        let weak_self = Rc::downgrade(self);
        self.scope.spawn_local(async move {
            let mut stream = server.into_stream();
            while let Some(Ok(msg)) = stream.next().await {
                match msg {
                    fdi::DriverNotifierRequest::NewDriverAvailable { .. } => {
                        let Some(this) = weak_self.upgrade() else {
                            return;
                        };
                        let _ = this.try_bind_all_available().await;
                    }
                }
            }
        });
        Ok(())
    }

    pub fn root_node(&self) -> Rc<Node> {
        self.root_node.clone()
    }

    pub async fn try_bind_all_available(&self) -> Vec<fdd::NodeBindingInfo> {
        self.composite_node_spec_manager.match_unmatched_specs().await;
        self.bind_manager.try_bind_all_available().await
    }

    pub fn match_parent_specs(
        &self,
        properties: &[fdf::NodeProperty2],
    ) -> Vec<fdf::CompositeParent> {
        self.composite_node_spec_manager.match_parent_specs(properties)
    }

    pub fn get_composite_list_info(&self) -> Vec<fdd::CompositeNodeInfo> {
        self.composite_node_spec_manager.get_composite_info()
    }

    pub fn get_composite_specs_info(&self, name_filter: Option<&str>) -> Vec<fdf::CompositeInfo> {
        self.composite_node_spec_manager.get_composite_specs_info(name_filter)
    }

    pub fn driver_hosts(&self) -> Vec<Rc<dyn DriverHost>> {
        self.driver_hosts.borrow().iter().filter_map(|w| w.upgrade()).collect()
    }

    pub fn get_driver_host(
        &self,
        driver_host_name_for_colocation: &str,
    ) -> Option<Rc<dyn DriverHost>> {
        if driver_host_name_for_colocation.is_empty() {
            return None;
        }
        for host_weak in self.driver_hosts.borrow().iter() {
            if let Some(host) = host_weak.upgrade()
                && host.name_for_colocation() == driver_host_name_for_colocation
            {
                return Some(host);
            }
        }
        None
    }

    pub async fn start_root_driver(self: &Rc<Self>, url: String) -> Result<(), zx::Status> {
        self.bootup_tracker.start();
        let package_type = if url.starts_with("fuchsia-boot://") {
            fdf::DriverPackageType::Boot
        } else {
            fdf::DriverPackageType::Base
        };

        let (sender, receiver) = oneshot::channel();
        self.root_node.set_driver_host_name_for_colocation("root");
        let self_clone = self.clone();
        self.scope.spawn_local(async move {
            if let Err(e) = self_clone.start_driver(&self_clone.root_node, &url, package_type).await
            {
                error!("Failed to start root driver: {}", e);
                sender.send(Err(e)).unwrap();
            } else {
                sender.send(Ok(())).unwrap();
            }
        });
        receiver.await.map_err(|_| zx::Status::CANCELED)?
    }

    pub fn start_devfs_driver(self: &Rc<Self>) {
        let self_clone = self.clone();
        self.scope.spawn_local(async move {
            let (client, server) = fidl::endpoints::create_proxy::<fcomponent::ControllerMarker>();
            let result = self_clone
                .runner
                .create_driver_component(
                    "devfs_driver",
                    "fuchsia-boot:///devfs-driver#meta/devfs-driver.cm",
                    &Collection::Boot.to_string(),
                    &[],
                    None,
                    true,
                    server,
                )
                .await;
            if let Ok((handle, receiver)) = result {
                self_clone.devfs.set_component_controller_proxy(client);
                if let Err(e) = self_clone.devfs.attach_component(handle, receiver).await {
                    error!("Failed to attach devfs component: {}", e);
                }
            } else {
                error!("Starting the devfs component failed");
            }
        });
    }

    pub async fn start_driver(
        self: &Rc<Self>,
        node: &Rc<Node>,
        url: &str,
        package_type: fdf::DriverPackageType,
    ) -> Result<(), zx::Status> {
        // Ensure `node`'s collection is equal to or higher ranked than its ancestor
        // nodes' collections. This is to avoid node components having a dependency
        // cycle with each other. For example, node components in the boot driver
        // collection depend on the devfs component which ultimately depends on all
        // components within the package driver collection. If a package driver
        // component depended on a component in the boot driver collection (a lower
        // ranked collection than the package driver collection) then a cyclic
        // dependency would occur.
        node.set_collection(to_collection(node, package_type));
        node.set_driver_package_type(package_type);

        let moniker = node.make_component_moniker();
        self.bootup_tracker.notify_new_start_request(
            moniker.clone(),
            url.to_string(),
            node.weak_from_this(),
        );

        match self.start_driver_internal(node, url, &moniker).await {
            Ok(_) => {
                node.complete_bind(Ok(())).await;
                self.bootup_tracker.notify_start_complete(&moniker);
                Ok(())
            }
            Err(err) => {
                node.on_start_error(err);
                node.complete_bind(Err(err)).await;
                self.bootup_tracker.notify_start_complete(&moniker);
                Err(err)
            }
        }
    }

    async fn start_driver_internal(
        self: &Rc<Self>,
        node: &Rc<Node>,
        url: &str,
        moniker: &str,
    ) -> Result<(), zx::Status> {
        let dictionary = node.prepare_dictionary().await;

        if !node.has_component_controller_proxy() {
            let (client, server) = fidl::endpoints::create_proxy::<fcomponent::ControllerMarker>();

            let offers = node.offers().clone();
            let create_result = self
                .runner
                .create_driver_component(
                    moniker,
                    url,
                    &node.collection().to_string(),
                    &offers,
                    dictionary,
                    node.skip_injected_offers(),
                    server,
                )
                .await;

            match create_result {
                Ok((handle_info, receiver)) => {
                    node.set_created_info(client, handle_info, receiver).await;
                }
                Err(err) => {
                    return Err(err);
                }
            }
        }

        node.send_start_request().await?;
        let (start_info, controller) = node.get_next_start_request().await?;
        node.start_driver(start_info, controller).await
    }

    pub async fn create_driver_host(
        &self,
        use_next_vdso: bool,
        driver_host_name_for_colocation: String,
    ) -> Result<Rc<dyn DriverHost>, zx::Status> {
        let (exposed_dir_client, exposed_dir_server) = create_endpoints::<fio::DirectoryMarker>();
        let name = if !driver_host_name_for_colocation.is_empty() {
            format!("driver-host-{}", driver_host_name_for_colocation.trim_start_matches('#'))
        } else {
            format!("driver-host-{}", self.driver_hosts.borrow().len())
        };

        self.create_driver_host_component(&name, exposed_dir_server, use_next_vdso)?;

        let driver_host_proxy =
            connect_to_protocol_at_dir_root::<fdh::DriverHostMarker>(&exposed_dir_client)
                .map_err(|_| zx::Status::INTERNAL)?;

        let (tx, rx) = oneshot::channel();
        let _ = self.loader_service_factory.unbounded_send(tx);
        let loader_service_client = rx.await.map_err(|e| {
            error!("Failed to connect to loader service: {}", e);
            zx::Status::INTERNAL
        })??;

        let driver_host: Rc<dyn DriverHost> = Rc::new(DriverHostComponent::new(
            driver_host_proxy,
            None,
            ExecutionScope::new(),
            driver_host_name_for_colocation,
        ));
        driver_host.install_loader(loader_service_client)?;

        self.driver_hosts.borrow_mut().push(Rc::downgrade(&driver_host));

        Ok(driver_host)
    }

    pub async fn create_driver_host_dynamic_linker(
        self: &Rc<Self>,
        driver_host_name_for_colocation: String,
    ) -> Result<Rc<dyn DriverHost>, zx::Status> {
        let driver_host_runner = self.driver_host_runner.clone();
        let launcher = self.launcher.clone().unwrap();
        let (exposed_dir_client, exposed_dir_server) = create_endpoints::<fio::DirectoryMarker>();
        let loader_client = driver_host_runner
            .start_driver_host(launcher, exposed_dir_server)
            .await
            .map_err(|e| {
                error!("Failed to start driver host: {e:?}");
                zx::Status::INTERNAL
            })?;

        let driver_host_client =
            connect_to_protocol_at_dir_root::<fdh::DriverHostMarker>(&exposed_dir_client)
                .map_err(|_| zx::Status::INTERNAL)?;
        let driver_host: Rc<dyn DriverHost> = Rc::new(DriverHostComponent::new(
            driver_host_client,
            Some(loader_client.into_proxy()),
            ExecutionScope::new(),
            driver_host_name_for_colocation,
        ));
        self.driver_hosts.borrow_mut().push(Rc::downgrade(&driver_host));
        Ok(driver_host)
    }

    fn create_driver_host_component(
        &self,
        moniker: &str,
        exposed_dir: ServerEnd<fio::DirectoryMarker>,
        use_next_vdso: bool,
    ) -> Result<(), zx::Status> {
        let url = if use_next_vdso {
            "fuchsia-boot:///driver_host#meta/driver_host_next.cm"
        } else {
            "fuchsia-boot:///driver_host#meta/driver_host.cm"
        };

        let child_decl = fdecl::Child {
            name: Some(moniker.to_string()),
            url: Some(url.to_string()),
            startup: Some(fdecl::StartupMode::Lazy),
            ..Default::default()
        };

        let create_child_args = fcomponent::CreateChildArgs::default();

        let realm = self.runner.realm.clone();
        let child_moniker = moniker.to_string();
        self.scope.spawn_local(async move {
            let result = realm
                .create_child(
                    &fdecl::CollectionRef { name: "driver-hosts".to_string() },
                    &child_decl,
                    create_child_args,
                )
                .await;

            if let Err(e) = result {
                error!("Failed to create driver host '{}': {}", child_moniker, e);
                return;
            }

            let child_ref = fdecl::ChildRef {
                name: child_moniker.clone(),
                collection: Some("driver-hosts".to_string()),
            };
            let open_result = realm.open_exposed_dir(&child_ref, exposed_dir).await;
            if let Err(e) = open_result {
                error!(
                    "Failed to open exposed directory for driver host: '{}': {}",
                    child_moniker, e
                );
            }
        });

        Ok(())
    }

    pub async fn destroy_driver_host(
        &self,
        driver_host_name_for_colocation: String,
    ) -> Result<(), zx::Status> {
        let name = if !driver_host_name_for_colocation.is_empty() {
            let suffix = driver_host_name_for_colocation.trim_start_matches('#');
            format!("driver-host-{}", suffix)
        } else {
            return Err(zx::Status::INVALID_ARGS);
        };

        let child_ref =
            fdecl::ChildRef { name: name.clone(), collection: Some("driver-hosts".to_string()) };

        let result = self.runner.realm.destroy_child(&child_ref).await;
        match result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(fcomponent::Error::InstanceNotFound)) => Ok(()),
            Ok(Err(fcomponent::Error::InstanceDied)) => Ok(()),
            Ok(Err(e)) => {
                error!("Failed to destroy driver host '{}': {:?}", name, e);
                Err(zx::Status::INTERNAL)
            }
            Err(e) => {
                error!("Failed to destroy driver host '{}': {}", name, e);
                Err(zx::Status::INTERNAL)
            }
        }
    }

    pub fn publish(self: &Rc<Self>, fs: &mut ServiceFs<ServiceObjLocal<'_, ()>>) {
        self.runner.publish(fs);
        self.driver_host_runner.publish(fs);
        self.memory_attributor.publish(fs);

        let this = self.clone();
        fs.dir("svc").add_fidl_service(move |stream: fdf::CompositeNodeManagerRequestStream| {
            this.serve_composite_node_manager(stream);
        });

        let this = self.clone();
        fs.dir("svc").add_fidl_service(move |stream: fdt::NodeBusTopologyRequestStream| {
            this.serve_node_bus_topology(stream);
        });

        let this = self.clone();
        fs.dir("svc").add_fidl_service(move |stream: fcrash::CrashIntrospectRequestStream| {
            this.serve_crash_introspect(stream);
        });

        let this = self.clone();
        fs.dir("svc").add_fidl_service(move |stream: fdt::DebugRequestStream| {
            this.serve_debug(stream);
        });
    }

    pub fn serve_debug(self: &Rc<Self>, mut stream: fdt::DebugRequestStream) {
        let this = self.clone();
        self.scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fdt::DebugRequest::LogStackTrace { node_token, responder } => {
                        let result = this.log_stack_trace(node_token).await;
                        let _ = match result {
                            Ok(()) => responder.send(Ok(())),
                            Err(status) => responder.send(Err(status.into_raw())),
                        };
                    }
                    fdt::DebugRequest::GetHostKoid { node_token, responder } => {
                        let result = this.get_host_koid(node_token).await;
                        let _ = match result {
                            Ok(host_koid) => responder.send(Ok(host_koid.raw_koid())),
                            Err(status) => responder.send(Err(status.into_raw())),
                        };
                    }
                    fdt::DebugRequest::_UnknownMethod { ordinal, .. } => {
                        warn!("Unknown Debug request: {}", ordinal);
                    }
                }
            }
        });
    }

    async fn log_stack_trace(&self, node_token: zx::Event) -> Result<(), zx::Status> {
        let token_koid = node_token.basic_info()?.koid;
        let node = self.find_node_by_token_koid(token_koid).await;
        if let Some(node) = node {
            if let Some(host) = node.driver_host() {
                host.trigger_stack_trace();
                Ok(())
            } else {
                Err(zx::Status::NOT_FOUND)
            }
        } else {
            Err(zx::Status::NOT_FOUND)
        }
    }

    async fn get_host_koid(&self, node_token: zx::Event) -> Result<zx::Koid, zx::Status> {
        let token_koid = node_token.basic_info()?.koid;
        let node = self.find_node_by_token_koid(token_koid).await;
        if let Some(node) = node {
            if let Some(host) = node.driver_host() {
                host.get_process_koid().await
            } else {
                Err(zx::Status::NOT_FOUND)
            }
        } else {
            Err(zx::Status::NOT_FOUND)
        }
    }

    pub fn serve_composite_node_manager(
        self: &Rc<Self>,
        mut stream: fdf::CompositeNodeManagerRequestStream,
    ) {
        let this = self.clone();
        self.scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                this.handle_composite_node_manager_request(request).await;
            }
        });
    }

    async fn handle_composite_node_manager_request(
        self: &Rc<Self>,
        request: fdf::CompositeNodeManagerRequest,
    ) {
        match request {
            fdf::CompositeNodeManagerRequest::AddSpec { payload, responder } => {
                let result = self.add_spec(payload).await;
                let _ = responder.send(result);
            }
            fdf::CompositeNodeManagerRequest::_UnknownMethod { .. } => (),
        }
    }

    pub async fn add_spec(
        self: &Rc<Self>,
        spec: fdf::CompositeNodeSpec,
    ) -> Result<(), fdf::CompositeNodeSpecError> {
        self.composite_node_spec_manager
            .add_spec(spec, Box::new(DriverRunnerBridge(Rc::downgrade(self))))
            .await
    }

    pub fn serve_node_bus_topology(self: &Rc<Self>, mut stream: fdt::NodeBusTopologyRequestStream) {
        let this = self.clone();
        self.scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fdt::NodeBusTopologyRequest::Get { token, responder } => {
                        let result = this.get_bus_topology(token).await;
                        let _ = match result {
                            Ok(topology) => responder.send(Ok(&topology)),
                            Err(status) => responder.send(Err(status.into_raw())),
                        };
                    }
                    fdt::NodeBusTopologyRequest::_UnknownMethod { .. } => (),
                }
            }
        });
    }

    async fn get_bus_topology(&self, token: zx::Event) -> Result<Vec<fdf::BusInfo>, zx::Status> {
        let token_koid = token.basic_info()?.koid;

        let node = self.find_node_by_token_koid(token_koid).await;

        if let Some(node) = node { Ok(node.get_bus_topology()) } else { Err(zx::Status::NOT_FOUND) }
    }

    pub fn serve_crash_introspect(
        self: &Rc<Self>,
        mut stream: fcrash::CrashIntrospectRequestStream,
    ) {
        let this = self.clone();
        self.scope.spawn_local(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fcrash::CrashIntrospectRequest::FindDriverCrash {
                        process_koid,
                        thread_koid,
                        responder,
                    } => {
                        let result = this
                            .find_driver_crash(
                                zx::Koid::from_raw(process_koid),
                                zx::Koid::from_raw(thread_koid),
                            )
                            .await;
                        let _ = match result {
                            Ok(info) => responder.send(Ok(&info)),
                            Err(status) => responder.send(Err(status.into_raw())),
                        };
                    }
                }
            }
        });
    }

    async fn find_driver_crash(
        &self,
        process_koid: zx::Koid,
        thread_koid: zx::Koid,
    ) -> Result<fcrash::DriverCrashInfo, zx::Status> {
        let hosts = self.driver_hosts.borrow().clone();
        for host in hosts {
            if let Some(host) = host.upgrade()
                && let Ok(koid) = host.get_process_koid().await
                && koid == process_koid
            {
                let crash_info = host.get_crash_info(thread_koid).await?;
                let token = crash_info.node_token.ok_or(zx::Status::INTERNAL)?;
                let token_koid = token.into_handle().basic_info()?.koid;

                let node = self.find_node_by_token_koid(token_koid).await;

                if let Some(node) = node {
                    return Ok(fcrash::DriverCrashInfo {
                        node_moniker: Some(node.make_component_moniker()),
                        url: crash_info.url,
                        ..Default::default()
                    });
                } else {
                    return Err(zx::Status::NOT_FOUND);
                }
            }
        }
        Err(zx::Status::NOT_FOUND)
    }

    async fn find_node_by_token_koid(&self, token_koid: zx::Koid) -> Option<Rc<Node>> {
        let mut result: Option<Rc<Node>> = None;
        perform_bfs(self.root_node(), async |current| {
            if result.is_some() {
                return false; // Already found.
            }
            if let Some(current_koid) = current.token_koid()
                && current_koid == token_koid
            {
                result = Some(current.clone());
                return false;
            }
            true
        })
        .await;
        result
    }

    pub async fn rebind_composites_with_driver(&self, driver_url: &str) -> u32 {
        self.composite_node_spec_manager.rebind_composites_with_driver(driver_url).await
    }

    pub async fn restart_nodes_colocated_with_driver_url(
        self: &Rc<Self>,
        url: &str,
        rematch_flags: fdd::RestartRematchFlags,
    ) -> Result<u32, zx::Status> {
        // Step 1: Find all driver hosts with the given driver URL.
        let mut driver_hosts = HashSet::new();
        perform_bfs(self.root_node(), async |node| {
            if node.driver_url() == url
                && let Some(host) = node.driver_host()
            {
                // We need a way to uniquely identify the host.
                // Using the raw pointer should work.
                driver_hosts.insert(Rc::as_ptr(&host) as *const ());
            }
            true // Continue BFS
        })
        .await;

        if driver_hosts.is_empty() {
            warn!(
                "restart_nodes_colocated_with_driver_url: no driver hosts found with url {}",
                url
            );
            return Ok(0);
        }

        let driver_host_count = driver_hosts.len() as u32;

        // Step 2: Perform another BFS to restart the nodes.
        let this = self.clone();
        perform_bfs(self.root_node(), async |node| {
            let host_ptr = node.driver_host().map(|host| Rc::as_ptr(&host) as *const ());
            if host_ptr.is_none() || !driver_hosts.contains(&host_ptr.unwrap()) {
                // Not in one of the restarting hosts. Continue to children.
                return true;
            }

            // This node is in a driver host that needs to be restarted.
            if node.evaluate_rematch_flags(rematch_flags, url) {
                if node.is_composite() {
                    debug!(
                        "RestartNodesColocatedWithDriverUrl rebinding composite {}",
                        node.make_component_moniker()
                    );
                    let _ = this
                        .composite_node_spec_manager
                        .rebind(node.name().to_string(), None)
                        .await;
                } else {
                    debug!(
                        "RestartNodesColocatedWithDriverUrl restarting node with rematch {}",
                        node.make_component_moniker()
                    );
                    let (tx, _rx) = oneshot::channel();
                    node.restart_node_with_rematch(Some("".to_string()), tx);
                }
            } else {
                info!(
                    "RestartNodesColocatedWithDriverUrl restarting node {}",
                    node.make_component_moniker()
                );
                node.restart_node();
            }

            false // Do not visit children.
        })
        .await;

        Ok(driver_host_count)
    }

    pub async fn restart_with_dictionary(
        self: &Rc<Self>,
        moniker: String,
        dictionary: zx::EventPair,
        reset_eventpair: zx::EventPair,
    ) {
        let imported = self.dictionary_util.import_dictionary(dictionary).await;
        let imported = match imported {
            Ok(imported) => imported,
            Err(e) => {
                error!("Failed to import dictionary: {}", e);
                return;
            }
        };

        let mut restarted_node: Option<Rc<Node>> = None;
        perform_bfs(self.root_node(), async |node| {
            if restarted_node.is_some() {
                return false; // Already found, stop searching.
            }

            if node.make_component_moniker() == moniker {
                if node.has_subtree_dictionary() {
                    error!(concat!(
                        "RestartWithDictionary requested node id already contains a ",
                        "dictionary_ref from another RestartWithDictionary operation."
                    ));
                    return false; // Stop searching
                }
                assert!(restarted_node.is_none(), "Multiple nodes with same moniker not possible.");
                restarted_node = Some(node.clone());
                node.set_subtree_dictionary(imported.clone());
                node.restart_node();
                return false; // Found it, stop searching.
            }

            true // Continue searching
        })
        .await;

        if let Some(restarted_node) = restarted_node {
            self.scope.spawn_local(async move {
                let signals = zx::Signals::EVENTPAIR_PEER_CLOSED | zx::Signals::EVENTPAIR_SIGNALED;
                let on_signals = fasync::OnSignals::new(&reset_eventpair, signals);
                on_signals.await.expect("failed to wait on eventpair");

                info!("RestartWithDictionary operation released.");
                restarted_node.remove_subtree_dictionary();
                restarted_node.restart_node();
            });
        }
    }

    pub fn inspect(&self) -> inspect::Inspector {
        let inspector =
            inspect::Inspector::new(inspect::InspectorConfig::default().size(2 * 256 * 1024));

        let mut roots = Vec::new();
        let mut unique_nodes = HashSet::new();

        let device_tree = inspector.root().create_child("node_topology");
        let mut root_node_inspect = device_tree.create_child(self.root_node.name());

        self.inspect_node_recursive(
            &self.root_node,
            &mut root_node_inspect,
            &mut roots,
            &mut unique_nodes,
        );

        device_tree.record(root_node_inspect);
        inspector.root().record(device_tree);

        for root in roots {
            inspector.root().record(root);
        }

        self.bind_manager.record_inspect(inspector.root());

        inspector
    }

    fn inspect_node_recursive(
        &self,
        node: &Rc<Node>,
        inspect_node: &mut inspect::Node,
        roots: &mut Vec<inspect::Node>,
        unique_nodes: &mut HashSet<*const Node>,
    ) {
        let node_ptr = Rc::as_ptr(node);
        if !unique_nodes.insert(node_ptr) {
            return;
        }

        let offers = node.offers();
        if !offers.is_empty() {
            let array = inspect_node.create_string_array("offers", offers.len());
            for (i, offer) in offers.iter().enumerate() {
                array.set(i, &offer.service_name);
            }
            inspect_node.record(array);
        }

        let symbols = node.symbols();
        if !symbols.is_empty() {
            let array = inspect_node.create_string_array("symbols", symbols.len());
            for (i, symbol) in symbols.iter().enumerate() {
                if let Some(name) = &symbol.name {
                    array.set(i, name);
                }
            }
            inspect_node.record(array);
        }

        if let Some(properties) = node.get_node_properties(None)
            && !properties.is_empty()
        {
            inspect_node.record_child("properties", |properties_node| {
                for (i, property) in properties.iter().enumerate() {
                    properties_node.record_child(i.to_string(), |inspect_property| {
                        inspect_property.record_string("key", &property.key);
                        match &property.value {
                            fdf::NodePropertyValue::StringValue(s) => {
                                inspect_property.record_string("value", s)
                            }
                            fdf::NodePropertyValue::IntValue(i) => {
                                inspect_property.record_uint("value", *i as u64)
                            }
                            fdf::NodePropertyValue::EnumValue(e) => {
                                inspect_property.record_string("value", e)
                            }
                            fdf::NodePropertyValue::BoolValue(b) => {
                                inspect_property.record_bool("value", *b)
                            }
                            _ => inspect_property.record_string("value", "UNKNOWN VALUE TYPE"),
                        }
                    });
                }
            });
        }

        inspect_node
            .record_string("type", if node.is_composite() { "Composite Device" } else { "Device" });
        inspect_node.record_string("topological_path", node.make_topological_path(false));
        inspect_node.record_string("driver", node.driver_url());

        for child in node.children() {
            let mut child_inspect_node = inspect_node.create_child(child.name());
            self.inspect_node_recursive(&child, &mut child_inspect_node, roots, unique_nodes);
            roots.push(child_inspect_node);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockDriverHost, MockNodeManager};
    use fidl::endpoints::ClientEnd;
    use futures::channel::mpsc;
    use std::sync::atomic::Ordering;

    use fidl_fuchsia_component_runner as frunner;
    use fidl_fuchsia_component_runtime as fruntime;
    use fidl_fuchsia_data as fdata;
    use fidl_fuchsia_driver_index as fdi;

    #[fuchsia::test]
    async fn test_log_stack_trace() {
        let (realm, _) = fidl::endpoints::create_proxy::<fcomponent::RealmMarker>();
        let (introspector, _) = fidl::endpoints::create_proxy::<fcomponent::IntrospectorMarker>();
        let (driver_index, _) = fidl::endpoints::create_proxy::<fdi::DriverIndexMarker>();
        let (capabilities, _) = fidl::endpoints::create_proxy::<fruntime::CapabilitiesMarker>();
        let (loader_service_factory, _) = mpsc::unbounded();

        let driver_runner = DriverRunner::new(
            realm,
            introspector,
            DictionaryUtil::new(capabilities),
            driver_index,
            loader_service_factory,
            false,
            OfferInjector::new(crate::offer_injection::PowerOffersConfig {
                power_inject_offer: false,
                power_suspend_enabled: false,
            }),
            Devfs::new(mpsc::unbounded().0),
        );

        let node_manager = Box::new(MockNodeManager);
        let node = Node::new("test_node", Rc::downgrade(&driver_runner.root_node), node_manager);
        let host = Rc::new(MockDriverHost::new());
        node.set_host(host.clone());

        // We need the node to have a token and be found by find_node_by_token_koid.
        // Node::token_koid() returns Some(koid) if it's in DriverComponent state.
        let token = zx::Event::create();
        let token_remote = token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let koid = token.koid().unwrap();

        node.set_state_for_testing(driver_manager_node::types::NodeState::DriverComponent(
            driver_manager_node::types::DriverComponent::new(
                "url".to_string(),
                token_remote,
                koid,
                None,
                None,
                None,
                driver_manager_node::types::DriverState::Running,
                None,
            ),
        ));

        // Add the node to the driver runner's root node as a child.
        driver_runner.root_node.add_child_to_children_for_testing(node);

        // Call LogStackTrace with the token.
        let result = driver_runner.log_stack_trace(token).await;
        assert!(result.is_ok());
        assert_eq!(host.stack_trace_count.load(Ordering::SeqCst), 1);

        // Call with a random token should return NOT_FOUND.
        let random_token = zx::Event::create();
        let result = driver_runner.log_stack_trace(random_token).await;
        assert_eq!(result, Err(zx::Status::NOT_FOUND));
    }

    #[fuchsia::test]
    async fn test_get_host_koid() {
        let (realm, _) = fidl::endpoints::create_proxy::<fcomponent::RealmMarker>();
        let (introspector, _) = fidl::endpoints::create_proxy::<fcomponent::IntrospectorMarker>();
        let (driver_index, _) = fidl::endpoints::create_proxy::<fdi::DriverIndexMarker>();
        let (capabilities, _) = fidl::endpoints::create_proxy::<fruntime::CapabilitiesMarker>();
        let (loader_service_factory, _) = mpsc::unbounded();

        let driver_runner = DriverRunner::new(
            realm,
            introspector,
            DictionaryUtil::new(capabilities),
            driver_index,
            loader_service_factory,
            false,
            OfferInjector::new(crate::offer_injection::PowerOffersConfig {
                power_inject_offer: false,
                power_suspend_enabled: false,
            }),
            Devfs::new(mpsc::unbounded().0),
        );

        let node_manager = Box::new(MockNodeManager);
        let node = Node::new("test_node", Rc::downgrade(&driver_runner.root_node), node_manager);
        let host = Rc::new(MockDriverHost::new());
        node.set_host(host.clone());

        let token = zx::Event::create();
        let token_remote = token.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap();
        let koid = token.koid().unwrap();

        node.set_state_for_testing(driver_manager_node::types::NodeState::DriverComponent(
            driver_manager_node::types::DriverComponent::new(
                "url".to_string(),
                token_remote,
                koid,
                None,
                None,
                None,
                driver_manager_node::types::DriverState::Running,
                None,
            ),
        ));

        driver_runner.root_node.add_child_to_children_for_testing(node);

        let result = driver_runner.get_host_koid(token).await;
        assert_eq!(result, Ok(zx::Koid::from_raw(0)));

        let random_token = zx::Event::create();
        let result = driver_runner.get_host_koid(random_token).await;
        assert_eq!(result, Err(zx::Status::NOT_FOUND));
    }

    async fn start_test_node_with_program(
        entries: Vec<fdata::DictionaryEntry>,
    ) -> (
        std::sync::Arc<Devfs>,
        ClientEnd<frunner::ComponentControllerMarker>,
        Rc<Node>,
        Result<(), zx::Status>,
    ) {
        let devfs = Devfs::new(mpsc::unbounded().0);
        let node = Node::new("dev", Weak::new(), Box::new(MockNodeManager));
        node.setup_devfs_for_root_node(devfs.root_node());
        node.set_host(Rc::new(MockDriverHost::new()));

        let mut all_entries = vec![fdata::DictionaryEntry {
            key: "colocate".to_string(),
            value: Some(Box::new(fdata::DictionaryValue::Str("true".to_string()))),
        }];
        all_entries.extend(entries);

        let start_info = frunner::ComponentStartInfo {
            resolved_url: Some("fuchsia-boot:///test#meta/test.cm".to_string()),
            program: Some(fdata::Dictionary { entries: Some(all_entries), ..Default::default() }),
            ..Default::default()
        };
        let (controller_client, controller_server) =
            create_endpoints::<frunner::ComponentControllerMarker>();
        let result = node.start_driver(start_info, controller_server).await;
        (devfs, controller_client, node, result)
    }

    fn make_devfs_add_args(name: &str, class_name: Option<&str>) -> fdf::NodeAddArgs {
        fdf::NodeAddArgs {
            name: Some(name.to_string()),
            devfs_args: Some(fdf::DevfsAddArgs {
                class_name: class_name.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    async fn test_devfs_class_name_omitted_uses_transition_allowlist() {
        let (_devfs, _controller, node, start_result) = start_test_node_with_program(vec![]).await;
        assert_eq!(start_result, Ok(()));

        let (_c1, s1) = create_endpoints::<fdf::NodeMarker>();
        assert!(
            node.add_child(
                make_devfs_add_args("allowed", Some("driver_runner_test")),
                None,
                Some(s1),
            )
            .await
            .is_ok()
        );

        let (_c2, s2) = create_endpoints::<fdf::NodeMarker>();
        let err = node
            .add_child(
                make_devfs_add_args("disallowed", Some("not_allowed_class_name")),
                None,
                Some(s2),
            )
            .await
            .err();
        assert_eq!(err, Some(fdf::NodeError::UnsupportedArgs));
    }

    #[fuchsia::test]
    async fn test_devfs_class_name_declared_replaces_allowlist_and_multihop() {
        let (_devfs, _controller, node, start_result) =
            start_test_node_with_program(vec![fdata::DictionaryEntry {
                key: "devfs_class_names".to_string(),
                value: Some(Box::new(fdata::DictionaryValue::StrVec(vec![
                    "foo".to_string(),
                    "bar".to_string(),
                ]))),
            }])
            .await;
        assert_eq!(start_result, Ok(()));

        let (_c_foo, s_foo) = create_endpoints::<fdf::NodeMarker>();
        let foo_child = node
            .add_child(make_devfs_add_args("foo_child", Some("foo")), None, Some(s_foo))
            .await
            .expect("foo should be allowed");

        let (_c_bar, s_bar) = create_endpoints::<fdf::NodeMarker>();
        assert!(
            node.add_child(make_devfs_add_args("bar_child", Some("bar")), None, Some(s_bar))
                .await
                .is_ok()
        );

        assert_eq!(
            node.add_child(make_devfs_add_args("undeclared", Some("baz")), None, None).await.err(),
            Some(fdf::NodeError::UnsupportedArgs)
        );
        assert_eq!(
            node.add_child(
                make_devfs_add_args("allowlisted_not_declared", Some("driver_runner_test")),
                None,
                None,
            )
            .await
            .err(),
            Some(fdf::NodeError::UnsupportedArgs)
        );

        // Multi-hop OwnedByParent chain inherits and enforces the owning DriverComponent's list.
        let (_c_mid, s_mid) = create_endpoints::<fdf::NodeMarker>();
        let mid_child = foo_child
            .add_child(make_devfs_add_args("mid_child", None), None, Some(s_mid))
            .await
            .expect("topological-only OwnedByParent child should succeed");

        assert!(
            mid_child
                .add_child(make_devfs_add_args("grandchild_ok", Some("bar")), None, None)
                .await
                .is_ok()
        );
        assert_eq!(
            mid_child
                .add_child(
                    make_devfs_add_args("grandchild_bad", Some("driver_runner_test")),
                    None,
                    None,
                )
                .await
                .err(),
            Some(fdf::NodeError::UnsupportedArgs)
        );

        // An Unbound child must not walk past non-OwnedByParent state.
        let unbound_child = node
            .add_child(make_devfs_add_args("unbound_child", None), None, None)
            .await
            .expect("unbound child creation should succeed");
        assert_eq!(
            unbound_child
                .add_child(make_devfs_add_args("from_unbound", Some("foo")), None, None)
                .await
                .err(),
            Some(fdf::NodeError::UnsupportedArgs)
        );
    }

    #[fuchsia::test]
    async fn test_devfs_class_name_empty_list_denies_all_but_allows_no_class_name() {
        let (_devfs, _controller, node, start_result) =
            start_test_node_with_program(vec![fdata::DictionaryEntry {
                key: "devfs_class_names".to_string(),
                value: Some(Box::new(fdata::DictionaryValue::StrVec(vec![]))),
            }])
            .await;
        assert_eq!(start_result, Ok(()));

        assert_eq!(
            node.add_child(
                make_devfs_add_args("allowlisted", Some("driver_runner_test")),
                None,
                None,
            )
            .await
            .err(),
            Some(fdf::NodeError::UnsupportedArgs)
        );

        assert!(node.add_child(make_devfs_add_args("topo_only", None), None, None).await.is_ok());
    }

    #[fuchsia::test]
    async fn test_devfs_class_name_malformed_fails_start() {
        let (_devfs, _controller, _, str_result) =
            start_test_node_with_program(vec![fdata::DictionaryEntry {
                key: "devfs_class_names".to_string(),
                value: Some(Box::new(fdata::DictionaryValue::Str(
                    "driver_runner_test".to_string(),
                ))),
            }])
            .await;
        assert_eq!(str_result, Err(zx::Status::INVALID_ARGS));

        let (_devfs, _controller, _, none_result) =
            start_test_node_with_program(vec![fdata::DictionaryEntry {
                key: "devfs_class_names".to_string(),
                value: None,
            }])
            .await;
        assert_eq!(none_result, Err(zx::Status::INVALID_ARGS));
    }

    #[fuchsia::test]
    async fn test_local_composite_matching_and_rebind() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();

        let match_driver_calls = Rc::new(RefCell::new(0u32));
        let match_driver_calls_srv = match_driver_calls.clone();
        let match_spec_enabled = Rc::new(RefCell::new(false));
        let match_spec_enabled_srv = match_spec_enabled.clone();
        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                match req {
                    fdi::DriverIndexRequest::MatchDriver { responder, .. } => {
                        *match_driver_calls_srv.borrow_mut() += 1;
                        let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                    }
                    fdi::DriverIndexRequest::MatchCompositeNodeSpec { payload, responder } => {
                        let name = payload.name.as_deref().unwrap_or("");
                        if name == "matched-spec"
                            || (name == "late-spec" && *match_spec_enabled_srv.borrow())
                        {
                            let mut match_info = make_test_composite_match(
                                &format!("{}-comp", name),
                                "fuchsia-boot:///#meta/composite.cm",
                            );
                            if name == "matched-spec" {
                                match_info.parent_names = Some(vec![
                                    "p0".to_string(),
                                    "p1".to_string(),
                                    "p2".to_string(),
                                ]);
                            }
                            let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                                driver: Some(match_info),
                                ..Default::default()
                            }));
                        } else {
                            let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                        }
                    }
                    _ => {}
                }
            }
        });

        // Duplicate bind rule keys in a parent must fail validation.
        let dup_spec = fdf::CompositeNodeSpec {
            name: Some("dup-rules".to_string()),
            parents2: Some(vec![fdf::ParentSpec2 {
                bind_rules: vec![
                    fdf::BindRule2 {
                        key: "k".to_string(),
                        condition: fdf::Condition::Accept,
                        values: vec![fdf::NodePropertyValue::IntValue(1)],
                    },
                    fdf::BindRule2 {
                        key: "k".to_string(),
                        condition: fdf::Condition::Accept,
                        values: vec![fdf::NodePropertyValue::IntValue(2)],
                    },
                ],
                properties: vec![],
            }]),
            ..Default::default()
        };
        assert_eq!(
            driver_runner.add_spec(dup_spec).await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );

        // Add one matched spec and one initially unmatched spec.
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("matched-spec".to_string()),
                    parents2: Some(vec![
                        make_test_parent_spec(1),
                        make_test_parent_spec(2),
                        make_test_parent_spec(3),
                    ]),
                    ..Default::default()
                })
                .await,
            Ok(())
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("late-spec".to_string()),
                    parents2: Some(vec![make_test_parent_spec(3), make_test_parent_spec(4)]),
                    ..Default::default()
                })
                .await,
            Ok(())
        );

        let all = driver_runner.get_composite_specs_info(None);
        assert_eq!(all.len(), 2);
        let filtered = driver_runner.get_composite_specs_info(Some("matched-spec"));
        assert_eq!(filtered.len(), 1);
        assert!(filtered[0].matched_driver.is_some());
        assert!(
            driver_runner.get_composite_specs_info(Some("late-spec"))[0].matched_driver.is_none()
        );

        // A normal node matching "matched-spec" binds locally with 0 MatchDriver calls.
        let (_ctrl0, ctrl_srv0) = fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node0, node_srv0) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let child0 = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("child0".to_string()),
                    properties2: Some(vec![fdf::NodeProperty2 {
                        key: "k".to_string(),
                        value: fdf::NodePropertyValue::IntValue(1),
                    }]),
                    ..Default::default()
                },
                Some(ctrl_srv0),
                Some(node_srv0),
            )
            .await
            .unwrap();
        let (tx, rx) = oneshot::channel();
        let tracker = Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx)));
        driver_runner.bind_manager.bind(&child0, "", tracker);
        let _ = rx.await;
        assert_eq!(*match_driver_calls.borrow(), 0);

        // Binding with a non-empty driver_url_suffix bypasses local composite matching.
        let (_ctrl1, ctrl_srv1) = fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node1, node_srv1) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let child1 = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("child1".to_string()),
                    properties2: Some(vec![fdf::NodeProperty2 {
                        key: "k".to_string(),
                        value: fdf::NodePropertyValue::IntValue(2),
                    }]),
                    ..Default::default()
                },
                Some(ctrl_srv1),
                Some(node_srv1),
            )
            .await
            .unwrap();
        let (tx2, rx2) = oneshot::channel();
        let tracker2 = Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx2)));
        driver_runner.bind_manager.bind(&child1, "some_driver.cm", tracker2);
        let _ = rx2.await;
        assert_eq!(*match_driver_calls.borrow(), 1);

        // Enable matching for "late-spec" and rebind composites matching composite.cm / unmatched.
        *match_spec_enabled.borrow_mut() = true;
        let count =
            driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/composite.cm").await;
        assert_eq!(count, 2);
        assert!(
            driver_runner.get_composite_specs_info(Some("late-spec"))[0].matched_driver.is_some()
        );

        // Disabling matching and rebinding rematches affected specs to None.
        *match_spec_enabled.borrow_mut() = false;
        let disabled_count =
            driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/composite.cm").await;
        assert_eq!(disabled_count, 2);
        assert!(
            driver_runner.get_composite_specs_info(Some("late-spec"))[0].matched_driver.is_none()
        );
    }

    // Exercises AddSpec AlreadyExists and composite child start without a live Realm server,
    // which emit expected ERROR logs in CompositeNodeSpecManager/Runner.
    #[fuchsia::test(logging = false)]
    async fn test_add_spec_validation_sync_bind_and_composite_node_skip() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();

        let match_driver_calls = Rc::new(RefCell::new(0u32));
        let match_driver_calls_srv = match_driver_calls.clone();
        let spec_index_error = Rc::new(RefCell::new(false));
        let spec_index_error_srv = spec_index_error.clone();
        let driver_disabled = Rc::new(RefCell::new(false));
        let driver_disabled_srv = driver_disabled.clone();
        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                match req {
                    fdi::DriverIndexRequest::MatchDriver { responder, .. } => {
                        *match_driver_calls_srv.borrow_mut() += 1;
                        let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                    }
                    fdi::DriverIndexRequest::MatchCompositeNodeSpec { payload, responder } => {
                        if *spec_index_error_srv.borrow() {
                            let _ = responder.send(Err(zx::Status::INTERNAL.into_raw()));
                            continue;
                        }
                        if *driver_disabled_srv.borrow() {
                            let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                            continue;
                        }
                        let name = payload.name.as_deref().unwrap_or("");
                        let match_info = make_test_composite_match(
                            &format!("{}-comp", name),
                            "fuchsia-boot:///#meta/comp2.cm",
                        );
                        let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                            driver: Some(match_info),
                            ..Default::default()
                        }));
                    }
                    _ => {}
                }
            }
        });

        // Invalid AddSpec inputs.
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("".to_string()),
                    parents2: Some(vec![make_test_parent_spec(1)]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::MissingArgs)
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("bad/name".to_string()),
                    parents2: Some(vec![make_test_parent_spec(1)]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("empty-rules".to_string()),
                    parents2: Some(vec![fdf::ParentSpec2 {
                        bind_rules: vec![],
                        properties: vec![],
                    }]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("empty-values".to_string()),
                    parents2: Some(vec![fdf::ParentSpec2 {
                        bind_rules: vec![fdf::BindRule2 {
                            key: "k".to_string(),
                            condition: fdf::Condition::Accept,
                            values: vec![],
                        }],
                        properties: vec![],
                    }]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("mixed-types".to_string()),
                    parents2: Some(vec![fdf::ParentSpec2 {
                        bind_rules: vec![fdf::BindRule2 {
                            key: "k".to_string(),
                            condition: fdf::Condition::Accept,
                            values: vec![
                                fdf::NodePropertyValue::IntValue(1),
                                fdf::NodePropertyValue::StringValue("s".to_string()),
                            ],
                        }],
                        properties: vec![],
                    }]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("unknown-cond".to_string()),
                    parents2: Some(vec![fdf::ParentSpec2 {
                        bind_rules: vec![fdf::BindRule2 {
                            key: "k".to_string(),
                            condition: fdf::Condition::Unknown,
                            values: vec![fdf::NodePropertyValue::IntValue(1)],
                        }],
                        properties: vec![],
                    }]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::DriverIndexFailure)
        );

        // Add orphaned nodes before adding the spec so add_spec binds them before returning.
        let (_ctrl0, ctrl_srv0) = fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node0, node_srv0) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let p0 = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("p0".to_string()),
                    properties2: Some(vec![fdf::NodeProperty2 {
                        key: "k".to_string(),
                        value: fdf::NodePropertyValue::IntValue(10),
                    }]),
                    ..Default::default()
                },
                Some(ctrl_srv0),
                Some(node_srv0),
            )
            .await
            .unwrap();
        let (_ctrl1, ctrl_srv1) = fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node1, node_srv1) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let p1 = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("p1".to_string()),
                    properties2: Some(vec![fdf::NodeProperty2 {
                        key: "k".to_string(),
                        value: fdf::NodePropertyValue::IntValue(20),
                    }]),
                    ..Default::default()
                },
                Some(ctrl_srv1),
                Some(node_srv1),
            )
            .await
            .unwrap();

        let (tx0, rx0) = oneshot::channel();
        driver_runner.bind_manager.bind(
            &p0,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx0))),
        );
        let _ = rx0.await;
        let (tx1, rx1) = oneshot::channel();
        driver_runner.bind_manager.bind(
            &p1,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx1))),
        );
        let _ = rx1.await;
        let match_calls_before_spec = *match_driver_calls.borrow();

        // Adding a matching spec immediately assembles the composite node before add_spec returns.
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("sync-spec".to_string()),
                    parents2: Some(vec![make_test_parent_spec(10), make_test_parent_spec(20)]),
                    ..Default::default()
                })
                .await,
            Ok(())
        );
        assert_eq!(*match_driver_calls.borrow(), match_calls_before_spec);
        let composite_children = p0.children();
        assert_eq!(composite_children.len(), 1);
        let composite_node = &composite_children[0];
        assert!(composite_node.is_composite());

        // Binding a composite (non-Normal) node with empty driver_url_suffix skips MatchDriver.
        let (tx_comp, rx_comp) = oneshot::channel();
        driver_runner.bind_manager.bind(
            composite_node,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx_comp))),
        );
        let _ = rx_comp.await;
        assert_eq!(*match_driver_calls.borrow(), match_calls_before_spec);

        // Failing MatchCompositeNodeSpec during rebind_composites_with_driver yields 0.
        *spec_index_error.borrow_mut() = true;
        assert_eq!(
            driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/comp2.cm").await,
            0
        );
        *spec_index_error.borrow_mut() = false;

        // Add an unmatched orphan node so we can verify rebind_composites_with_driver triggers
        // bind_nodes_for_composite_node_spec after rematching sync-spec to None.
        let (_ctrl_orphan, ctrl_srv_orphan) =
            fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node_orphan, node_srv_orphan) =
            fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let orphan = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("orphan".to_string()),
                    properties2: Some(vec![fdf::NodeProperty2 {
                        key: "k".to_string(),
                        value: fdf::NodePropertyValue::IntValue(99),
                    }]),
                    ..Default::default()
                },
                Some(ctrl_srv_orphan),
                Some(node_srv_orphan),
            )
            .await
            .unwrap();
        let (tx_orphan, rx_orphan) = oneshot::channel();
        driver_runner.bind_manager.bind(
            &orphan,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx_orphan))),
        );
        let _ = rx_orphan.await;
        let match_calls_before_rebind = *match_driver_calls.borrow();

        // Disabling comp2.cm rematches sync-spec to None and retries orphaned nodes.
        *driver_disabled.borrow_mut() = true;
        assert_eq!(
            driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/comp2.cm").await,
            1
        );
        assert!(
            driver_runner.get_composite_specs_info(Some("sync-spec"))[0].matched_driver.is_none()
        );
        assert!(*match_driver_calls.borrow() > match_calls_before_rebind);
    }

    // Duplicate-spec AddSpec emits an ERROR log in CompositeNodeSpecManager; disable logging in
    // this isolated test case so the error-severity check does not fail the test package.
    #[fuchsia::test(logging = false)]
    async fn test_add_duplicate_spec_before_bind_rule_validation() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();
        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                if let fdi::DriverIndexRequest::MatchCompositeNodeSpec { responder, .. } = req {
                    let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                }
            }
        });

        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("dup-spec".to_string()),
                    parents2: Some(vec![make_test_parent_spec(1)]),
                    ..Default::default()
                })
                .await,
            Ok(())
        );
        // Duplicate spec check runs before bind-rule validation -> AlreadyExists.
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("dup-spec".to_string()),
                    parents2: Some(vec![fdf::ParentSpec2 {
                        bind_rules: vec![],
                        properties: vec![],
                    }]),
                    ..Default::default()
                })
                .await,
            Err(fdf::CompositeNodeSpecError::AlreadyExists)
        );
    }

    #[fuchsia::test]
    async fn test_try_bind_for_parent_specs_post_wave_and_none_properties() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();

        let match_driver_calls = Rc::new(RefCell::new(0u32));
        let match_driver_calls_srv = match_driver_calls.clone();
        let hold_next_match = Rc::new(RefCell::new(false));
        let hold_next_match_srv = hold_next_match.clone();
        let (held_match_tx, mut held_match_rx) =
            mpsc::unbounded::<fdi::DriverIndexMatchDriverResponder>();
        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                match req {
                    fdi::DriverIndexRequest::MatchDriver { responder, .. } => {
                        *match_driver_calls_srv.borrow_mut() += 1;
                        if *hold_next_match_srv.borrow() {
                            *hold_next_match_srv.borrow_mut() = false;
                            let _ = held_match_tx.unbounded_send(responder);
                        } else {
                            let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                        }
                    }
                    fdi::DriverIndexRequest::MatchCompositeNodeSpec { payload, responder } => {
                        let name = payload.name.as_deref().unwrap_or("");
                        let match_info = make_test_composite_match(
                            &format!("{}-comp", name),
                            "fuchsia-boot:///#meta/comp2.cm",
                        );
                        let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                            driver: Some(match_info),
                            ..Default::default()
                        }));
                    }
                    _ => {}
                }
            }
        });

        // 1. Node with None properties matches a Condition::Reject parent spec via
        // unwrap_or_default().
        assert_eq!(
            driver_runner
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("reject-absent-spec".to_string()),
                    parents2: Some(vec![
                        fdf::ParentSpec2 {
                            bind_rules: vec![fdf::BindRule2 {
                                key: "missing".to_string(),
                                condition: fdf::Condition::Reject,
                                values: vec![fdf::NodePropertyValue::BoolValue(false)],
                            }],
                            properties: vec![],
                        },
                        fdf::ParentSpec2 {
                            bind_rules: vec![fdf::BindRule2 {
                                key: "k".to_string(),
                                condition: fdf::Condition::Accept,
                                values: vec![fdf::NodePropertyValue::IntValue(88)],
                            }],
                            properties: vec![],
                        },
                    ]),
                    ..Default::default()
                })
                .await,
            Ok(())
        );
        let raw_node = Node::new(
            "raw-no-props",
            Rc::downgrade(&driver_runner.root_node),
            Box::new(MockNodeManager),
        );
        assert!(raw_node.get_node_properties(None).is_none());
        driver_runner.root_node.add_child_to_children_for_testing(raw_node.clone());
        let (tx_raw, rx_raw) = oneshot::channel();
        driver_runner.bind_manager.bind(
            &raw_node,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx_raw))),
        );
        let _ = rx_raw.await;
        assert_eq!(*match_driver_calls.borrow(), 0);
        let reject_info = driver_runner
            .get_composite_list_info()
            .into_iter()
            .find(|info| {
                matches!(
                    &info.composite,
                    Some(fdd::CompositeInfo::Composite(c))
                        if c.spec.as_ref().and_then(|s| s.name.as_deref())
                            == Some("reject-absent-spec")
                )
            })
            .expect("reject-absent-spec info");
        assert_eq!(
            reject_info.parent_topological_paths.as_deref(),
            Some(&[Some("dev/raw-no-props".to_string()), None][..])
        );

        // 2. try_bind_for_parent_specs queued while a matching node's MatchDriver is in-flight must
        // commit newly orphaned nodes before filtering, so the node binds to the new spec once
        // MatchDriver completes with NOT_FOUND.
        let (_ctrl_d, ctrl_srv_d) =
            fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
        let (_node_d, node_srv_d) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
        let delayed = driver_runner
            .root_node
            .add_child(
                fdf::NodeAddArgs {
                    name: Some("delayed".to_string()),
                    properties2: Some(vec![
                        fdf::NodeProperty2 {
                            key: "k".to_string(),
                            value: fdf::NodePropertyValue::IntValue(77),
                        },
                        fdf::NodeProperty2 {
                            key: "missing".to_string(),
                            value: fdf::NodePropertyValue::BoolValue(false),
                        },
                    ]),
                    ..Default::default()
                },
                Some(ctrl_srv_d),
                Some(node_srv_d),
            )
            .await
            .unwrap();
        *hold_next_match.borrow_mut() = true;
        let (tx_d, rx_d) = oneshot::channel();
        driver_runner.bind_manager.bind(
            &delayed,
            "",
            Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx_d))),
        );
        let delayed_responder = held_match_rx.next().await.expect("held MatchDriver responder");
        let calls_after_initial_match = *match_driver_calls.borrow();

        let runner_for_spec = driver_runner.clone();
        let add_spec_task = fasync::Task::local(async move {
            runner_for_spec
                .add_spec(fdf::CompositeNodeSpec {
                    name: Some("delayed-spec".to_string()),
                    parents2: Some(vec![
                        fdf::ParentSpec2 {
                            bind_rules: vec![fdf::BindRule2 {
                                key: "k".to_string(),
                                condition: fdf::Condition::Accept,
                                values: vec![fdf::NodePropertyValue::IntValue(77)],
                            }],
                            properties: vec![],
                        },
                        fdf::ParentSpec2 {
                            bind_rules: vec![fdf::BindRule2 {
                                key: "k".to_string(),
                                condition: fdf::Condition::Accept,
                                values: vec![fdf::NodePropertyValue::IntValue(99)],
                            }],
                            properties: vec![],
                        },
                    ]),
                    ..Default::default()
                })
                .await
        });
        while driver_runner.get_composite_specs_info(Some("delayed-spec")).is_empty() {
            fasync::yield_now().await;
        }

        let _ = delayed_responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
        let _ = rx_d.await;
        assert_eq!(add_spec_task.await, Ok(()));
        while driver_runner.bind_manager.has_ongoing_bind() {
            fasync::yield_now().await;
        }
        assert_eq!(*match_driver_calls.borrow(), calls_after_initial_match);
        let delayed_info = driver_runner
            .get_composite_list_info()
            .into_iter()
            .find(|info| {
                matches!(
                    &info.composite,
                    Some(fdd::CompositeInfo::Composite(c))
                        if c.spec.as_ref().and_then(|s| s.name.as_deref()) == Some("delayed-spec")
                )
            })
            .expect("delayed-spec info");
        assert_eq!(
            delayed_info.parent_topological_paths.as_deref(),
            Some(&[Some("dev/delayed".to_string()), None][..])
        );
    }

    fn make_test_composite_match(comp_name: &str, url: &str) -> fdf::CompositeDriverMatch {
        fdf::CompositeDriverMatch {
            composite_driver: Some(fdf::CompositeDriverInfo {
                composite_name: Some(comp_name.to_string()),
                driver_info: Some(fdf::DriverInfo {
                    url: Some(url.to_string()),
                    name: Some(comp_name.to_string()),
                    colocate: Some(true),
                    package_type: Some(fdf::DriverPackageType::Boot),
                    is_fallback: Some(false),
                    device_categories: Some(vec![]),
                    bind_rules_bytecode: Some(vec![]),
                    driver_framework_version: Some(2),
                    is_disabled: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            parent_names: Some(vec!["p0".to_string(), "p1".to_string()]),
            primary_parent_index: Some(0),
            ..Default::default()
        }
    }

    fn make_test_parent_spec(val: u32) -> fdf::ParentSpec2 {
        fdf::ParentSpec2 {
            bind_rules: vec![fdf::BindRule2 {
                key: "k".to_string(),
                condition: fdf::Condition::Accept,
                values: vec![fdf::NodePropertyValue::IntValue(val)],
            }],
            properties: vec![fdf::NodeProperty2 {
                key: "k".to_string(),
                value: fdf::NodePropertyValue::IntValue(val),
            }],
        }
    }

    fn make_test_spec(
        name: &str,
        driver_host: Option<&str>,
        vals: [u32; 2],
    ) -> fdf::CompositeNodeSpec {
        fdf::CompositeNodeSpec {
            name: Some(name.to_string()),
            parents2: Some(vec![make_test_parent_spec(vals[0]), make_test_parent_spec(vals[1])]),
            driver_host: driver_host.map(str::to_string),
            ..Default::default()
        }
    }

    fn create_test_runner_with_index() -> (Rc<DriverRunner>, fdi::DriverIndexRequestStream) {
        let (realm, _) = fidl::endpoints::create_proxy::<fcomponent::RealmMarker>();
        let (introspector, _) = fidl::endpoints::create_proxy::<fcomponent::IntrospectorMarker>();
        let (driver_index, index_stream) =
            fidl::endpoints::create_proxy_and_stream::<fdi::DriverIndexMarker>();
        let (capabilities, _) = fidl::endpoints::create_proxy::<fruntime::CapabilitiesMarker>();
        let (loader_service_factory, _) = mpsc::unbounded();

        let runner = DriverRunner::new(
            realm,
            introspector,
            DictionaryUtil::new(capabilities),
            driver_index,
            loader_service_factory,
            false,
            OfferInjector::new(crate::offer_injection::PowerOffersConfig {
                power_inject_offer: false,
                power_suspend_enabled: false,
            }),
            Devfs::new(mpsc::unbounded().0),
        );
        (runner, index_stream)
    }

    #[fuchsia::test(logging = false)]
    async fn test_get_stripped_composite_spec_info_and_overlapping_add_spec() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();
        let (blocked_tx, mut blocked_rx) = mpsc::unbounded();

        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                match req {
                    fdi::DriverIndexRequest::MatchDriver { responder, .. } => {
                        let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                    }
                    fdi::DriverIndexRequest::MatchCompositeNodeSpec { payload, responder } => {
                        if payload.name.as_deref() == Some("blocked-spec") {
                            let _ = blocked_tx.unbounded_send((payload, responder));
                            continue;
                        }
                        let match_info = make_test_composite_match(
                            "stripped-comp",
                            "fuchsia-boot:///#meta/stripped.cm",
                        );
                        let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                            driver: Some(match_info),
                            ..Default::default()
                        }));
                    }
                    _ => {}
                }
            }
        });

        // Verify MatchParentSpecs returns stripped CompositeInfo (bind_rules/properties cleared
        // while preserving parent count, name, driver_host, and matched_driver), whereas
        // get_composite_specs_info retains the full parent specs.
        assert_eq!(
            driver_runner
                .add_spec(make_test_spec("stripped-spec", Some("#host-a"), [10, 20]))
                .await,
            Ok(())
        );
        let matched =
            driver_runner.composite_node_spec_manager.match_parent_specs(&[fdf::NodeProperty2 {
                key: "k".to_string(),
                value: fdf::NodePropertyValue::IntValue(10),
            }]);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].index, Some(0));
        let stripped_composite = matched[0].composite.as_ref().expect("stripped composite");
        assert!(stripped_composite.matched_driver.is_some());
        let stripped_spec = stripped_composite.spec.as_ref().expect("stripped spec");
        assert_eq!(stripped_spec.name.as_deref(), Some("stripped-spec"));
        assert_eq!(stripped_spec.driver_host.as_deref(), Some("#host-a"));
        let stripped_parents = stripped_spec.parents2.as_ref().expect("stripped parents");
        assert_eq!(stripped_parents.len(), 2);
        assert!(
            stripped_parents.iter().all(|p| p.bind_rules.is_empty() && p.properties.is_empty())
        );
        let full_specs = driver_runner.get_composite_specs_info(Some("stripped-spec"));
        let full_parents = full_specs[0].spec.as_ref().unwrap().parents2.as_ref().unwrap();
        assert!(full_parents.iter().all(|p| !p.bind_rules.is_empty() && !p.properties.is_empty()));

        // Start add_spec("blocked-spec"), then drop/cancel it before its IPC completes and fail a
        // second attempt with INTERNAL so a subsequent add_spec can still insert the spec.
        let mut add1 =
            Box::pin(driver_runner.add_spec(make_test_spec("blocked-spec", None, [1, 2])));
        assert!(futures::poll!(add1.as_mut()).is_pending());
        let (_payload1, responder1) = blocked_rx.next().await.expect("first blocked request");
        drop(add1);

        let mut add2 =
            Box::pin(driver_runner.add_spec(make_test_spec("blocked-spec", None, [1, 2])));
        assert!(futures::poll!(add2.as_mut()).is_pending());
        let (_payload2, responder2) = blocked_rx.next().await.expect("second blocked request");
        let _ = responder1.send(Err(zx::Status::NOT_FOUND.into_raw()));
        let _ = responder2.send(Err(zx::Status::INTERNAL.into_raw()));
        assert_eq!(add2.await, Err(fdf::CompositeNodeSpecError::DriverIndexFailure));

        let mut add3 =
            Box::pin(driver_runner.add_spec(make_test_spec("blocked-spec", None, [1, 2])));
        assert!(futures::poll!(add3.as_mut()).is_pending());
        let (_payload3, responder3) = blocked_rx.next().await.expect("third blocked request");
        let match_info =
            make_test_composite_match("blocked-comp", "fuchsia-boot:///#meta/blocked.cm");
        let _ = responder3.send(Ok(&fdi::MatchCompositeNodeSpecResult {
            driver: Some(match_info),
            ..Default::default()
        }));
        assert_eq!(add3.await, Ok(()));
        assert_eq!(
            driver_runner.add_spec(make_test_spec("blocked-spec", None, [1, 2])).await,
            Ok(())
        );
        assert_eq!(
            driver_runner.add_spec(make_test_spec("blocked-spec", None, [1, 3])).await,
            Err(fdf::CompositeNodeSpecError::AlreadyExists)
        );
    }

    #[fuchsia::test(logging = false)]
    async fn test_composite_rebind_and_match_unmatched_skip_while_rebinding() {
        let (driver_runner, mut index_stream) = create_test_runner_with_index();

        type SpecResult = Result<Option<fdf::CompositeDriverMatch>, zx::Status>;
        let park_specs: Rc<RefCell<HashSet<String>>> = Rc::new(RefCell::new(HashSet::new()));
        let spec_responses: Rc<RefCell<std::collections::HashMap<String, SpecResult>>> =
            Rc::new(RefCell::new(std::collections::HashMap::new()));
        let match_calls = Rc::new(RefCell::new(Vec::<(String, Option<String>)>::new()));
        let (parked_tx, mut parked_rx) = mpsc::unbounded();

        let park_specs_srv = park_specs.clone();
        let spec_responses_srv = spec_responses.clone();
        let match_calls_srv = match_calls.clone();
        driver_runner.scope.spawn_local(async move {
            while let Some(Ok(req)) = index_stream.next().await {
                match req {
                    fdi::DriverIndexRequest::MatchDriver { responder, .. } => {
                        let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                    }
                    fdi::DriverIndexRequest::MatchCompositeNodeSpec { payload, responder } => {
                        let name = payload.name.unwrap_or_default();
                        let suffix = payload.driver_url_suffix;
                        match_calls_srv.borrow_mut().push((name.clone(), suffix.clone()));
                        if park_specs_srv.borrow().contains(&name) {
                            let _ = parked_tx.unbounded_send((name, suffix, responder));
                            continue;
                        }
                        let res =
                            spec_responses_srv.borrow().get(&name).cloned().unwrap_or_else(|| {
                                Ok(Some(make_test_composite_match(
                                    "default-comp",
                                    "fuchsia-boot:///#meta/v1.cm",
                                )))
                            });
                        match res {
                            Ok(Some(driver)) => {
                                let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                                    driver: Some(driver),
                                    ..Default::default()
                                }));
                            }
                            Ok(None) => {
                                let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
                            }
                            Err(status) => {
                                let _ = responder.send(Err(status.into_raw()));
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let respond_spec = |responder: fdi::DriverIndexMatchCompositeNodeSpecResponder,
                            res: SpecResult| match res {
            Ok(Some(driver)) => {
                let _ = responder.send(Ok(&fdi::MatchCompositeNodeSpecResult {
                    driver: Some(driver),
                    ..Default::default()
                }));
            }
            Ok(None) => {
                let _ = responder.send(Err(zx::Status::NOT_FOUND.into_raw()));
            }
            Err(status) => {
                let _ = responder.send(Err(status.into_raw()));
            }
        };

        // 1. rebind: unknown spec returns NOT_FOUND; suffix is forwarded; INTERNAL error preserves
        // existing match; DriverIndex NOT_FOUND clears matched_driver.
        assert_eq!(
            driver_runner
                .composite_node_spec_manager
                .rebind("missing-spec".to_string(), None)
                .await,
            Err(zx::Status::NOT_FOUND)
        );
        assert_eq!(driver_runner.add_spec(make_test_spec("comp-spec", None, [1, 2])).await, Ok(()));
        match_calls.borrow_mut().clear();

        spec_responses.borrow_mut().insert(
            "comp-spec".to_string(),
            Ok(Some(make_test_composite_match("comp-v2", "fuchsia-boot:///#meta/v2.cm"))),
        );
        assert_eq!(
            driver_runner
                .composite_node_spec_manager
                .rebind("comp-spec".to_string(), Some("v2.cm".to_string()))
                .await,
            Ok(())
        );
        assert_eq!(
            match_calls.borrow().as_slice(),
            &[("comp-spec".to_string(), Some("v2.cm".to_string()))]
        );
        assert_eq!(
            driver_runner.get_composite_specs_info(Some("comp-spec"))[0]
                .matched_driver
                .as_ref()
                .and_then(|m| m.composite_driver.as_ref())
                .and_then(|d| d.driver_info.as_ref())
                .and_then(|i| i.url.as_deref()),
            Some("fuchsia-boot:///#meta/v2.cm")
        );

        spec_responses.borrow_mut().insert("comp-spec".to_string(), Err(zx::Status::INTERNAL));
        assert_eq!(
            driver_runner.composite_node_spec_manager.rebind("comp-spec".to_string(), None).await,
            Err(zx::Status::INTERNAL)
        );
        assert!(
            driver_runner.get_composite_specs_info(Some("comp-spec"))[0].matched_driver.is_some()
        );

        spec_responses.borrow_mut().insert("comp-spec".to_string(), Ok(None));
        assert_eq!(
            driver_runner
                .composite_node_spec_manager
                .rebind("comp-spec".to_string(), Some("absent.cm".to_string()))
                .await,
            Ok(())
        );
        assert!(
            driver_runner.get_composite_specs_info(Some("comp-spec"))[0].matched_driver.is_none()
        );
        // Rematch comp-spec via match_unmatched_specs so it does not stay unmatched in later
        // subtests.
        spec_responses.borrow_mut().insert(
            "comp-spec".to_string(),
            Ok(Some(make_test_composite_match("comp-only", "fuchsia-boot:///#meta/comp-only.cm"))),
        );
        driver_runner.composite_node_spec_manager.match_unmatched_specs().await;
        assert!(
            driver_runner.get_composite_specs_info(Some("comp-spec"))[0].matched_driver.is_some()
        );

        // 2. match_unmatched_specs must skip a spec currently in rebind while spec.remove is in
        // flight (matched_driver is already None while rx.await is still pending).
        let mut parent_node_endpoints = Vec::new();
        for (name, val) in [("p0", 10u32), ("p1", 20u32)] {
            let (c, c_srv) = fidl::endpoints::create_endpoints::<fdf::NodeControllerMarker>();
            let (n, n_srv) = fidl::endpoints::create_endpoints::<fdf::NodeMarker>();
            parent_node_endpoints.push((c, n));
            let node = driver_runner
                .root_node
                .add_child(
                    fdf::NodeAddArgs {
                        name: Some(name.to_string()),
                        properties2: Some(vec![fdf::NodeProperty2 {
                            key: "k".to_string(),
                            value: fdf::NodePropertyValue::IntValue(val),
                        }]),
                        ..Default::default()
                    },
                    Some(c_srv),
                    Some(n_srv),
                )
                .await
                .unwrap();
            let (tx, rx) = oneshot::channel();
            driver_runner.bind_manager.bind(
                &node,
                "",
                Rc::new(RefCell::new(driver_manager_types::BindResultTracker::new(1, tx))),
            );
            let _ = rx.await;
        }
        assert_eq!(
            driver_runner.add_spec(make_test_spec("assembled-spec", None, [10, 20])).await,
            Ok(())
        );
        while driver_runner.bind_manager.has_ongoing_bind() {
            fasync::yield_now().await;
        }

        spec_responses.borrow_mut().insert("unmatched-other".to_string(), Ok(None));
        assert_eq!(
            driver_runner.add_spec(make_test_spec("unmatched-other", None, [30, 40])).await,
            Ok(())
        );

        park_specs.borrow_mut().insert("assembled-spec".to_string());
        spec_responses.borrow_mut().insert(
            "unmatched-other".to_string(),
            Ok(Some(make_test_composite_match("other-comp", "fuchsia-boot:///#meta/other.cm"))),
        );
        match_calls.borrow_mut().clear();

        let mut rebind_fut = Box::pin(
            driver_runner.composite_node_spec_manager.rebind("assembled-spec".to_string(), None),
        );
        assert!(futures::poll!(rebind_fut.as_mut()).is_pending());
        let (req_name, _suffix, rebind_resp) = parked_rx.next().await.expect("rebind request");
        assert_eq!(req_name, "assembled-spec");

        respond_spec(
            rebind_resp,
            Ok(Some(make_test_composite_match("v2-comp", "fuchsia-boot:///#meta/v2.cm"))),
        );
        // Poll once to advance rebind into spec.remove(tx) -> rx.await. At this exact point
        // matched_driver has been cleared to None while composite node removal is still in flight.
        assert!(futures::poll!(rebind_fut.as_mut()).is_pending());
        assert!(
            driver_runner.get_composite_specs_info(Some("assembled-spec"))[0]
                .matched_driver
                .is_none()
        );

        driver_runner.composite_node_spec_manager.match_unmatched_specs().await;
        assert_eq!(
            match_calls.borrow().as_slice(),
            &[("assembled-spec".to_string(), None), ("unmatched-other".to_string(), None),]
        );
        assert!(
            driver_runner.get_composite_specs_info(Some("unmatched-other"))[0]
                .matched_driver
                .is_some()
        );
        assert_eq!(rebind_fut.await, Ok(()));
        while driver_runner.bind_manager.has_ongoing_bind() {
            fasync::yield_now().await;
        }

        // 3. Post-.await guard: if rebind starts while match_unmatched_specs already had a
        // MatchCompositeNodeSpec IPC in flight, match_unmatched_specs must not commit the stale
        // match, and rebind_composites_with_driver must skip the rebinding spec as well.
        spec_responses.borrow_mut().insert("race-spec".to_string(), Ok(None));
        assert_eq!(
            driver_runner.add_spec(make_test_spec("race-spec", None, [50, 60])).await,
            Ok(())
        );

        park_specs.borrow_mut().insert("race-spec".to_string());
        match_calls.borrow_mut().clear();

        let mut match_fut =
            Box::pin(driver_runner.composite_node_spec_manager.match_unmatched_specs());
        assert!(futures::poll!(match_fut.as_mut()).is_pending());
        let (_n, _s, match_resp) = parked_rx.next().await.expect("match_unmatched request");

        let mut race_rebind_fut = Box::pin(
            driver_runner.composite_node_spec_manager.rebind("race-spec".to_string(), None),
        );
        assert!(futures::poll!(race_rebind_fut.as_mut()).is_pending());
        let (_n, _s, race_rebind_resp) = parked_rx.next().await.expect("race rebind request");

        respond_spec(
            match_resp,
            Ok(Some(make_test_composite_match("stale", "fuchsia-boot:///#meta/stale.cm"))),
        );
        match_fut.await;
        assert!(
            driver_runner.get_composite_specs_info(Some("race-spec"))[0].matched_driver.is_none()
        );

        assert_eq!(
            driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/unrelated.cm").await,
            0
        );
        assert_eq!(
            match_calls.borrow().as_slice(),
            &[("race-spec".to_string(), None), ("race-spec".to_string(), None)]
        );

        respond_spec(
            race_rebind_resp,
            Ok(Some(make_test_composite_match("fresh", "fuchsia-boot:///#meta/fresh.cm"))),
        );
        assert_eq!(race_rebind_fut.await, Ok(()));
        assert_eq!(
            driver_runner.get_composite_specs_info(Some("race-spec"))[0]
                .matched_driver
                .as_ref()
                .and_then(|m| m.composite_driver.as_ref())
                .and_then(|d| d.driver_info.as_ref())
                .and_then(|i| i.url.as_deref()),
            Some("fuchsia-boot:///#meta/fresh.cm")
        );

        // 4. rebind_composites_with_driver also holds RebindSpecGuard while a target spec's
        // spec.remove(tx) is in flight, preventing match_unmatched_specs from racing with it.
        match_calls.borrow_mut().clear();
        let mut driver_rebind_fut =
            Box::pin(driver_runner.rebind_composites_with_driver("fuchsia-boot:///#meta/v2.cm"));
        assert!(futures::poll!(driver_rebind_fut.as_mut()).is_pending());
        let (req_name, _s, drv_resp) = parked_rx.next().await.expect("driver rebind request");
        assert_eq!(req_name, "assembled-spec");

        respond_spec(
            drv_resp,
            Ok(Some(make_test_composite_match("v3-comp", "fuchsia-boot:///#meta/v3.cm"))),
        );
        assert!(futures::poll!(driver_rebind_fut.as_mut()).is_pending());
        assert!(
            driver_runner.get_composite_specs_info(Some("assembled-spec"))[0]
                .matched_driver
                .is_none()
        );

        match_calls.borrow_mut().clear();
        driver_runner.composite_node_spec_manager.match_unmatched_specs().await;
        assert!(match_calls.borrow().is_empty());

        assert_eq!(driver_rebind_fut.await, 1);
        assert_eq!(
            driver_runner.get_composite_specs_info(Some("assembled-spec"))[0]
                .matched_driver
                .as_ref()
                .and_then(|m| m.composite_driver.as_ref())
                .and_then(|d| d.driver_info.as_ref())
                .and_then(|i| i.url.as_deref()),
            Some("fuchsia-boot:///#meta/v3.cm")
        );
        assert_eq!(parent_node_endpoints.len(), 2);
    }
}
