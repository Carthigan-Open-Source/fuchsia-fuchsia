// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fuchsia::crash_report::{FsckCrashReporter, FsckIssueCollector, FsckScope};
use crate::fuchsia::debug::create_debug_directory;
use crate::fuchsia::driver_pager::DriverPagerImpl;
use crate::fuchsia::errors::map_to_status;
use crate::fuchsia::memory_pressure::MemoryPressureMonitor;
use crate::fuchsia::power::FuchsiaPowerManager;
use crate::fuchsia::volume::MemoryPressureConfig;
use crate::fuchsia::volumes_directory::VolumesDirectory;
use anyhow::{Context, Error, bail};
use async_trait::async_trait;
use block_client::{BlockClient as _, RemoteBlockClient};
use fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker, RequestStream};
use fidl_fuchsia_fs::{AdminMarker, AdminRequest, AdminRequestStream};
use fidl_fuchsia_fs_startup::{
    CheckOptions, StartOptions, StartupMarker, StartupRequest, StartupRequestStream, VolumesMarker,
    VolumesRequest, VolumesRequestStream,
};
use fidl_fuchsia_fxfs::{
    DebugMarker, DebugRequestStream, ProfileManagerMarker, ProfileManagerRequestStream,
    VolumeInstallerMarker, VolumeInstallerRequest, VolumeInstallerRequestStream,
};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_memory_attribution as fattribution;
use fidl_fuchsia_process_lifecycle::{LifecycleRequest, LifecycleRequestStream};
use fidl_fuchsia_storage_block::{self as fblock, BlockMarker};
use fs_inspect::{FsInspect, FsInspectTree, InfoData, UsageData};
use fuchsia_async as fasync;
use fuchsia_component_client::connect_to_protocol;
use futures::TryStreamExt;
use futures::lock::Mutex;
use fxfs::filesystem::{
    DriverPager, FxFilesystem, FxFilesystemBuilder, MIN_BLOCK_SIZE, OpenFxFilesystem, mkfs,
};
use fxfs::log::*;
use fxfs::object_store::volume::root_volume;
use fxfs::serialized_types::LATEST_VERSION;
use fxfs::{fsck, metrics};
use fxfs_trace::{TraceFutureExt, trace_future_args};
use refaults_vmo::PageFaultCounter;
use std::ops::Deref;
use std::sync::{Arc, Weak};
use storage_device::DeviceHolder;
use storage_device::block_device::BlockDevice;
use storage_units::page_size;
use vfs::directory::helper::DirectlyMutable;
use vfs::execution_scope::ExecutionScope;

const FXFS_INFO_NAME: &'static str = "fxfs";

pub fn map_to_raw_status(e: Error) -> zx::sys::zx_status_t {
    map_to_status(e).into_raw()
}

pub async fn new_block_client(remote: ClientEnd<BlockMarker>) -> Result<RemoteBlockClient, Error> {
    Ok(RemoteBlockClient::new(remote.into_proxy()).await?)
}

/// Runs Fxfs as a component.
pub struct Component {
    state: Mutex<State>,

    // The execution scope of the pseudo filesystem.
    scope: ExecutionScope,

    // Background reporter for filing crash reports when fsck encounters issues.
    crash_reporter: FsckCrashReporter,

    // The root of the pseudo filesystem for the component.
    export_dir: Arc<vfs::directory::immutable::Simple>,
}

// Wrapper type to add `FsInspect` support to an `OpenFxFilesystem`.
struct InspectedFxFilesystem(OpenFxFilesystem, /*fs_id=*/ u64);

impl From<OpenFxFilesystem> for InspectedFxFilesystem {
    fn from(fs: OpenFxFilesystem) -> Self {
        Self(fs, zx::Event::create().koid().unwrap().raw_koid())
    }
}

impl Deref for InspectedFxFilesystem {
    type Target = Arc<FxFilesystem>;
    fn deref(&self) -> &Self::Target {
        &self.0.deref()
    }
}

#[async_trait]
impl FsInspect for InspectedFxFilesystem {
    fn get_info_data(&self) -> InfoData {
        let earliest_version = self.0.super_block_header().earliest_version;
        InfoData {
            id: self.1,
            fs_type: fidl_fuchsia_fs::VfsType::Fxfs.into_primitive().into(),
            name: FXFS_INFO_NAME.into(),
            version_major: LATEST_VERSION.major.into(),
            version_minor: LATEST_VERSION.minor.into(),
            block_size: self.0.block_size().get(),
            max_filename_length: fio::MAX_NAME_LENGTH,
            oldest_version: Some(format!("{}.{}", earliest_version.major, earliest_version.minor)),
        }
    }

    async fn get_usage_data(&self) -> UsageData {
        let info = self.0.get_info();
        UsageData {
            total_bytes: info.total_bytes,
            used_bytes: info.used_bytes,
            // TODO(https://fxbug.dev/42175930): Should these be moved to per-volume nodes?
            total_nodes: 0,
            used_nodes: 0,
        }
    }
}

struct RunningState {
    // We have to wrap this in an Arc, even though it itself basically just wraps an Arc, so that
    // FsInspectTree can reference `fs` as a Weak<dyn FsInspect>`.
    fs: Arc<InspectedFxFilesystem>,
    volumes: Arc<VolumesDirectory>,
    _inspect_tree: Arc<FsInspectTree>,
}

enum State {
    Stopped,
    Running(RunningState),
}

impl State {
    async fn stop(&mut self, outgoing_dir: &vfs::directory::immutable::Simple) {
        if let State::Running(RunningState { fs, volumes, .. }) =
            std::mem::replace(self, State::Stopped)
        {
            info!("Stopping Fxfs runtime; remaining connections will be forcibly closed");
            let _ = outgoing_dir.remove_entry("volumes", /* must_be_directory: */ false);
            let _ = outgoing_dir.remove_entry("debug", /* must_be_directory: */ false);
            volumes.terminate().await;
            let _ = fs.deref().close().await;
        }
    }
}

impl Component {
    pub fn new() -> Arc<Self> {
        Self::new_inner(FsckCrashReporter::new())
    }

    #[cfg(test)]
    pub(crate) fn with_crash_reporter(crash_reporter: FsckCrashReporter) -> Arc<Self> {
        Self::new_inner(crash_reporter)
    }

    fn new_inner(crash_reporter: FsckCrashReporter) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State::Stopped),
            scope: ExecutionScope::new(),
            crash_reporter,
            export_dir: vfs::directory::immutable::simple(),
        })
    }

    /// Runs Fxfs as a component.
    pub async fn run(
        self: Arc<Self>,
        outgoing_dir: zx::Channel,
        lifecycle_channel: Option<zx::Channel>,
    ) -> Result<(), Error> {
        let svc_dir = vfs::directory::immutable::simple();
        self.export_dir.add_entry("svc", svc_dir.clone()).expect("Unable to create svc dir");

        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            StartupMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        let _ = me.handle_startup_requests(requests).await;
                    }
                }
            }),
        )?;
        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            VolumesMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        me.handle_volumes_requests(requests).await;
                    }
                }
            }),
        )?;

        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            AdminMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        let _ = me.handle_admin_requests(requests).await;
                    }
                }
            }),
        )?;

        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            VolumeInstallerMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        if let Err(error) = me.handle_volume_installer_requests(requests).await {
                            error!(error:?; "failed to handle VolumeInstaller requests");
                        }
                    }
                }
            }),
        )?;

        // TODO(b/315704445): Only enable in debug builds?
        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            DebugMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        let _ = me.handle_debug_requests(requests).await;
                    }
                }
            }),
        )?;

        let weak = Arc::downgrade(&self);
        svc_dir.add_entry(
            ProfileManagerMarker::PROTOCOL_NAME,
            vfs::service::host(move |requests| {
                let weak = weak.clone();
                async move {
                    if let Some(me) = weak.upgrade() {
                        let _ = me.handle_profile_requests(requests).await;
                    }
                }
            }),
        )?;

        vfs::directory::serve_on(
            self.export_dir.clone(),
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::PERM_EXECUTABLE,
            self.scope.clone(),
            fidl::endpoints::ServerEnd::new(outgoing_dir),
        );

        if let Some(channel) = lifecycle_channel {
            let me = self.clone();
            self.scope.spawn(async move {
                if let Err(error) = me.handle_lifecycle_requests(channel).await {
                    warn!(error:?; "handle_lifecycle_requests");
                }
            });
        }

        self.scope.wait().await;

        Ok(())
    }

    async fn handle_startup_requests(&self, mut stream: StartupRequestStream) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await? {
            match request {
                StartupRequest::Start { responder, device, options } => {
                    async move {
                        responder.send(self.handle_start(device, options).await.map_err(|error| {
                            error!(error:?; "handle_start failed");
                            map_to_raw_status(error)
                        }))
                    }
                    .trace(trace_future_args!("Startup::Start"))
                    .await?
                }
                StartupRequest::Format { responder, device, .. } => {
                    async move {
                        responder.send(self.handle_format(device).await.map_err(|error| {
                            error!(error:?; "handle_format failed");
                            map_to_raw_status(error)
                        }))
                    }
                    .trace(trace_future_args!("Startup::Format"))
                    .await?
                }
                StartupRequest::Check { responder, device, options } => {
                    async move {
                        responder.send(self.handle_check(device, options).await.map_err(|error| {
                            error!(error:?; "handle_check failed");
                            map_to_raw_status(error)
                        }))
                    }
                    .trace(trace_future_args!("Startup::Check"))
                    .await?
                }
            }
        }
        Ok(())
    }

    async fn handle_start(
        &self,
        device: ClientEnd<BlockMarker>,
        options: StartOptions,
    ) -> Result<(), Error> {
        info!(options:?; "Received start request");
        let mut state = self.state.lock().await;
        // TODO(https://fxbug.dev/42174810): This is not very graceful.  It would be better for the
        // client to explicitly shut down all volumes first, and make this fail if there are
        // remaining active connections.  Fix the bug in fs_test which requires this.
        state.stop(&self.export_dir).await;
        let fsck_collector =
            options.fsck_before_start.unwrap_or(false).then(FsckIssueCollector::default);
        let res = self.start_serving(&mut state, device, options, fsck_collector.as_ref()).await;
        if let Some(collector) = fsck_collector {
            self.crash_reporter.report_result(FsckScope::Filesystem, &collector, &res);
        }
        res
    }

    async fn start_serving(
        &self,
        state: &mut State,
        device: ClientEnd<BlockMarker>,
        options: StartOptions,
        fsck_collector: Option<&FsckIssueCollector>,
    ) -> Result<(), Error> {
        let block_proxy = device.into_proxy();
        let (mapper_proxy, server_end) = fidl::endpoints::create_proxy::<fblock::MapperMarker>();
        let driver_pager = match block_proxy.connect_mapper(server_end).await {
            Ok(Ok(())) => match DriverPagerImpl::new(&mapper_proxy).await {
                Ok(pager) => {
                    info!("Connected to mapper; layer and fsverity files will be driver-paged");
                    Some(Arc::new(pager) as Arc<dyn DriverPager>)
                }
                Err(error) => {
                    warn!(
                        error:?;
                        "Failed to initialize driver pager; falling back to Fxfs reads"
                    );
                    None
                }
            },
            Ok(Err(status)) => {
                info!(status:?; "Device does not support Mapper; using Fxfs reads");
                None
            }
            Err(error) => {
                warn!(error:?; "Failed to connect mapper; using Fxfs reads");
                None
            }
        };
        let client = RemoteBlockClient::new(block_proxy).await?;

        // TODO(https://fxbug.dev/42063349) Add support for block sizes greater than the page size.
        let page_size = page_size();
        assert!(client.block_size() <= page_size.get() as u32);
        assert!(page_size.get() == MIN_BLOCK_SIZE.get());

        let mut builder = FxFilesystemBuilder::new()
            .fsck_after_every_transaction(options.fsck_after_every_transaction.unwrap_or(false))
            .read_only(options.read_only.unwrap_or(false))
            .inline_crypto_enabled(options.inline_crypto_enabled.unwrap_or(false))
            .barriers_enabled(options.barriers_enabled.unwrap_or(false))
            .allow_type3_blobs(options.allow_type3_blobs.unwrap_or(false))
            .driver_pager(driver_pager)
            .power_manager(FuchsiaPowerManager::new());
        if let Some(collector) = fsck_collector {
            builder = builder.fsck_before_open_on_error(collector.on_error());
        }
        let fs = builder
            .open(DeviceHolder::new(
                BlockDevice::new(client, options.read_only.unwrap_or(false)).await?,
            ))
            .await?;
        let root_volume = root_volume(fs.clone()).await?;
        let fs: Arc<InspectedFxFilesystem> = Arc::new(fs.into());
        let weak_fs = Arc::downgrade(&fs) as Weak<dyn FsInspect + Send + Sync>;
        let inspect_tree =
            Arc::new(FsInspectTree::new(weak_fs, fuchsia_inspect::component::inspector().root()));

        let page_fault_counter = Arc::new(PageFaultCounter::new()?);
        connect_to_protocol::<fattribution::PagerStatsSinkMarker>()?
            .send_pager_stats(page_fault_counter.readonly_vmo()?)?;

        let mem_monitor = match MemoryPressureMonitor::start() {
            Ok(v) => Some(v),
            Err(error) => {
                warn!(
                    error:?;
                    "Failed to connect to memory pressure monitor. Running \
                     without pressure awareness."
                );
                None
            }
        };

        let volumes = VolumesDirectory::new(
            root_volume,
            Arc::downgrade(&inspect_tree),
            mem_monitor,
            page_fault_counter,
            MemoryPressureConfig::default(),
        )
        .await?;
        volumes.set_fsck_crash_reporter(self.crash_reporter.clone());

        self.export_dir.add_entry_may_overwrite(
            "volumes",
            volumes.directory_node().clone(),
            /* overwrite: */ true,
        )?;

        let debug = create_debug_directory(&**fs, &volumes);
        self.export_dir.add_entry_may_overwrite("debug", debug, true)?;

        fs.allocator().track_statistics(&metrics::detail(), "allocator");
        fs.journal().track_statistics(&metrics::detail(), "journal");
        fs.object_manager().track_statistics(&metrics::detail(), "object_manager");

        let info = fs.get_info();
        info!(
            device_size = info.total_bytes,
            used = info.used_bytes,
            free = info.total_bytes - info.used_bytes;
            "Mounted"
        );

        if let Some(profile_time) = options.startup_profiling_seconds.filter(|&t| t > 0) {
            // Unwrap ok, shouldn't have anything else recording or replaying this early in
            // startup.
            volumes
                .record_and_replay_profile(
                    None,
                    storage_profile::BOOT_PROFILE_NAME.to_owned(),
                    profile_time,
                )
                .await
                .unwrap();
        }

        *state = State::Running(RunningState { fs, volumes, _inspect_tree: inspect_tree });

        Ok(())
    }

    async fn handle_format(&self, device: ClientEnd<BlockMarker>) -> Result<(), Error> {
        let device = DeviceHolder::new(
            BlockDevice::new(new_block_client(device).await?, /* read_only: */ false).await?,
        );
        mkfs(device).await?;
        info!("Formatted filesystem");
        Ok(())
    }

    async fn handle_check(
        &self,
        device: ClientEnd<BlockMarker>,
        _options: CheckOptions,
    ) -> Result<(), Error> {
        let state = self.state.lock().await;
        let collector = FsckIssueCollector::default();
        let res = async {
            let (fs_container, fs) = match *state {
                State::Stopped => {
                    let client = new_block_client(device).await?;
                    let fs_container = FxFilesystemBuilder::new()
                        .read_only(true)
                        .open(DeviceHolder::new(
                            BlockDevice::new(client, /* read_only: */ true).await?,
                        ))
                        .await?;
                    let fs = fs_container.clone();
                    (Some(fs_container), fs)
                }
                State::Running(RunningState { ref fs, .. }) => (None, fs.deref().deref().clone()),
            };
            let res = fsck::fsck_with_options(
                fs.clone(),
                &fsck::FsckOptions { on_error: collector.on_error(), ..Default::default() },
            )
            .await;
            if let Some(fs_container) = fs_container {
                let _ = fs_container.close().await;
            }
            res
        }
        .await;
        self.crash_reporter.report_result(FsckScope::Filesystem, &collector, &res);
        // TODO(https://fxbug.dev/311550633): Stash ok res in inspect.
        let result = res?;
        info!(
            fragmentation:? = result.fragmentation,
            warnings = result.warnings.len();
            "handle_check for fs complete"
        );
        Ok(())
    }

    async fn handle_admin_requests(&self, mut stream: AdminRequestStream) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await.context("Reading request")? {
            if self.handle_admin(request).await? {
                break;
            }
        }
        Ok(())
    }

    // Returns true if we should close the connection.
    async fn handle_admin(&self, req: AdminRequest) -> Result<bool, Error> {
        match req {
            AdminRequest::Shutdown { responder } => {
                async move {
                    info!("Received shutdown request");
                    self.shutdown().await;
                    responder
                        .send()
                        .unwrap_or_else(|error| warn!(error:?; "Failed to send shutdown response"));
                }
                .trace(trace_future_args!("Admin::Shutdown"))
                .await;
                return Ok(true);
            }
        }
    }

    /// Handles fuchsia.fxfs.Debug requests, providing live debugging internals of the running
    /// filesystem.  Requests are only valid once the component is running and are forwarded to
    /// `VolumesDirectory`, which applies them filesystem-wide.
    async fn handle_debug_requests(&self, mut stream: DebugRequestStream) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await.context("Reading request")? {
            let volumes = match &*self.state.lock().await {
                State::Stopped => {
                    info!("Debug commands are not valid unless filesystem is running.");
                    bail!("Filesystem not running");
                }
                State::Running(RunningState { volumes, .. }) => volumes.clone(),
            };
            // The state lock is not held here so that long-running debug operations (e.g. a forced
            // compaction) do not block shutdown or other state transitions.
            volumes.handle_debug_request(request).await.context("Handling debug request")?;
        }
        Ok(())
    }

    /// Handles fuchsia.fxfs.ProfileManager requests for recording and replaying I/O profiles.
    async fn handle_profile_requests(
        &self,
        mut stream: ProfileManagerRequestStream,
    ) -> Result<(), Error> {
        while let Some(request) = stream.try_next().await.context("Reading request")? {
            let state = self.state.lock().await;
            let volumes = match &*state {
                State::Stopped => {
                    info!("Profile commands are not valid unless filesystem is running.");
                    bail!("Filesystem not running");
                }
                State::Running(RunningState { volumes, .. }) => volumes.clone(),
            };
            volumes.handle_profile_request(request).await?;
        }
        Ok(())
    }

    async fn shutdown(&self) {
        self.state.lock().await.stop(&self.export_dir).await;
        self.crash_reporter.shutdown().await;
        info!("Filesystem terminated");
    }

    async fn handle_volumes_requests(&self, mut stream: VolumesRequestStream) {
        let volumes =
            if let State::Running(RunningState { volumes, .. }) = &*self.state.lock().await {
                volumes.clone()
            } else {
                let _ = stream.into_inner().0.shutdown_with_epitaph(zx::Status::BAD_STATE);
                return;
            };
        while let Ok(Some(request)) = stream.try_next().await {
            match request {
                VolumesRequest::Create {
                    name,
                    outgoing_directory,
                    create_options,
                    mount_options,
                    responder,
                } => {
                    async {
                        info!(
                            name = name.as_str();
                            "Create {}volume",
                            if mount_options.crypt.is_some() { "encrypted " } else { "" }
                        );
                        responder
                            .send(
                                volumes
                                    .create_and_serve_volume(
                                        &name,
                                        outgoing_directory.into_channel().into(),
                                        mount_options,
                                        create_options,
                                    )
                                    .await
                                    .map_err(map_to_raw_status),
                            )
                            .unwrap_or_else(
                                |error| warn!(error:?; "Failed to send volume creation response"),
                            );
                    }
                    .trace(trace_future_args!("Volumes::Create"))
                    .await;
                }
                VolumesRequest::CreateRemote {
                    name,
                    create_options,
                    mount_options,
                    volume,
                    responder,
                } => {
                    async {
                        info!(
                            name = name.as_str();
                            "Create remote {}volume",
                            if mount_options.crypt.is_some() { "encrypted " } else { "" }
                        );
                        let result = volumes
                            .create_and_serve_remote_volume(
                                &name,
                                mount_options,
                                create_options,
                                volume,
                            )
                            .await;
                        let send_result = match result {
                            Ok((info, initial_layers, guid)) => {
                                responder.send(Ok((info, initial_layers, &guid)))
                            }
                            Err(error) => responder.send(Err(map_to_raw_status(error))),
                        };
                        send_result.unwrap_or_else(|error| {
                            warn!(error:?; "Failed to send remote volume creation response");
                        });
                    }
                    .trace(trace_future_args!("Volumes::CreateRemote"))
                    .await;
                }
                VolumesRequest::Remove { name, responder } => {
                    async {
                        info!(name = name.as_str(); "Remove volume");
                        responder
                            .send(volumes.remove_volume(&name).await.map_err(map_to_raw_status))
                            .unwrap_or_else(
                                |error| warn!(error:?; "Failed to send volume removal response"),
                            );
                    }
                    .trace(trace_future_args!("Volumes::Remove"))
                    .await;
                }
                VolumesRequest::GetInfo { responder } => {
                    async move {
                        responder.send(Err(zx::Status::NOT_SUPPORTED.into_raw())).unwrap_or_else(
                            |error| warn!(error:?; "Failed to send volume removal response"),
                        )
                    }
                    .trace(trace_future_args!("Volumes::GetInfo"))
                    .await;
                }
            }
        }
    }

    async fn handle_lifecycle_requests(&self, lifecycle_channel: zx::Channel) -> Result<(), Error> {
        let mut stream =
            LifecycleRequestStream::from_channel(fasync::Channel::from_channel(lifecycle_channel));
        match stream.try_next().await.context("Reading request")? {
            Some(LifecycleRequest::Stop { .. }) => {
                info!("Received Lifecycle::Stop request");
                self.shutdown().await;
            }
            None => {}
        }
        Ok(())
    }

    async fn handle_volume_installer_requests(
        &self,
        mut stream: VolumeInstallerRequestStream,
    ) -> Result<(), Error> {
        let volumes =
            if let State::Running(RunningState { volumes, .. }) = &*self.state.lock().await {
                volumes.clone()
            } else {
                let _ = stream.into_inner().0.shutdown_with_epitaph(zx::Status::BAD_STATE);
                return Err(zx::Status::BAD_STATE).context("fxfs component not running");
            };
        while let Some(request) = stream.try_next().await.context("reading request")? {
            match request {
                VolumeInstallerRequest::Install { src, image_file, dst, responder } => {
                    async {
                        let response = volumes.install_volume(&src, &image_file, &dst).await;
                        responder.send(response.map_err(|error| {
                            error!(error:?; "install failed");
                            map_to_raw_status(error)
                        }))
                    }
                    .trace(trace_future_args!("VolumeInstaller::Install"))
                    .await?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Component, new_block_client};
    use fidl::endpoints::{ClientEnd, Proxy};
    use fidl_fuchsia_fs::AdminMarker;
    use fidl_fuchsia_fs_startup::{
        CheckOptions, CreateOptions, FormatOptions, MountOptions, StartOptions, StartupMarker,
        StartupProxy, VolumeMarker, VolumesMarker, VolumesProxy,
    };
    use fidl_fuchsia_fxfs::{CryptManagementMarker, CryptMarker, DebugMarker, KeyPurpose};
    use fidl_fuchsia_io as fio;
    use fidl_fuchsia_process_lifecycle::{LifecycleMarker, LifecycleProxy};
    use fuchsia_async as fasync;
    use fuchsia_component_client::connect_to_protocol_at_dir_svc;
    use fuchsia_fs::directory::readdir;
    use futures::future::{BoxFuture, FusedFuture, FutureExt};
    use futures::{pin_mut, select};
    use fxfs::filesystem::FxFilesystem;
    use fxfs::object_store::transaction::{Options, lock_keys};
    use fxfs::object_store::volume::root_volume;
    use fxfs::object_store::{NewChildStoreOptions, StoreOptions};
    use std::pin::Pin;
    use std::sync::Arc;
    use storage_device::DeviceHolder;
    use storage_device::block_device::BlockDevice;
    use test_vmo_backed_block_server::VmoBackedServer;

    async fn run_test(
        callback: impl Fn(&fio::DirectoryProxy, LifecycleProxy) -> BoxFuture<'static, ()>,
    ) -> (Pin<Box<impl FusedFuture>>, Arc<VmoBackedServer>) {
        const BLOCK_SIZE: u32 = 512;
        let block_server = Arc::new(
            VmoBackedServer::new(16384, BLOCK_SIZE, &[]).expect("Failed to create VmoBackedServer"),
        );

        {
            let fs = FxFilesystem::new_empty(DeviceHolder::new(
                BlockDevice::new(
                    new_block_client(block_server.connect())
                        .await
                        .expect("Unable to create block client"),
                    false,
                )
                .await
                .unwrap(),
            ))
            .await
            .expect("FxFilesystem::new_empty failed");
            {
                let root_volume = root_volume(fs.clone()).await.expect("Open root_volume failed");
                root_volume
                    .new_volume("default", NewChildStoreOptions::default())
                    .await
                    .expect("Create volume failed");
            }
            fs.close().await.expect("close failed");
        }

        let (client_end, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();

        let (lifecycle_client, lifecycle_server) =
            fidl::endpoints::create_proxy::<LifecycleMarker>();

        let mut component_task = Box::pin(
            async {
                Component::new()
                    .run(server_end.into_channel(), Some(lifecycle_server.into_channel()))
                    .await
                    .expect("Failed to run component");
            }
            .fuse(),
        );

        let startup_proxy = connect_to_protocol_at_dir_svc::<StartupMarker>(&client_end)
            .expect("Unable to connect to Startup protocol");
        let block_server_connection = block_server.connect();
        let task = async {
            startup_proxy
                .start(block_server_connection, &StartOptions::default())
                .await
                .expect("Start failed (FIDL)")
                .expect("Start failed");
            callback(&client_end, lifecycle_client).await;
        }
        .fuse();

        pin_mut!(task);

        loop {
            select! {
                () = component_task => {},
                () = task => break,
            }
        }

        (component_task, block_server)
    }

    #[fuchsia::test(threads = 2)]
    async fn test_clear_caches() {
        let (component_task, _block_server) = run_test(|client, _| {
            let debug_proxy = connect_to_protocol_at_dir_svc::<DebugMarker>(client)
                .expect("Unable to connect to Debug protocol");
            let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(client)
                .expect("Unable to connect to Admin protocol");
            async move {
                debug_proxy
                    .clear_caches()
                    .await
                    .expect("clear_caches failed (FIDL)")
                    .expect("clear_caches failed");
                admin_proxy.shutdown().await.expect("shutdown failed");
            }
            .boxed()
        })
        .await;
        component_task.await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_shutdown() {
        let (component_task, _block_server) = run_test(|client, _| {
            let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(client)
                .expect("Unable to connect to Admin protocol");
            async move {
                admin_proxy.shutdown().await.expect("shutdown failed");
            }
            .boxed()
        })
        .await;
        assert!(!component_task.is_terminated());
    }

    #[fuchsia::test(threads = 2)]
    async fn test_lifecycle_stop() {
        let (component_task, _block_server) = run_test(|_, lifecycle_client| {
            lifecycle_client.stop().expect("Stop failed");
            async move {
                fasync::OnSignals::new(
                    &lifecycle_client.into_channel().expect("into_channel failed"),
                    zx::Signals::CHANNEL_PEER_CLOSED,
                )
                .await
                .expect("OnSignals failed");
            }
            .boxed()
        })
        .await;
        component_task.await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_create_and_remove() {
        let (component_task, _block_server) = run_test(|client, _| {
            let volumes_proxy = connect_to_protocol_at_dir_svc::<VolumesMarker>(client)
                .expect("Unable to connect to Volumes protocol");

            let fs_admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(client)
                .expect("Unable to connect to Admin protocol");

            async move {
                let (dir_proxy, server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_proxy
                    .create("test", server_end, CreateOptions::default(), MountOptions::default())
                    .await
                    .expect("fidl failed")
                    .expect("create failed");

                // This should fail whilst the volume is mounted.
                volumes_proxy
                    .remove("test")
                    .await
                    .expect("fidl failed")
                    .expect_err("remove succeeded");

                let volume_admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(&dir_proxy)
                    .expect("Unable to connect to Admin protocol");
                volume_admin_proxy.shutdown().await.expect("shutdown failed");

                // Creating another volume with the same name should fail.
                let (_dir_proxy, server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_proxy
                    .create("test", server_end, CreateOptions::default(), MountOptions::default())
                    .await
                    .expect("fidl failed")
                    .expect_err("create succeeded");

                volumes_proxy.remove("test").await.expect("fidl failed").expect("remove failed");

                // Removing a non-existent volume should fail.
                volumes_proxy
                    .remove("test")
                    .await
                    .expect("fidl failed")
                    .expect_err("remove failed");

                // Create the same volume again and it should now succeed.
                let (_dir_proxy, server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_proxy
                    .create("test", server_end, CreateOptions::default(), MountOptions::default())
                    .await
                    .expect("fidl failed")
                    .expect("create failed");

                fs_admin_proxy.shutdown().await.expect("shutdown failed");
            }
            .boxed()
        })
        .await;
        component_task.await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_volumes_enumeration() {
        let (component_task, _block_server) = run_test(|client, _| {
            let volumes_proxy = connect_to_protocol_at_dir_svc::<VolumesMarker>(client)
                .expect("Unable to connect to Volumes protocol");

            let (volumes_dir_proxy, server_end) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            client
                .open("volumes", fio::PERM_READABLE, &Default::default(), server_end.into_channel())
                .expect("open failed");

            let fs_admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(client)
                .expect("Unable to connect to Admin protocol");

            async move {
                let (_dir_proxy, server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                volumes_proxy
                    .create("test", server_end, CreateOptions::default(), MountOptions::default())
                    .await
                    .expect("fidl failed")
                    .expect("create failed");

                let entries = readdir(&volumes_dir_proxy).await.expect("readdir failed");
                let mut entry_names = entries.iter().map(|d| d.name.as_str()).collect::<Vec<_>>();
                entry_names.sort();
                assert_eq!(entry_names, ["default", "test"]);

                fs_admin_proxy.shutdown().await.expect("shutdown failed");
            }
            .boxed()
        })
        .await;
        component_task.await;
    }

    #[fuchsia::test(threads = 2)]
    async fn test_create_with_guid() {
        let (component_task, block_server) = run_test(|client, _| {
            let volumes_proxy = connect_to_protocol_at_dir_svc::<VolumesMarker>(client)
                .expect("Unable to connect to Volumes protocol");
            let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(client)
                .expect("Unable to connect to Admin protocol");
            async move {
                let (_dir_proxy, server_end) =
                    fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
                let guid = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
                volumes_proxy
                    .create(
                        "test_guid",
                        server_end,
                        CreateOptions { guid: Some(guid), ..Default::default() },
                        MountOptions::default(),
                    )
                    .await
                    .expect("fidl failed")
                    .expect("create failed");
                admin_proxy.shutdown().await.expect("shutdown failed");
            }
            .boxed()
        })
        .await;
        component_task.await;

        // Verify the GUID
        let fs = FxFilesystem::open(DeviceHolder::new(
            BlockDevice::new(
                new_block_client(block_server.connect())
                    .await
                    .expect("Unable to create block client"),
                false,
            )
            .await
            .unwrap(),
        ))
        .await
        .expect("FxFilesystem::open failed");
        {
            let root_volume = root_volume(fs.clone()).await.expect("Open root_volume failed");
            let vol = root_volume
                .volume("test_guid", StoreOptions::default())
                .await
                .expect("Open volume failed");
            assert_eq!(vol.guid(), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        }
        fs.close().await.expect("close failed");
    }

    #[fuchsia::test(threads = 2)]
    async fn test_start_with_fsck_before_start() {
        const BLOCK_SIZE: u32 = 512;
        const BLOCK_COUNT: u64 = 16384;
        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );

        {
            let fs = FxFilesystem::new_empty(DeviceHolder::new(
                BlockDevice::new(
                    new_block_client(block_server.connect())
                        .await
                        .expect("Unable to create block client"),
                    false,
                )
                .await
                .unwrap(),
            ))
            .await
            .expect("FxFilesystem::new_empty failed");
            fs.close().await.expect("close failed");
        }

        let (client_end, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        let (lifecycle_client, lifecycle_server) =
            fidl::endpoints::create_proxy::<LifecycleMarker>();

        let mut component_task = Box::pin(
            async {
                Component::new()
                    .run(server_end.into_channel(), Some(lifecycle_server.into_channel()))
                    .await
                    .expect("Failed to run component");
            }
            .fuse(),
        );

        let block_server_clone = block_server.clone();
        let task = async move {
            let startup_proxy = connect_to_protocol_at_dir_svc::<StartupMarker>(&client_end)
                .expect("Unable to connect to Startup protocol");
            let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(&client_end)
                .expect("Unable to connect to Admin protocol");

            // Healthy filesystem succeeds with fsck_before_start.
            startup_proxy
                .start(
                    block_server_clone.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect("Start with fsck_before_start failed on healthy fs");
            admin_proxy.shutdown().await.expect("shutdown failed");

            // Inject an extra allocation so fsck fails.
            {
                let fs = FxFilesystem::open(DeviceHolder::new(
                    BlockDevice::new(
                        new_block_client(block_server_clone.connect())
                            .await
                            .expect("Unable to create block client"),
                        false,
                    )
                    .await
                    .unwrap(),
                ))
                .await
                .expect("FxFilesystem::open failed");
                let mut transaction = fs
                    .root_store()
                    .new_transaction(lock_keys![], Options::default())
                    .await
                    .expect("new_transaction failed");
                let end = fs.block_size().align_down(BLOCK_COUNT * BLOCK_SIZE as u64);
                fs.allocator()
                    .mark_allocated(&mut transaction, 4, end - fs.block_size()..end)
                    .expect("mark_allocated failed");
                transaction.commit().await.expect("commit failed");
                fs.close().await.expect("close failed");
            }

            // Starting with fsck_before_start must fail and leave the component stopped.
            let status = startup_proxy
                .start(
                    block_server_clone.connect(),
                    &StartOptions { fsck_before_start: Some(true), ..Default::default() },
                )
                .await
                .expect("Start failed (FIDL)")
                .expect_err("Start with fsck_before_start succeeded on corrupt fs");
            assert_eq!(zx::Status::err_from_raw(status), zx::Status::INTERNAL);

            // A subsequent Start on the same component instance still works.
            startup_proxy
                .start(block_server_clone.connect(), &StartOptions::default())
                .await
                .expect("Start failed (FIDL)")
                .expect("Subsequent Start failed after failed fsck_before_start");
            let admin_proxy = connect_to_protocol_at_dir_svc::<AdminMarker>(&client_end)
                .expect("Unable to connect to Admin protocol");
            admin_proxy.shutdown().await.expect("shutdown failed");
            drop(lifecycle_client);
        }
        .fuse();

        pin_mut!(task);
        loop {
            select! {
                () = component_task => {},
                () = task => break,
            }
        }
        component_task.await;
    }

    // Runs `VmoBackedServer` on an isolated thread + executor so synchronous layer-pager faults
    // cannot starve the block driver when pager-backed layer files are in use.
    struct DedicatedBlockServer {
        tx: futures::channel::mpsc::UnboundedSender<
            futures::channel::oneshot::Sender<ClientEnd<super::BlockMarker>>,
        >,
        join: Option<std::thread::JoinHandle<()>>,
    }

    impl DedicatedBlockServer {
        fn new(block_count: u64, block_size: u32) -> Self {
            let (tx, mut rx) = futures::channel::mpsc::unbounded::<
                futures::channel::oneshot::Sender<ClientEnd<super::BlockMarker>>,
            >();
            let join = std::thread::spawn(move || {
                fasync::SendExecutorBuilder::new().num_threads(2).build().run(async move {
                    let server = Arc::new(
                        VmoBackedServer::new(block_count, block_size, &[])
                            .expect("Failed to create VmoBackedServer"),
                    );
                    let scope = fasync::Scope::new();
                    while let Some(reply) = futures::StreamExt::next(&mut rx).await {
                        let (client, stream_server) =
                            fidl::endpoints::create_endpoints::<super::BlockMarker>();
                        let server_clone = server.clone();
                        scope.spawn(async move {
                            let _ = server_clone.serve(stream_server.into_stream()).await;
                        });
                        let _ = reply.send(client);
                    }
                    scope.await;
                });
            });
            Self { tx, join: Some(join) }
        }

        async fn connect(&self) -> ClientEnd<super::BlockMarker> {
            let (reply_tx, reply_rx) = futures::channel::oneshot::channel();
            self.tx.unbounded_send(reply_tx).expect("block server thread stopped");
            reply_rx.await.expect("block server failed to connect")
        }
    }

    impl Drop for DedicatedBlockServer {
        fn drop(&mut self) {
            self.tx.close_channel();
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    struct TestComponent {
        export_dir: fio::DirectoryProxy,
        startup: StartupProxy,
        volumes: Option<VolumesProxy>,
        lifecycle: LifecycleProxy,
        scope: fasync::Scope,
    }

    impl TestComponent {
        fn launch() -> Self {
            let (export_dir, export_server) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            let (lifecycle, lifecycle_server) = fidl::endpoints::create_proxy::<LifecycleMarker>();
            let startup = connect_to_protocol_at_dir_svc::<StartupMarker>(&export_dir)
                .expect("Unable to connect to Startup protocol");
            let scope = fasync::Scope::new();
            scope.spawn(async move {
                Component::new()
                    .run(export_server.into_channel(), Some(lifecycle_server.into_channel()))
                    .await
                    .expect("Failed to run component");
            });
            Self { export_dir, startup, volumes: None, lifecycle, scope }
        }

        async fn format_and_start(&mut self, block_server: &DedicatedBlockServer) {
            self.startup
                .format(block_server.connect().await, &FormatOptions::default())
                .await
                .expect("Format failed (FIDL)")
                .expect("Format failed");
            self.start(block_server).await;
        }

        async fn start(&mut self, block_server: &DedicatedBlockServer) {
            self.startup
                .start(block_server.connect().await, &StartOptions::default())
                .await
                .expect("Start failed (FIDL)")
                .expect("Start failed");
            self.volumes = Some(
                connect_to_protocol_at_dir_svc::<VolumesMarker>(&self.export_dir)
                    .expect("Unable to connect to Volumes protocol"),
            );
        }

        fn volumes(&self) -> &VolumesProxy {
            self.volumes.as_ref().expect("Component not started")
        }

        async fn stop(self) {
            if let Ok(admin) = connect_to_protocol_at_dir_svc::<AdminMarker>(&self.export_dir) {
                let _ = admin.shutdown().await;
            }
            drop((self.volumes, self.startup, self.export_dir, self.lifecycle));
            self.scope.await;
        }
    }

    struct TestCrypt {
        service: Arc<fxfs_crypt::CryptService>,
        scope: fasync::Scope,
    }

    impl TestCrypt {
        async fn new() -> Self {
            let service = Arc::new(fxfs_crypt::CryptService::new());
            let scope = fasync::Scope::new();
            let (mgmt_proxy, mgmt_server) =
                fidl::endpoints::create_proxy::<CryptManagementMarker>();
            let svc = service.clone();
            scope.spawn(async move {
                let _ = svc
                    .handle_request(fxfs_crypt::Services::CryptManagement(
                        mgmt_server.into_stream(),
                    ))
                    .await;
            });
            let data_key_id = [0u8; 16];
            let mut metadata_key_id = [0u8; 16];
            metadata_key_id[0] = 1;
            mgmt_proxy
                .add_wrapping_key(&data_key_id, &fxfs_insecure_crypto::DATA_KEY)
                .await
                .expect("add_wrapping_key data FIDL failed")
                .expect("add_wrapping_key data failed");
            mgmt_proxy
                .add_wrapping_key(&metadata_key_id, &fxfs_insecure_crypto::METADATA_KEY)
                .await
                .expect("add_wrapping_key metadata FIDL failed")
                .expect("add_wrapping_key metadata failed");
            mgmt_proxy
                .set_active_key(KeyPurpose::Data, &data_key_id)
                .await
                .expect("set_active_key data FIDL failed")
                .expect("set_active_key data failed");
            mgmt_proxy
                .set_active_key(KeyPurpose::Metadata, &metadata_key_id)
                .await
                .expect("set_active_key metadata FIDL failed")
                .expect("set_active_key metadata failed");
            Self { service, scope }
        }

        fn connect(&self) -> ClientEnd<CryptMarker> {
            let (client, server) = fidl::endpoints::create_endpoints::<CryptMarker>();
            let svc = self.service.clone();
            self.scope.spawn(async move {
                let _ = svc.handle_request(fxfs_crypt::Services::Crypt(server.into_stream())).await;
            });
            client
        }
    }

    async fn open_volume_root(dir_proxy: &fio::DirectoryProxy) -> fio::DirectoryProxy {
        fuchsia_fs::directory::open_directory(
            dir_proxy,
            "root",
            fio::PERM_READABLE | fio::PERM_WRITABLE,
        )
        .await
        .expect("open root failed")
    }

    async fn create_volume_and_open_root(
        volumes: &VolumesProxy,
        name: &str,
        crypt: Option<ClientEnd<CryptMarker>>,
    ) -> (fio::DirectoryProxy, fio::DirectoryProxy) {
        let (dir_proxy, server_end) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        volumes
            .create(
                name,
                server_end,
                CreateOptions::default(),
                MountOptions { crypt, ..MountOptions::default() },
            )
            .await
            .expect("Volumes::create failed (FIDL)")
            .expect("Volumes::create failed");
        let root = open_volume_root(&dir_proxy).await;
        (dir_proxy, root)
    }

    async fn mount_volume_and_open_root(
        volumes_dir: &fio::DirectoryProxy,
        name: &str,
        crypt: Option<ClientEnd<CryptMarker>>,
    ) -> (fio::DirectoryProxy, fio::DirectoryProxy) {
        let (vol_proxy, vol_server) = fidl::endpoints::create_proxy::<VolumeMarker>();
        volumes_dir
            .open(
                name,
                fio::Flags::PROTOCOL_SERVICE,
                &Default::default(),
                vol_server.into_channel(),
            )
            .expect("open volume service failed");
        let (dir_proxy, dir_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        vol_proxy
            .mount(dir_server, MountOptions { crypt, ..MountOptions::default() })
            .await
            .expect("Volume::mount failed (FIDL)")
            .expect("Volume::mount failed");
        let root = open_volume_root(&dir_proxy).await;
        (dir_proxy, root)
    }

    async fn shutdown_volume(vol_dir: fio::DirectoryProxy) {
        let vol_admin =
            connect_to_protocol_at_dir_svc::<AdminMarker>(&vol_dir).expect("Admin connect failed");
        let _ = vol_admin.shutdown().await;
    }

    async fn create_empty_files(
        dir: &fio::DirectoryProxy,
        prefix: &str,
        count: usize,
    ) -> Vec<String> {
        let mut names = Vec::with_capacity(count);
        for i in 0..count {
            let name = format!("{prefix}_{i:04}_{:0<230}", 0);
            let file = fuchsia_fs::directory::open_file(
                dir,
                &name,
                fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
            )
            .await
            .expect("create empty file failed");
            file.close()
                .await
                .expect("close FIDL failed")
                .map_err(zx::Status::err_from_raw)
                .expect("close empty file failed");
            names.push(name);
        }
        names
    }

    async fn fill_disk_to_no_space(root_dir: &fio::DirectoryProxy) {
        let filler = fuchsia_fs::directory::open_file(
            root_dir,
            "filler",
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE,
        )
        .await
        .expect("create filler failed");
        for chunk_size in [fio::MAX_BUF as usize, 4096] {
            let chunk = vec![0xabu8; chunk_size];
            loop {
                match filler.write(&chunk).await.expect("write FIDL failed") {
                    Ok(n) => assert_eq!(n, chunk.len() as u64),
                    Err(raw) => {
                        assert_eq!(
                            zx::Status::err_from_raw(raw),
                            zx::Status::NO_SPACE,
                            "unexpected write status",
                        );
                        break;
                    }
                }
            }
            filler
                .sync()
                .await
                .expect("sync FIDL failed")
                .map_err(zx::Status::err_from_raw)
                .expect("filler sync failed");
        }
        filler
            .close()
            .await
            .expect("close FIDL failed")
            .map_err(zx::Status::err_from_raw)
            .expect("close filler failed");
    }

    // Performs funded public-FIDL metadata updates so `metadata_reservation` funds pending store
    // layer growth and triggers background compactions.
    async fn pump_metadata_reservation(dir: &fio::DirectoryProxy, pairs: usize) {
        let xattr_name = [b'x'; 255];
        let xattr_val = vec![b'v'; 256];
        for _ in 0..pairs {
            dir.set_extended_attribute(
                &xattr_name,
                fio::ExtendedAttributeValue::Bytes(xattr_val.clone()),
                fio::SetExtendedAttributeMode::Set,
            )
            .await
            .expect("set_extended_attribute FIDL failed")
            .map_err(zx::Status::err_from_raw)
            .expect("set_extended_attribute failed");
            dir.remove_extended_attribute(&xattr_name)
                .await
                .expect("remove_extended_attribute FIDL failed")
                .map_err(zx::Status::err_from_raw)
                .expect("remove_extended_attribute failed");
        }
    }

    async fn check_filesystem(block_server: &DedicatedBlockServer) {
        let comp = TestComponent::launch();
        comp.startup
            .check(block_server.connect().await, CheckOptions::default())
            .await
            .expect("Check failed (FIDL)")
            .map_err(zx::Status::err_from_raw)
            .expect("fsck after full-disk cleanup failed");
        comp.stop().await;
    }

    // Reproduces metadata reservation exhaustion caused by `Volumes::create` only transferring
    // initial journal cost (~2.4 KiB) while leaving un-flushed child stores out of `layer_sizes`.
    // Once the disk is filled, unlinking existing empty files triggers compaction, flushing each
    // new store's initial 16 KiB layer from `metadata_reservation` until compaction fails with
    // `NoSpace`.
    #[fuchsia::test(threads = 10)]
    // TODO(https://fxbug.dev/590126907): Re-enable once metadata reservation handles creating many
    // child volumes on a full disk.
    #[ignore]
    async fn test_new_volumes_underfund_metadata_reservation() {
        const BLOCK_SIZE: u32 = 512;
        const BLOCK_COUNT: u64 = 32768; // 16 MiB
        const VOLUME_COUNT: usize = 200;
        const CLEANUP_FILES: usize = 1250;

        let block_server = DedicatedBlockServer::new(BLOCK_COUNT, BLOCK_SIZE);
        let mut comp = TestComponent::launch();
        comp.format_and_start(&block_server).await;

        let (vol0_dir, vol0_root) =
            create_volume_and_open_root(comp.volumes(), "vol_0", None).await;
        let cleanup_names = create_empty_files(&vol0_root, "cleanup", CLEANUP_FILES).await;

        let mut vol_dirs = Vec::with_capacity(VOLUME_COUNT);
        vol_dirs.push(vol0_dir);
        for i in 1..VOLUME_COUNT {
            let (dir, root) =
                create_volume_and_open_root(comp.volumes(), &format!("vol_{i}"), None).await;
            drop(root);
            vol_dirs.push(dir);
        }

        fill_disk_to_no_space(&vol0_root).await;

        let mut failure = None;
        for (i, name) in cleanup_names.iter().enumerate() {
            if let Err(e) = vol0_root
                .unlink(name, &fio::UnlinkOptions::default())
                .await
                .expect("unlink FIDL failed")
                .map_err(zx::Status::err_from_raw)
            {
                failure = Some(format!("unlink #{i} on full disk failed: {e}"));
                break;
            }
        }
        if failure.is_none() {
            if let Err(e) = vol0_root
                .sync()
                .await
                .expect("dir sync FIDL failed")
                .map_err(zx::Status::err_from_raw)
            {
                failure = Some(format!("dir sync on full disk failed: {e}"));
            }
        }

        drop(vol0_root);
        for dir in vol_dirs {
            shutdown_volume(dir).await;
        }
        comp.stop().await;
        if let Some(err) = failure {
            panic!("{err}");
        }

        check_filesystem(&block_server).await;
    }

    // Reproduces metadata reservation exhaustion even after all child stores have been flushed and
    // fully funded before filling the disk (`borrowed == 0` at Phase 2 remount). Unlinking all
    // files in each encrypted volume and locking it (`Admin::shutdown`) leaves borrowed tombstones
    // in the locked state; journal compaction then invokes `flush_locked`, allocating multi-block
    // `encrypted_mutations` on top of retained base layers until `root_store` flush hits `NoSpace`.
    #[fuchsia::test(threads = 10)]
    // TODO(https://fxbug.dev/590126907): Re-enable once metadata reservation handles flushing many
    // locked encrypted child volumes on a full disk.
    #[ignore]
    async fn test_flushed_encrypted_volumes_exhaust_metadata_reservation() {
        const BLOCK_SIZE: u32 = 512;
        const BLOCK_COUNT: u64 = 131072; // 64 MiB
        const VOLUME_COUNT: usize = 550;
        const VICTIM_FILES: usize = 16;
        const BATCH_SIZE: usize = 50;
        const XATTR_PAIRS_PER_BATCH: usize = 350;

        let block_server = DedicatedBlockServer::new(BLOCK_COUNT, BLOCK_SIZE);
        let crypt = TestCrypt::new().await;

        // Phase 1: Create `VOLUME_COUNT` encrypted volumes, populate victim files, and fund+flush
        // them in batches via xattr churn before cleanly restarting so `borrowed == 0`.
        {
            let mut comp = TestComponent::launch();
            comp.format_and_start(&block_server).await;
            let (vol0_dir, vol0_root) =
                create_volume_and_open_root(comp.volumes(), "vol_0", None).await;
            pump_metadata_reservation(&vol0_root, XATTR_PAIRS_PER_BATCH).await;

            for batch_start in (1..=VOLUME_COUNT).step_by(BATCH_SIZE) {
                let batch_end = std::cmp::min(batch_start + BATCH_SIZE - 1, VOLUME_COUNT);
                for i in batch_start..=batch_end {
                    let (dir, root) = create_volume_and_open_root(
                        comp.volumes(),
                        &format!("vol_{i}"),
                        Some(crypt.connect()),
                    )
                    .await;
                    let _ = create_empty_files(&root, "v", VICTIM_FILES).await;
                    drop(root);
                    shutdown_volume(dir).await;
                }
                pump_metadata_reservation(&vol0_root, XATTR_PAIRS_PER_BATCH).await;
            }

            drop(vol0_root);
            shutdown_volume(vol0_dir).await;
            comp.stop().await;
        }

        // Phase 2: Remount, fill the disk to `ZX_ERR_NO_SPACE`, then unlink victim files and lock
        // each encrypted volume to trigger `flush_locked` during compaction.
        let mut comp = TestComponent::launch();
        comp.start(&block_server).await;

        let (volumes_dir, volumes_server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        comp.export_dir
            .open("volumes", fio::PERM_READABLE, &Default::default(), volumes_server.into_channel())
            .expect("open volumes dir failed");

        let (vol0_dir, vol0_root) = mount_volume_and_open_root(&volumes_dir, "vol_0", None).await;
        let mut volumes = Vec::with_capacity(VOLUME_COUNT);
        for i in 1..=VOLUME_COUNT {
            volumes.push(
                mount_volume_and_open_root(
                    &volumes_dir,
                    &format!("vol_{i}"),
                    Some(crypt.connect()),
                )
                .await,
            );
        }

        fill_disk_to_no_space(&vol0_root).await;

        let victim_names: Vec<String> =
            (0..VICTIM_FILES).map(|i| format!("v_{i:04}_{:0<230}", 0)).collect();
        let mut failure = None;
        for (idx, (dir, root)) in volumes.into_iter().enumerate() {
            if failure.is_none() {
                for (j, name) in victim_names.iter().enumerate() {
                    if let Err(e) = root
                        .unlink(name, &fio::UnlinkOptions::default())
                        .await
                        .expect("unlink FIDL failed")
                        .map_err(zx::Status::err_from_raw)
                    {
                        failure = Some(format!(
                            "vol_{} unlink victim #{j} on full disk failed: {e}",
                            idx + 1,
                        ));
                        break;
                    }
                }
            }
            drop(root);
            shutdown_volume(dir).await;
        }
        if failure.is_none() {
            if let Err(e) = vol0_root
                .sync()
                .await
                .expect("dir sync FIDL failed")
                .map_err(zx::Status::err_from_raw)
            {
                failure = Some(format!("vol_0 sync on full disk failed: {e}"));
            }
        }

        drop((vol0_root, volumes_dir));
        shutdown_volume(vol0_dir).await;
        comp.stop().await;
        if let Some(err) = failure {
            panic!("{err}");
        }

        check_filesystem(&block_server).await;
    }
}
