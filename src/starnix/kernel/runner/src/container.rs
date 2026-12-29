// Copyright 2028 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{
    Features, MountAction, expose_root, parse_features, parse_numbered_handles,
    run_container_features, serve_component_runner, serve_container_controller,
    serve_container_info, serve_graphical_presenter, serve_lutex_controller,
};
use anyhow::{Context, Error, anyhow, bail};
use bootreason::{get_bootloader_file_bootreason, get_or_init_android_bootreason};
use bstr::{BString, ByteSlice};
use devicetree::RawDevicetree;
use fidl::endpoints::{RequestStream, ServerEnd};
use fidl_fuchsia_boot as fboot;
use fidl_fuchsia_component as fcomponent;
use fidl_fuchsia_component_runner as frunner;
use fidl_fuchsia_component_runner::{TaskProviderRequest, TaskProviderRequestStream};
use fidl_fuchsia_element as felement;
use fidl_fuchsia_feedback::CrashReporterMarker;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_mem as fmem;
use fidl_fuchsia_memory_attribution as fattribution;
use fidl_fuchsia_starnix_binder as fbinder;
use fidl_fuchsia_starnix_container as fstarcontainer;
use fidl_fuchsia_sysinfo as fsysinfo;
use fidl_fuchsia_time_external::AdjustMarker;
use fuchsia_async as fasync;
use fuchsia_async::DurationExt;
use fuchsia_component::client::{connect_to_protocol, connect_to_protocol_sync};
use fuchsia_component::server::ServiceFs;
use fuchsia_inspect as inspect;
use fuchsia_runtime as fruntime;
use futures::channel::oneshot;
use futures::{FutureExt, StreamExt};
use role_overrides::{RoleOverrides, StringFilter};
use serde::Deserialize;
use serde::de::Error as _;
use starnix_container_structured_config::Config as ContainerStructuredConfig;
use starnix_core::execution::{
    create_init_process, create_system_task, execute_task_with_prerun_result,
};
use starnix_core::fs::fuchsia::new_remotefs_in_root;
use starnix_core::fs::tmpfs::TmpFs;
use starnix_core::security;
use starnix_core::task::container_namespace::ContainerNamespace;
use starnix_core::task::{
    ArgNameAndValue, CurrentTask, ExitStatus, Kernel, OomWatermarksMb, SCHED_CAPACITY_SCALE,
    SchedulerManager, parse_cmdline,
};
use starnix_core::vfs::{FileSystemOptions, LookupContext, Namespace, WhatToMount};
use starnix_logging::{
    CATEGORY_STARNIX, NAME_CREATE_CONTAINER, log_debug, log_error, log_info, log_warn,
};
use starnix_modules::{
    LayeredFsBuilder, ModuleRegistry, OverlayStack, RemoteBlockDeviceRegistry, init_common_devices,
    register_common_file_systems, register_common_netlink_protocols,
    register_common_socket_domains, register_common_syscalls, remote_block_device_init,
};

use starnix_task_command::TaskCommand;
use starnix_uapi::errors::{ENOENT, Errno, SourceContext};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::{errno, tid_t};
use std::collections::HashSet;
use std::ffi::CString;

use std::sync::Arc;
use zx::Task as _;

use std::sync::Weak;

use crate::{MemoryAttributionManager, serve_memory_attribution_provider_container};
use attribution_server::{AttributionServer, AttributionServerHandle};

/// Manages the memory attribution protocol for a Starnix container.
struct ContainerMemoryAttributionManager {
    /// Holds state for the hanging-get attribution protocol.
    memory_attribution_server: AttributionServerHandle,
}

impl ContainerMemoryAttributionManager {
    /// Creates a new [ContainerMemoryAttributionManager] from a Starnix kernel and the moniker
    /// token of the container component.
    pub fn new(kernel: Weak<Kernel>, component_instance: zx::Event) -> Self {
        let process_attribution = MemoryAttributionManager::new(kernel.clone());
        let memory_attribution_server = AttributionServer::new(Box::new(move || {
            if kernel.upgrade().is_none() {
                return vec![];
            }
            attribution_info_for_kernel(&process_attribution, &component_instance)
        }));

        ContainerMemoryAttributionManager { memory_attribution_server }
    }

    /// Creates a new observer for the attribution information from this container.
    pub fn new_observer(
        &self,
        control_handle: fattribution::ProviderControlHandle,
    ) -> attribution_server::Observer {
        self.memory_attribution_server.new_observer(control_handle)
    }
}

/// Generates the attribution information for the Starnix kernel ELF component. The attribution
/// information for the container is handled by the container component, not the kernel
/// component itself, even if both are hosted within the same kernel process.
fn attribution_info_for_kernel(
    memory_attribution_manager: &MemoryAttributionManager,
    component_instance: &zx::Event,
) -> Vec<fattribution::AttributionUpdate> {
    // Start the server to handle the memory attribution requests for the container, and provide
    // a handle to get detailed attribution. We start a new task as each incoming connection is
    // independent.
    let (client_end, server_end) =
        fidl::endpoints::create_request_stream::<fattribution::ProviderMarker>();
    fuchsia_async::Task::spawn(serve_memory_attribution_provider_container(
        server_end,
        memory_attribution_manager,
    ))
    .detach();

    let starnix_kernel_id = Some(1);
    let starnix_kernel_principal = fattribution::NewPrincipal {
        identifier: starnix_kernel_id,
        description: Some(fattribution::Description::Part("starnix_kernel".to_string())),
        principal_type: Some(fattribution::PrincipalType::Part),
        // This part is created for accounting. It holds the resource used for starnix
        // kernel operation. It neither has sub-principals, nor publishes attribution,
        // hence it does not need to be tied to a provider server end.
        detailed_attribution: None,
        ..Default::default()
    };

    let starnix_kernel_attribution = fattribution::UpdatedPrincipal {
        identifier: starnix_kernel_id, // Recipient.
        resources: Some(fattribution::Resources::Data(fattribution::Data {
            resources: vec![fattribution::Resource::ProcessMapped(fattribution::ProcessMapped {
                process: fuchsia_runtime::process_self().koid().unwrap().raw_koid(),
                base: 0, // Attribute all the range.
                len: u64::MAX,
                hint_skip_handle_table: false,
            })],
        })),
        ..Default::default()
    };

    let container_id = Some(2);
    let new_principal = fattribution::NewPrincipal {
        identifier: container_id,
        description: Some(fattribution::Description::Component(
            component_instance.duplicate_handle(zx::Rights::SAME_RIGHTS).unwrap(),
        )),
        principal_type: Some(fattribution::PrincipalType::Runnable),
        detailed_attribution: Some(client_end),
        ..Default::default()
    };
    let attribution = fattribution::UpdatedPrincipal {
        identifier: container_id,
        resources: Some(fattribution::Resources::Data(fattribution::Data {
            resources: vec![fattribution::Resource::KernelObject(
                fuchsia_runtime::job_default().koid().unwrap().raw_koid(),
            )],
        })),
        ..Default::default()
    };

    vec![
        fattribution::AttributionUpdate::Add(new_principal),
        fattribution::AttributionUpdate::Add(starnix_kernel_principal),
        fattribution::AttributionUpdate::Update(attribution),
        fattribution::AttributionUpdate::Update(starnix_kernel_attribution),
    ]
}

#[derive(Debug)]
pub struct ContainerStartInfo {
    /// Configuration specified by the component's `program` block.
    pub program: ContainerProgram,

    pub config: ContainerStructuredConfig,

    /// The outgoing directory of the container, used to serve protocols on behalf of the container.
    /// For example, the starnix_kernel serves a component runner in the containers' outgoing
    /// directory.
    outgoing_dir: Option<zx::Channel>,

    /// Mapping of top-level namespace entries to an associated channel.
    /// For example, "/svc" to the respective channel.
    pub container_namespace: ContainerNamespace,

    /// The runtime directory of the container, used to provide CF introspection.
    runtime_dir: Option<ServerEnd<fio::DirectoryMarker>>,

    /// An eventpair that debuggers can use to defer the launch of the container.
    break_on_start: Option<zx::EventPair>,

    /// Component moniker token for the container component. This token is used in various protocols
    /// to uniquely identify a component.
    component_instance: Option<zx::Event>,
}

const MISSING_CONFIG_VMO_CONTEXT: &str = concat!(
    "Retrieving container config VMO. ",
    "If this fails, make sure your container CML includes ",
    "//src/starnix/containers/container.shard.cml.",
);

impl ContainerStartInfo {
    fn new(mut start_info: frunner::ComponentStartInfo) -> Result<Self, Error> {
        let program = start_info.program.as_ref().context("retrieving program block")?;
        let program: ContainerProgram =
            runner::serde::deserialize_program(&program).context("parsing program block")?;

        let encoded_config =
            start_info.encoded_config.as_ref().context(MISSING_CONFIG_VMO_CONTEXT)?;
        let config = match encoded_config {
            fmem::Data::Bytes(b) => ContainerStructuredConfig::from_bytes(b),
            fmem::Data::Buffer(b) => ContainerStructuredConfig::from_vmo(&b.vmo),
            other => anyhow::bail!("unknown Data variant {other:?}"),
        }
        .context("parsing container structured config")?;

        let ns = start_info.ns.take().context("retrieving container namespace")?;
        let container_namespace = ContainerNamespace::from(ns);

        let outgoing_dir = start_info.outgoing_dir.take().map(|dir| dir.into_channel());
        let component_instance = start_info.component_instance;

        Ok(Self {
            program,
            config,
            outgoing_dir,
            container_namespace,
            component_instance,
            break_on_start: start_info.break_on_start,
            runtime_dir: start_info.runtime_dir,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_for_test(
        features: Vec<String>,
        modules: Vec<String>,
        config: ContainerStructuredConfig,
    ) -> Self {
        Self {
            program: ContainerProgram { features, modules, ..Default::default() },
            config,
            outgoing_dir: None,
            container_namespace: ContainerNamespace::new(),
            runtime_dir: None,
            break_on_start: None,
            component_instance: None,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerProgram {
    /// The name of this container.
    name: String,

    /// The command line for the initial process for this container.
    init: Vec<String>,

    /// The command line for the kernel.
    #[serde(default)]
    kernel_cmdline: String,

    /// The specifications for the file system mounts for this container.
    #[serde(default)]
    pub mounts: Vec<String>,

    /// The features enabled for this container.
    #[serde(default)]
    pub features: Vec<String>,

    /// The modules enabled for this container.
    #[serde(default)]
    pub modules: Vec<String>,

    /// The resource limits to apply to this container.
    #[serde(default)]
    rlimits: Vec<String>,

    /// The path that the container will wait until exists before considering itself to have started.
    #[serde(default)]
    startup_file_path: String,

    /// The default seclabel that is applied to components that are instantiated in this container.
    ///
    /// Components can override this by setting the `seclabel` field in their program block.
    #[serde(default)]
    pub default_seclabel: Option<String>,

    /// The default uid that is applied to components that are instantiated in this container.
    ///
    /// Components can override this by setting the `uid` field in their program block.
    #[serde(default = "default_uid")]
    pub default_uid: runner::serde::StoreAsString<u32>,

    /// The default mount options to use when mounting directories from a component's namespace.
    ///
    /// Each string is expected to follow the format: "<namespace_path>:<mount_options>".
    pub default_ns_mount_options: Option<Vec<String>>,

    /// Specifies role names to use for "realtime" tasks based on their process & thread names.
    ///
    /// Zircon's scheduler doesn't support configuring tasks to always preempt non-"realtime"
    /// tasks without specifying a constant bandwidth profile. These profiles specify the period and
    /// expected runtime of a "realtime" task, bounding the amount of work it is allowed to perform
    /// at an elevated "realtime" priority.
    ///
    /// Because constant bandwidth profiles require workload-specific tuning, we can't uniformly
    /// apply a single profile for all "realtime" tasks. Instead, this container configuration
    /// allows us to specify different constant bandwidth profiles for different workloads.
    #[serde(default)]
    task_role_overrides: Vec<TaskSchedulerMapping>,

    /// Paths of executables whose processes are stopped only after all other processes except init
    /// have exited when the container shuts down, e.g. one that writes crash dumps for processes
    /// that crash during shutdown.
    #[serde(default)]
    pub stop_last_on_shutdown: Vec<String>,
}

fn parse_filter(
    many_name: &str,
    prefix_name: &str,
    many: Option<&[String]>,
    prefix: Option<&str>,
) -> Result<Option<StringFilter>, Error> {
    match (many, prefix) {
        (None, None) => Ok(None),
        (Some(list), None) => Ok(Some(StringFilter::any_of(list.iter().cloned()))),
        (None, Some(p)) => Ok(Some(StringFilter::Prefix(p.to_owned()))),
        (Some(_), Some(_)) => {
            bail!("at most one of `{many_name}` or `{prefix_name}` may be specified per rule")
        }
    }
}

impl ContainerProgram {
    /// Compiles `task_role_overrides` from this container's `program` block into [`RoleOverrides`].
    pub fn build_role_overrides(&self) -> Result<RoleOverrides, Error> {
        let mut task_mappings = RoleOverrides::new();
        for m in &self.task_role_overrides {
            let parse = |many_name, prefix_name, many, prefix| {
                parse_filter(many_name, prefix_name, many, prefix)
                    .with_context(|| format!("in role `{}`", m.role))
            };
            task_mappings
                .add(&m.role)
                .with_process(parse(
                    "processes",
                    "process_prefix",
                    m.processes.as_deref(),
                    m.process_prefix.as_deref(),
                )?)
                .with_thread(parse(
                    "threads",
                    "thread_prefix",
                    m.threads.as_deref(),
                    m.thread_prefix.as_deref(),
                )?)
                .with_cgroup(parse(
                    "cgroups",
                    "cgroup_prefix",
                    m.cgroups.as_deref(),
                    m.cgroup_prefix.as_deref(),
                )?)
                .with_system_mode(parse(
                    "system_modes",
                    "system_mode_prefix",
                    m.system_modes.as_deref(),
                    m.system_mode_prefix.as_deref(),
                )?)
                .with_is_leader(m.is_leader.as_ref().map(|v| **v))
                .with_min_nice(m.min_nice.as_ref().map(|v| **v))
                .with_max_nice(m.max_nice.as_ref().map(|v| **v))
                .with_uclamp_min(m.uclamp_min.map(|UclampRange(min, max)| (min, max)));
        }
        task_mappings.build().context("adding custom task role")
    }
}

/// Inclusive `[min, max]` range (`0..=1024`) for matching a task's `uclamp.min` (`sched_util_min`).
///
/// Supports `"min..=max"`, `"min-max"`, `"min"` (interpreted as `min..=1024`), or `["min", "max"]`
/// in `.cml` `fdata::Dictionary`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UclampRange(u32, u32);

impl UclampRange {
    fn parse_str(s: &str) -> Result<Self, std::num::ParseIntError> {
        let s = s.trim();
        if let Some((min_s, max_s)) = s.split_once("..=").or_else(|| s.split_once('-')) {
            let min = min_s.trim().parse::<u32>()?;
            let max = max_s.trim().parse::<u32>()?;
            Ok(Self(min, max))
        } else {
            let min = s.parse::<u32>()?;
            Ok(Self(min, SCHED_CAPACITY_SCALE))
        }
    }
}

impl<'de> Deserialize<'de> for UclampRange {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct UclampRangeVisitor;

        impl<'de> serde::de::Visitor<'de> for UclampRangeVisitor {
            type Value = UclampRange;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(
                    "a uclamp range string (\"min..=max\", \"min-max\", or \"min\") or a 2-element [\"min\", \"max\"] sequence",
                )
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                UclampRange::parse_str(v).map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let min = seq
                    .next_element::<String>()?
                    .ok_or_else(|| A::Error::invalid_length(0, &self))?
                    .trim()
                    .parse::<u32>()
                    .map_err(A::Error::custom)?;
                let max = seq
                    .next_element::<String>()?
                    .ok_or_else(|| A::Error::invalid_length(1, &self))?
                    .trim()
                    .parse::<u32>()
                    .map_err(A::Error::custom)?;
                if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    return Err(A::Error::invalid_length(3, &self));
                }
                Ok(UclampRange(min, max))
            }
        }

        deserializer.deserialize_any(UclampRangeVisitor)
    }
}

/// Specifies a role override for a class of tasks whose process, thread, cgroup, or scheduler
/// state attributes match provided filters.
///
/// Rules are sorted at container startup by [`role_overrides::RoleOverridesBuilder::build`] into a
/// 4-layer `(process, thread)` identity waterfall:
/// 1. both process and thread filters specified (`ProcessAndThread`)
/// 2. thread filter only (`Thread`)
/// 3. process filter only (`Process`)
/// 4. neither process nor thread filter specified (`Unidentified`)
///
/// Within each identity layer, rules with a cgroup filter precede rules without one, and rules
/// with state modifiers (`is_leader`, `min_nice`, `max_nice`, `uclamp_min`, `system_mode*`)
/// precede unqualified baseline rules, using `.cml` declaration order only as a tie-breaker within
/// the same bucket. Each string dimension accepts at most one of:
/// - `<plural>` (`processes`, `threads`, `cgroups`, `system_modes`) for a non-empty list of exact
///   string options, or
/// - `<field>_prefix` (`process_prefix`, `thread_prefix`, `cgroup_prefix`, `system_mode_prefix`)
///   for a non-empty string prefix match (`starts_with`).
/// To leave process or thread unconstrained so a rule is placed in a lower identity layer,
/// omit both filters for that dimension.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskSchedulerMapping {
    /// The role name to use for tasks matching the provided filters.
    role: String,
    /// Optional non-empty list of exact process commands matched by disjunction.
    processes: Option<Vec<String>>,
    /// Optional non-empty prefix matched against the process' command.
    process_prefix: Option<String>,
    /// Optional non-empty list of exact thread commands matched by disjunction.
    threads: Option<Vec<String>>,
    /// Optional non-empty prefix matched against the thread's command.
    thread_prefix: Option<String>,
    /// Optional non-empty list of exact cgroup paths matched by disjunction.
    cgroups: Option<Vec<String>>,
    /// Optional non-empty prefix matched against the task's cgroup path.
    cgroup_prefix: Option<String>,
    /// An optional filter matching whether the task is the thread-group leader (`tid == pid`).
    is_leader: Option<runner::serde::StoreAsString<bool>>,
    /// An optional minimum Linux nice value (`-20..=19`, inclusive).
    min_nice: Option<runner::serde::StoreAsString<i8>>,
    /// An optional maximum Linux nice value (`-20..=19`, inclusive).
    max_nice: Option<runner::serde::StoreAsString<i8>>,
    /// An optional inclusive `[min, max]` range (`0..=1024`) matched against the task's
    /// `uclamp.min` (`sched_util_min`).
    uclamp_min: Option<UclampRange>,
    /// Optional non-empty list of exact active system power modes matched by disjunction.
    system_modes: Option<Vec<String>>,
    /// Optional non-empty prefix matched against the active system power mode.
    system_mode_prefix: Option<String>,
}

impl TaskSchedulerMapping {
    fn has_system_mode(&self) -> bool {
        self.system_modes.is_some() || self.system_mode_prefix.is_some()
    }
}

fn default_uid() -> runner::serde::StoreAsString<u32> {
    runner::serde::StoreAsString(42)
}

// Creates a CString from a String. Calling this with an invalid CString will panic.
fn to_cstr(str: &str) -> CString {
    CString::new(str.to_string()).unwrap()
}

#[must_use = "The container must run serve on this config"]
pub struct ContainerServiceConfig {
    start_info: ContainerStartInfo,
    request_stream: frunner::ComponentControllerRequestStream,
    receiver: oneshot::Receiver<Result<ExitStatus, Error>>,
}

pub struct Container {
    /// The `Kernel` object that is associated with the container.
    pub kernel: Arc<Kernel>,

    memory_attribution_manager: ContainerMemoryAttributionManager,

    /// Inspect node holding information about the state of the container.
    _node: inspect::Node,

    /// Until negative trait bound are implemented, using `*mut u8` to prevent transferring
    /// Container across threads.
    _thread_bound: std::marker::PhantomData<*mut u8>,
}

impl Container {
    pub fn system_task(&self) -> &CurrentTask {
        self.kernel.kthreads.system_task()
    }

    async fn serve_outgoing_directory(
        &self,
        outgoing_dir: Option<zx::Channel>,
    ) -> Result<(), Error> {
        if let Some(outgoing_dir) = outgoing_dir {
            // Add `ComponentRunner` to the exposed services of the container, and then serve the
            // outgoing directory.
            let mut fs = ServiceFs::new_local();
            fs.dir("svc")
                .add_fidl_service(ExposedServices::ComponentRunner)
                .add_fidl_service(ExposedServices::ContainerController)
                .add_fidl_service(ExposedServices::GraphicalPresenter)
                .add_fidl_service(ExposedServices::LutexController)
                .add_fidl_service(ExposedServices::ContainerInfo);

            // Expose the root of the container's filesystem.
            let (fs_root, fs_root_server_end) = fidl::endpoints::create_proxy();
            fs.add_remote("fs_root", fs_root);
            expose_root(self.system_task(), fs_root_server_end)?;

            fs.serve_connection(outgoing_dir.into()).map_err(|_| errno!(EINVAL))?;

            fs.for_each_concurrent(None, |request_stream| async {
                match request_stream {
                    ExposedServices::ComponentRunner(request_stream) => {
                        match serve_component_runner(request_stream, self.system_task()).await {
                            Ok(_) => {}
                            Err(e) => {
                                log_error!("Error serving component runner: {:?}", e);
                            }
                        }
                    }
                    ExposedServices::ContainerController(request_stream) => {
                        serve_container_controller(request_stream, self.system_task())
                            .await
                            .expect("failed to start container.")
                    }
                    ExposedServices::GraphicalPresenter(request_stream) => {
                        serve_graphical_presenter(request_stream, &self.kernel)
                            .await
                            .expect("failed to start GraphicalPresenter.")
                    }
                    ExposedServices::LutexController(request_stream) => {
                        serve_lutex_controller(request_stream, self.system_task())
                            .await
                            .expect("failed to start LutexController.")
                    }
                    ExposedServices::ContainerInfo(request_stream) => {
                        serve_container_info(request_stream)
                            .await
                            .expect("failed to start ContainerInfo.")
                    }
                }
            })
            .await
        }
        Ok(())
    }

    pub async fn serve(&self, service_config: ContainerServiceConfig) -> Result<(), Error> {
        let (r, _) = futures::join!(
            self.serve_outgoing_directory(service_config.start_info.outgoing_dir),
            server_component_controller(
                self.kernel.clone(),
                service_config.request_stream,
                service_config.receiver
            )
        );
        r
    }

    pub fn new_memory_attribution_observer(
        &self,
        control_handle: fattribution::ProviderControlHandle,
    ) -> attribution_server::Observer {
        self.memory_attribution_manager.new_observer(control_handle)
    }
}

/// The services that are exposed in the container component's outgoing directory.
enum ExposedServices {
    ComponentRunner(frunner::ComponentRunnerRequestStream),
    ContainerController(fstarcontainer::ControllerRequestStream),
    GraphicalPresenter(felement::GraphicalPresenterRequestStream),
    LutexController(fbinder::LutexControllerRequestStream),
    ContainerInfo(fstarcontainer::InfoRequestStream),
}

type TaskResult = Result<ExitStatus, Error>;

async fn server_component_controller(
    kernel: Arc<Kernel>,
    request_stream: frunner::ComponentControllerRequestStream,
    task_complete: oneshot::Receiver<TaskResult>,
) {
    *kernel.container_control_handle.lock() = Some(request_stream.control_handle());

    enum Event<T, U> {
        Controller(T),
        Completion(U),
    }

    let mut stream = futures::stream::select(
        request_stream.map(Event::Controller),
        task_complete.into_stream().map(Event::Completion),
    );

    while let Some(event) = stream.next().await {
        match event {
            Event::Controller(Ok(frunner::ComponentControllerRequest::Stop { .. })) => {
                log_info!("Stopping the container.");
            }
            Event::Controller(Ok(frunner::ComponentControllerRequest::Kill { control_handle })) => {
                log_info!("Killing the container's job.");
                control_handle.shutdown_with_epitaph(zx::Status::err_from_raw(
                    fcomponent::Error::InstanceDied.into_primitive() as i32,
                ));
                fruntime::job_default().kill().expect("Failed to kill job");
            }
            Event::Controller(Ok(frunner::ComponentControllerRequest::_UnknownMethod {
                ordinal,
                method_type,
                ..
            })) => {
                log_error!(ordinal, method_type:?; "Unknown component controller request received.");
            }
            Event::Controller(Err(e)) => {
                log_warn!(e:?; "Container component controller channel encountered an error.");
            }
            Event::Completion(result) => {
                log_info!(result:?; "init process exited.");
            }
        }

        // We treat any event in the stream as an invitation to shut down.
        if !kernel.is_shutting_down() {
            kernel.shut_down();
        }
    }

    log_debug!("done listening for container-terminating events");

    // In case the stream ended without an event, shut down the kernel here.
    if !kernel.is_shutting_down() {
        kernel.shut_down();
    }
}

pub async fn create_component_from_start_request(
    start_info: frunner::ComponentStartInfo,
    controller: ServerEnd<frunner::ComponentControllerMarker>,
    kernel_extra_features: Vec<String>,
    oom_watermarks_mb: OomWatermarksMb,
    module_registry: Arc<ModuleRegistry>,
) -> Result<(Container, ContainerServiceConfig), Error> {
    let request_stream = controller.into_stream();
    let mut start_info = ContainerStartInfo::new(start_info)?;
    let (sender, receiver) = oneshot::channel::<TaskResult>();
    let container = create_container(
        &mut start_info,
        &kernel_extra_features,
        oom_watermarks_mb,
        module_registry,
        sender,
    )
    .await
    .with_source_context(|| format!("creating container \"{}\"", start_info.program.name))?;
    let service_config = ContainerServiceConfig { start_info, request_stream, receiver };
    Ok((container, service_config))
}

async fn fetch_boot_devicetree_vmo(items: &fboot::ItemsProxy) -> Result<(zx::Vmo, usize), Error> {
    let items_response = items
        .get2(zbi::Type::DEVICETREE.into(), None)
        .await
        .context("FIDL: Failed to get devicetree item")?
        .map_err(|e| anyhow!("Failed to get devicetree item {:?}", e))?;

    let Some(item) = items_response.into_iter().last() else {
        return Err(anyhow!("Failed to get items"));
    };

    Ok((item.payload, item.length as usize))
}

async fn get_serial_number() -> Result<String, Error> {
    let sysinfo = connect_to_protocol::<fsysinfo::SysInfoMarker>()
        .context("Failed to connect to fuchsia.sysinfo.SysInfo")?;
    sysinfo
        .get_serial_number()
        .await
        .context("FIDL: Failed to get serial number")?
        .map_err(|status| anyhow!("Failed to get serial number: {:?}", status))
}

const ANDROID_HARDWARE_BOOTLOADER_FILE: &str = "androidboot.hardware";
const ANDROID_HARDWARE_DDR_BOOTLOADER_FILE: &str = "androidboot.hardware.ddr";
const ANDROID_HW_SOC_REV_BOOTLOADER_FILE: &str = "androidboot.hw.soc.rev";
const ANDROID_BOOTTIME_BOOTLOADER_FILE: &str = "androidboot.boottime";

/// Name of the bootloader file listing the bootloader devicetree's `/chosen/plat` properties.
///
/// The boot shim forwards that node, which carries the device's CDT identity, because the
/// bootloader devicetree itself does not reach Fuchsia. The file holds the property names, each
/// terminated by a NUL byte; the value of property `<name>` is in the bootloader file
/// `devicetree/chosen/plat/<name>`.
const CHOSEN_PLAT_BOOTLOADER_FILE: &str = "devicetree/chosen/plat";

async fn read_bootloader_file(
    items: &fboot::ItemsProxy,
    name: &str,
) -> Result<Option<Vec<u8>>, Error> {
    let Some(vmo) =
        items.get_bootloader_file(name).await.context("FIDL: Failed to get bootloader file")?
    else {
        return Ok(None);
    };

    // `fuchsia.boot.Items` sets ZX_PROP_VMO_CONTENT_SIZE to the file's content size.
    let size = vmo.get_content_size().context("Failed to get bootloader file content size")?;
    Ok(Some(vmo.read_to_vec(0, size).context("Failed to read bootloader file vmo")?))
}

async fn get_bootloader_file_non_empty_utf8(
    items: &fboot::ItemsProxy,
    name: &str,
) -> Result<Option<String>, Error> {
    let Some(bytes) = read_bootloader_file(items, name).await? else {
        return Ok(None);
    };
    if bytes.is_empty() {
        return Ok(None);
    }

    Ok(Some(String::from_utf8(bytes).context("Bootloader file is not valid UTF-8")?))
}

fn cmdline_has_arg(kernel_cmdline: &BString, key: &str) -> bool {
    let cmdline = kernel_cmdline.to_str_lossy();
    parse_cmdline(&cmdline).any(|item| ArgNameAndValue::from(item).name == key)
}

/// Replaces an existing `key` / `key=<old>` argument in `kernel_cmdline` with `key=value`, or
/// appends `key=value` if absent. Returns the effective (last) previous value if one or more
/// existing `key` entries were replaced.
fn set_kernel_cmdline_arg(kernel_cmdline: &mut BString, key: &str, value: &str) -> Option<String> {
    let replacement = format!("{key}={value}");
    let (updated, previous) = {
        let cmdline = kernel_cmdline.to_str_lossy();
        let mut parts: Vec<&str> = Vec::new();
        let mut previous: Option<&str> = None;
        let mut replaced = false;

        for item in parse_cmdline(&cmdline) {
            let arg = ArgNameAndValue::from(item);
            if arg.name == key {
                previous = arg.value;
                if !replaced {
                    parts.push(&replacement);
                    replaced = true;
                }
            } else {
                parts.push(item);
            }
        }

        if !replaced {
            parts.push(&replacement);
        }

        (parts.join(" "), previous.map(str::to_string))
    };

    *kernel_cmdline = BString::from(updated);
    previous
}

/// Android init looks up `fstab.${ro.boot.fstab_suffix}` if set, falling back to
/// `fstab.${ro.hardware}`. Preserve the replaced container default in `androidboot.fstab_suffix`
/// when unset so fstab lookup stays intact.
fn preserve_replaced_hardware_fstab_suffix(
    kernel_cmdline: &mut BString,
    previous: Option<String>,
    new_hardware: &str,
) {
    if let Some(prev) = previous
        && !prev.is_empty()
        && prev != new_hardware
        && !cmdline_has_arg(kernel_cmdline, "androidboot.fstab_suffix")
    {
        kernel_cmdline.extend(b" androidboot.fstab_suffix=");
        kernel_cmdline.extend(prev.bytes());
    }
}

struct AndroidbootCmdlineResult {
    devicetree_bootreason: Option<String>,
    has_serialno: bool,
}

async fn apply_androidboot_cmdline_args(
    kernel_cmdline: &mut BString,
    bootargs: Option<&str>,
    boot_items: Option<&fboot::ItemsProxy>,
    android_bootreason: bool,
) -> AndroidbootCmdlineResult {
    let mut devicetree_bootreason = None;
    let mut bootargs_has_serialno = false;
    let mut bootargs_has_verifiedbootstate = false;
    let mut bootargs_hardware: Option<&str> = None;
    let mut replaced_hardware: Option<String> = None;
    let mut bootargs_has_hardware_ddr = false;
    let mut bootargs_has_hw_soc_rev = false;
    let mut bootargs_has_boottime = false;

    if let Some(args) = bootargs {
        for item in parse_cmdline(args) {
            let arg = ArgNameAndValue::from(item);
            if arg.name == "androidboot.force_normal_boot" {
                // TODO(https://fxbug.dev/424152964): Support force_normal_boot.
                continue;
            }
            match arg.name {
                "androidboot.serialno" => bootargs_has_serialno = true,
                "androidboot.verifiedbootstate" => bootargs_has_verifiedbootstate = true,
                ANDROID_HARDWARE_BOOTLOADER_FILE => {
                    if let Some(v) = arg.value.filter(|v| !v.is_empty()) {
                        let previous = set_kernel_cmdline_arg(
                            kernel_cmdline,
                            ANDROID_HARDWARE_BOOTLOADER_FILE,
                            v,
                        );
                        if bootargs_hardware.is_none() {
                            replaced_hardware = previous;
                        }
                        bootargs_hardware = Some(v);
                    }
                    continue;
                }
                ANDROID_HARDWARE_DDR_BOOTLOADER_FILE => {
                    if let Some(v) = arg.value.filter(|v| !v.is_empty()) {
                        bootargs_has_hardware_ddr = true;
                        set_kernel_cmdline_arg(
                            kernel_cmdline,
                            ANDROID_HARDWARE_DDR_BOOTLOADER_FILE,
                            v,
                        );
                    }
                    continue;
                }
                ANDROID_HW_SOC_REV_BOOTLOADER_FILE => {
                    if let Some(v) = arg.value.filter(|v| !v.is_empty()) {
                        bootargs_has_hw_soc_rev = true;
                        set_kernel_cmdline_arg(
                            kernel_cmdline,
                            ANDROID_HW_SOC_REV_BOOTLOADER_FILE,
                            v,
                        );
                    }
                    continue;
                }
                ANDROID_BOOTTIME_BOOTLOADER_FILE => {
                    if let Some(v) = arg.value.filter(|v| !v.is_empty()) {
                        bootargs_has_boottime = true;
                        set_kernel_cmdline_arg(kernel_cmdline, ANDROID_BOOTTIME_BOOTLOADER_FILE, v);
                    }
                    continue;
                }
                "androidboot.bootreason" if android_bootreason => {
                    // androidboot.bootreason is sourced from the Fuchsia reboot reason.
                    // It is still useful to log it from userspace to learn what the
                    // possible values are.
                    log_info!("Original devicetree bootarg {:?}", item);
                    if let Some(v) = arg.value {
                        devicetree_bootreason = Some(v.to_string());
                    }
                    continue;
                }
                _ => {}
            }
            kernel_cmdline.extend(b" ");
            kernel_cmdline.extend(item.bytes());
        }
    }

    if !bootargs_has_verifiedbootstate {
        kernel_cmdline.extend(b" androidboot.verifiedbootstate=orange");
    }
    if let Some(new_hardware) = bootargs_hardware {
        preserve_replaced_hardware_fstab_suffix(kernel_cmdline, replaced_hardware, new_hardware);
    }

    if let Some(items) = boot_items {
        for (key, already_set) in [
            (ANDROID_HARDWARE_BOOTLOADER_FILE, bootargs_hardware.is_some()),
            (ANDROID_HARDWARE_DDR_BOOTLOADER_FILE, bootargs_has_hardware_ddr),
            (ANDROID_HW_SOC_REV_BOOTLOADER_FILE, bootargs_has_hw_soc_rev),
            (ANDROID_BOOTTIME_BOOTLOADER_FILE, bootargs_has_boottime),
        ] {
            if already_set {
                continue;
            }
            match get_bootloader_file_non_empty_utf8(items, key).await {
                Ok(Some(value)) => {
                    let previous = set_kernel_cmdline_arg(kernel_cmdline, key, &value);
                    if key == ANDROID_HARDWARE_BOOTLOADER_FILE {
                        preserve_replaced_hardware_fstab_suffix(kernel_cmdline, previous, &value);
                    }
                }
                Ok(None) => {}
                Err(err) => {
                    log_warn!("Could not get {key} boot item: {err:?}");
                }
            }
        }
    }

    AndroidbootCmdlineResult { devicetree_bootreason, has_serialno: bootargs_has_serialno }
}

/// Returns the bootloader devicetree's `/chosen/plat` properties, if the boot shim forwarded it.
async fn get_bootloader_file_chosen_plat(
    items: &fboot::ItemsProxy,
) -> Result<Option<Vec<(String, Vec<u8>)>>, Error> {
    let Some(index) = read_bootloader_file(items, CHOSEN_PLAT_BOOTLOADER_FILE).await? else {
        return Ok(None);
    };

    let mut seen = HashSet::new();
    let mut names = vec![];
    for name in index.split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let name = std::str::from_utf8(name).context("Property name is not valid UTF-8")?;
        if name == "." || name == ".." || name.contains('/') {
            bail!("Invalid /chosen/plat property name {name:?}");
        }
        if !seen.insert(name) {
            bail!("Duplicate /chosen/plat property name {name:?}");
        }
        names.push(name);
    }

    let mut properties = Vec::with_capacity(names.len());
    for name in names {
        let value = read_bootloader_file(items, &format!("{CHOSEN_PLAT_BOOTLOADER_FILE}/{name}"))
            .await?
            .ok_or_else(|| anyhow!("No bootloader file for /chosen/plat property {name:?}"))?;
        properties.push((name.to_string(), value));
    }

    Ok(Some(properties))
}

/// Attaches the bootloader-forwarded `/chosen/plat` overlay onto `device_tree`, creating a minimal
/// overlay-only [`RawDevicetree`] on pure-DML boards that do not carry a `ZBI_TYPE_DEVICETREE`.
fn insert_chosen_plat(device_tree: &mut Option<RawDevicetree>, properties: Vec<(String, Vec<u8>)>) {
    const CHOSEN_PLAT_PATH: &[&str] = &["chosen", "plat"];
    let summary =
        format!("{:?}", properties.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>());
    match device_tree {
        Some(dt) => {
            if dt.attach_overlay(CHOSEN_PLAT_PATH, properties) {
                log_info!(
                    "Added bootloader devicetree node /chosen/plat with properties: {summary}"
                );
            } else {
                log_warn!("Devicetree already has /chosen/plat; ignoring the bootloader's");
            }
        }
        None => {
            *device_tree = Some(RawDevicetree::from_overlay(CHOSEN_PLAT_PATH, properties));
            log_info!("Added bootloader devicetree node /chosen/plat with properties: {summary}");
        }
    }
}

/// Loads the container's devicetree from `fuchsia.boot.Items`, attaching any bootloader-forwarded
/// `/chosen/plat` overlay (creating a minimal overlay devicetree when `ZBI_TYPE_DEVICETREE` is
/// absent).
async fn load_devicetree(items: &fboot::ItemsProxy) -> Option<RawDevicetree> {
    let mut device_tree = match fetch_boot_devicetree_vmo(items).await {
        Ok((vmo, len)) => match RawDevicetree::from_vmo(&vmo, len) {
            Ok(device_tree) => Some(device_tree),
            Err(e) => {
                log_warn!("Failed to parse devicetree: {e:?}");
                None
            }
        },
        Err(e) => {
            log_warn!("Failed to get boot items for devicetree: {e:?}");
            None
        }
    };
    match get_bootloader_file_chosen_plat(items).await {
        Ok(Some(props)) => insert_chosen_plat(&mut device_tree, props),
        Ok(None) => {}
        Err(e) => log_warn!("Failed to get bootloader devicetree node /chosen/plat: {e:?}"),
    }
    device_tree
}

async fn create_container(
    start_info: &mut ContainerStartInfo,
    kernel_extra_features: &[String],
    oom_watermarks_mb: OomWatermarksMb,
    module_registry: Arc<ModuleRegistry>,
    task_complete: oneshot::Sender<TaskResult>,
) -> Result<Container, Error> {
    fuchsia_trace::duration!(CATEGORY_STARNIX, NAME_CREATE_CONTAINER);
    const DEFAULT_INIT: &str = "/container/init";

    let pkg_channel = start_info.container_namespace.get_namespace_channel("/pkg").unwrap();
    let pkg_dir_proxy = fio::DirectorySynchronousProxy::new(pkg_channel);

    let boot_items = match connect_to_protocol::<fboot::ItemsMarker>() {
        Ok(items) => Some(items),
        Err(e) => {
            log_warn!("Failed to connect to boot items: {e:?}");
            None
        }
    };
    let device_tree = match &boot_items {
        Some(items) => load_devicetree(items).await.map(Arc::new),
        None => None,
    };
    let (mut features, modules) =
        parse_features(&start_info, kernel_extra_features, module_registry)?;
    features.kernel.oom_watermarks_mb = Some(oom_watermarks_mb);

    log_debug!("Creating container with {features:#?}, {modules:#?}");
    let mut kernel_cmdline = BString::from(start_info.program.kernel_cmdline.as_bytes());
    let mut devicetree_bootreason = None;

    // TODO(https://fxbug.dev/526770691): Newer versions of Android replace the 'androidboot.*'
    // kernel parameters with 'bootconfig'. We should expose this to the container to avoid having
    // to manage 'androidboot.*' parameters here.
    if features.android_serialno {
        let bootargs = if let Some(device_tree) = &device_tree {
            match device_tree.bootargs() {
                Ok(Some(args)) => Some(args),
                Ok(None) => {
                    log_warn!("could not get bootargs: Couldn't find bootargs");
                    None
                }
                Err(err) => {
                    log_warn!("Bootargs are not valid UTF-8: {err}");
                    None
                }
            }
        } else {
            log_warn!("No devicetree available to get bootargs for android.serialno");
            None
        };

        let result = apply_androidboot_cmdline_args(
            &mut kernel_cmdline,
            bootargs,
            boot_items.as_ref(),
            features.android_bootreason,
        )
        .await;
        devicetree_bootreason = result.devicetree_bootreason;

        if !result.has_serialno {
            match get_serial_number().await {
                Ok(serial) => {
                    log_info!("Fell back to sysinfo serial number: {}", serial);
                    kernel_cmdline.extend(b" androidboot.serialno=");
                    kernel_cmdline.extend(serial.bytes());
                }
                Err(err) => {
                    log_warn!("Could not get serial number from sysinfo: {err:?}");
                }
            }
        }
    }
    // Consume `/tmp_lifecycle` from the container namespace so it is not retained in the kernel.
    let tmp_lifecycle_channel =
        start_info.container_namespace.remove_namespace_channel("/tmp_lifecycle").ok();
    if features.android_bootreason {
        let bootloader_file_bootreason = match get_bootloader_file_bootreason().await {
            Ok(Some(reason)) => {
                log_info!("Original bootloader file androidboot.bootreason={:?}", reason);
                Some(reason)
            }
            Ok(None) => None,
            Err(err) => {
                log_warn!("Could not get androidboot.bootreason boot item: {err:?}");
                None
            }
        };
        // A device only provides one of these in practice; prefer the legacy devicetree value so
        // existing devices are unaffected.
        let android_provided_bootreason = devicetree_bootreason.or(bootloader_file_bootreason);
        kernel_cmdline.extend(b" androidboot.bootreason=");

        let tmp_proxy = tmp_lifecycle_channel
            .map(|channel| fio::DirectoryProxy::new(fidl::AsyncChannel::from_channel(channel)));

        match get_or_init_android_bootreason(tmp_proxy, android_provided_bootreason).await {
            Ok(reason) => {
                kernel_cmdline.extend(reason.bytes());
            }
            Err(err) => {
                log_warn!("could not get android bootreason: {err:?}. falling back to 'unknown'");
                kernel_cmdline.extend(b"unknown");
            }
        }
    }
    if let Some(params) = modules.extra_cmdline_params()? {
        kernel_cmdline.extend(b" ");
        kernel_cmdline.extend(&*params);
    }

    // Check whether we actually have access to a role manager by trying to set our own
    // thread's role.
    let task_mappings = start_info.program.build_role_overrides()?;
    if !modules.is_enabled("system_mode")
        && start_info.program.task_role_overrides.iter().any(TaskSchedulerMapping::has_system_mode)
    {
        log_warn!("task_role_overrides use system_mode but the system_mode module is disabled");
    }
    let scheduler_manager = SchedulerManager::new(task_mappings);

    let node = inspect::component::inspector().root().create_child("container");
    let kernel_node = node.create_child("kernel");
    kernel_node.record_int("created_at", zx::MonotonicInstant::get().into_nanos());
    features.record_inspect(&kernel_node);
    modules.record_inspect(&kernel_node);

    let security_state = security::kernel_init_security(
        features.selinux.enabled,
        features.selinux.options.clone(),
        &kernel_node,
    );

    // `config.enable_utc_time_adjustment` is set through config capability
    // `fuchsia.time.config.WritableUTCTime`.
    let time_adjustment_proxy = if features.enable_utc_time_adjustment {
        connect_to_protocol_sync::<AdjustMarker>()
            .map_err(|e| log_error!("could not connect to fuchsia.time.external/Adjust: {:?}", e))
            .ok()
    } else {
        // See the comment above. UTC adjustment is a per-product setting.
        log_info!("UTC adjustment is forbidden.");
        None
    };

    log_info!("final kernel cmdline: {kernel_cmdline:?}");
    kernel_node.record_string("cmdline", kernel_cmdline.to_str_lossy());

    let kernel = Kernel::new(
        kernel_cmdline,
        features.kernel.clone(),
        std::mem::take(&mut features.system_limits),
        start_info.container_namespace.try_clone()?,
        scheduler_manager,
        kernel_node,
        security_state,
        time_adjustment_proxy,
        device_tree,
    )
    .with_source_context(|| format!("creating Kernel: {}", start_info.program.name))?;
    let crash_reporter = connect_to_protocol::<CrashReporterMarker>().unwrap();
    starnix_syscall_loop::init_crash_reporter(&kernel, Some(crash_reporter));
    let init_pid = kernel.pids.lock().allocate_pid().source_context("allocating init pid")?;
    let init_tid = init_pid.id;
    // Lots of software assumes that the pid for the init process is 1.
    debug_assert_eq!(init_tid, 1);

    let system_task = create_system_task(&kernel).source_context("create system task")?;
    // The system task gives pid 2. This value is less critical than giving
    // pid 1 to init, but this value matches what is supposed to happen.
    debug_assert_eq!(system_task.tid.id, 2);

    kernel.kthreads.init(system_task).source_context("initializing kthreads")?;
    let system_task = kernel.kthreads.system_task();

    init_fs_context(&system_task, &features, start_info, &pkg_dir_proxy)
        .source_context("initializing FsContext")?;

    kernel.syslog.init(&kernel).source_context("initializing syslog")?;

    kernel.hrtimer_manager.init(system_task).source_context("initializing HrTimer manager")?;

    log_info!("Initializing suspend resume manager.");
    if let Err(e) = kernel.suspend_resume_manager.init(&system_task) {
        log_warn!("Suspend/Resume manager initialization failed: ({e:?})");
    }

    // Register common devices and add them in sysfs and devtmpfs.
    log_info!("Registering devices and filesystems.");
    init_common_devices(&kernel)?;
    register_common_file_systems(&kernel);
    register_common_socket_domains(&kernel);
    register_common_netlink_protocols(&kernel);
    register_common_syscalls(&kernel);

    log_info!("Mounting filesystems.");
    mount_filesystems(&system_task, start_info, &pkg_dir_proxy)
        .source_context("mounting filesystems")?;

    // Run all common features and modules that were specified in the .cml.
    {
        log_info!("Running container features.");
        run_container_features(&kernel, &features)?;
        log_info!("Initializing container modules.");
        modules.init_modules(&kernel)?;
    }

    log_info!("Initializing remote block devices.");
    init_remote_block_devices(&kernel).source_context("initalizing remote block devices")?;

    // If there is an init binary path, run it, optionally waiting for the
    // startup_file_path to be created. The task struct is still used
    // to initialize the system up until this point, regardless of whether
    // or not there is an actual init to be run.
    let argv = if start_info.program.init.is_empty() {
        vec![DEFAULT_INIT.to_string()]
    } else {
        start_info.program.init.clone()
    }
    .iter()
    .map(|s| to_cstr(s))
    .collect::<Vec<_>>();

    log_info!("Opening start_info file.");
    let executable = system_task
        .open_file_for_exec(
            starnix_core::vfs::FdNumber::AT_FDCWD,
            argv[0].as_bytes().into(),
            OpenFlags::empty(),
        )
        .with_source_context(|| format!("opening init: {:?}", argv[0]))?;

    let initial_name = if start_info.program.init.is_empty() {
        TaskCommand::default()
    } else {
        TaskCommand::new(start_info.program.init[0].as_bytes())
    };

    let rlimits = parse_rlimits(&start_info.program.rlimits)?;

    // Serve the runtime directory.
    log_info!("Starting runtime directory.");
    if let Some(runtime_dir) = start_info.runtime_dir.take() {
        kernel.kthreads.spawn_future(
            move || async move { serve_runtime_dir(runtime_dir).await },
            "serve_runtime_dir",
        );
    }

    // At this point the runtime environment has been prepared but nothing is actually running yet.
    // Pause here if a debugger needs time to attach to the job.
    if let Some(break_on_start) = start_info.break_on_start.take() {
        log_info!("Waiting for signal from debugger before spawning init process...");
        if let Err(e) =
            fuchsia_async::OnSignals::new(break_on_start, zx::Signals::EVENTPAIR_PEER_CLOSED).await
        {
            log_warn!(e:%; "Received break_on_start eventpair but couldn't wait for PEER_CLOSED.");
        }
    }

    log_info!("Creating init process.");
    node.record_int("init_started_at", zx::MonotonicInstant::get().into_nanos());
    let init_task =
        create_init_process(&kernel, init_pid, initial_name, system_task.fs(), &rlimits)
            .with_source_context(|| format!("creating init task: {:?}", start_info.program.init))?;

    execute_task_with_prerun_result(
        init_task,
        move |init_task| {
            parse_numbered_handles(init_task, None, &init_task.files()).expect("");
            init_task.exec(executable, argv[0].clone(), argv.clone(), vec![])
        },
        move |result| {
            log_info!("Finished running init process: {:?}", result);
            let _ = task_complete.send(result);
        },
    )?;

    if !start_info.program.startup_file_path.is_empty() {
        wait_for_init_file(&start_info.program.startup_file_path, &system_task, init_tid).await?;
    };

    let memory_attribution_manager = ContainerMemoryAttributionManager::new(
        Arc::downgrade(&kernel),
        start_info.component_instance.take().ok_or_else(|| Error::msg("No component instance"))?,
    );

    Ok(Container {
        kernel,
        memory_attribution_manager,
        _node: node,
        _thread_bound: Default::default(),
    })
}

fn init_fs_context(
    system_task: &CurrentTask,
    features: &Features,
    start_info: &ContainerStartInfo,
    pkg_dir_proxy: &fio::DirectorySynchronousProxy,
) -> Result<(), Error> {
    let kernel = system_task.kernel();
    // The mounts are applied in the order listed. Mounting will fail if the designated mount
    // point doesn't exist in a previous mount. The root must be first so other mounts can be
    // applied on top of it.
    let mut mounts_iter =
        start_info.program.mounts.iter().chain(start_info.config.additional_mounts.iter());
    let root = MountAction::new_for_root(
        kernel,
        pkg_dir_proxy,
        mounts_iter.next().ok_or_else(|| anyhow!("Mounts list is empty"))?,
    )?;
    if root.path != "/" {
        anyhow::bail!("First mount in mounts list is not the root");
    }

    let mut builder = LayeredFsBuilder::new(root.fs);
    if features.container {
        // /container/component will be a tmpfs where component using the starnix kernel will have their
        // package mounted.
        let component_tmpfs_options = FileSystemOptions {
            params: kernel
                .features
                .ns_mount_options("#component_tmpfs")
                .context("#component_tmpfs options")?,
            ..Default::default()
        };
        let component_tmpfs = TmpFs::new_fs_with_options(kernel, component_tmpfs_options)?;

        // /container will mount the container pkg
        let container_remotefs_options = FileSystemOptions {
            source: "data".into(),
            params: kernel.features.ns_mount_options("#container").context("#container options")?,
            ..Default::default()
        };
        let container_remotefs = new_remotefs_in_root(
            kernel,
            pkg_dir_proxy,
            container_remotefs_options,
            fio::PERM_READABLE | fio::PERM_EXECUTABLE,
        )?;

        builder.add("/container", container_remotefs);
        builder.add("/container/component", component_tmpfs);
    }
    if features.custom_artifacts {
        let mount_options = FileSystemOptions {
            params: kernel
                .features
                .ns_mount_options("#custom_artifacts")
                .context("#custom_artifacts options")?,
            ..Default::default()
        };
        let fs = TmpFs::new_fs_with_options(kernel, mount_options)?;
        builder.add("/custom_artifacts", fs);
    }
    if features.test_data {
        let mount_options = FileSystemOptions {
            params: kernel.features.ns_mount_options("#test_data").context("#test_data options")?,
            ..Default::default()
        };
        let fs = TmpFs::new_fs_with_options(kernel, mount_options)?;
        builder.add("/test_data", fs);
    }

    let (mut root_fs, feature_mounts) = builder.build(kernel);
    if features.rootfs_rw {
        root_fs = OverlayStack::wrap_fs_in_writable_layer(system_task, root_fs)?;
    }

    system_task
        .fs()
        .replace_bootstrap_namespace(system_task, Namespace::new_with_flags(root_fs, root.flags));
    feature_mounts(system_task).source_context("mounting feature filesystems")?;

    Ok(())
}

pub(crate) fn parse_rlimits(rlimits: &[String]) -> Result<Vec<(Resource, u64)>, Error> {
    let mut res = Vec::new();

    for rlimit in rlimits {
        let (key, value) =
            rlimit.split_once('=').ok_or_else(|| anyhow!("Invalid rlimit: {rlimit}"))?;
        let value = value.parse::<u64>().with_context(|| format!("Invalid rlimit: {rlimit}"))?;
        let name = key.strip_prefix("RLIMIT_").ok_or_else(|| anyhow!("Unknown rlimit: {key}"))?;
        let resource = name.parse::<Resource>().map_err(|_| anyhow!("Unknown rlimit: {key}"))?;
        res.push((resource, value));
    }

    Ok(res)
}

fn mount_filesystems(
    system_task: &CurrentTask,
    start_info: &ContainerStartInfo,
    pkg_dir_proxy: &fio::DirectorySynchronousProxy,
) -> Result<(), Error> {
    // Skip the first mount, that was used to create the root filesystem.
    let mut mounts_iter =
        start_info.program.mounts.iter().chain(start_info.config.additional_mounts.iter());
    let _ = mounts_iter.next();
    for mount_spec in mounts_iter {
        let Some(action) = MountAction::from_spec(system_task, pkg_dir_proxy, mount_spec)
            .with_source_context(|| format!("creating filesystem from spec: {}", mount_spec))?
        else {
            continue;
        };
        let mount_point = system_task
            .lookup_path_from_root(action.path.as_ref())
            .with_source_context(|| format!("lookup path from root: {}", action.path))?;
        mount_point.mount(WhatToMount::Fs(action.fs), action.flags)?;
    }
    Ok(())
}

fn init_remote_block_devices(kernel: &Kernel) -> Result<(), Error> {
    remote_block_device_init(kernel);
    let entries = match std::fs::read_dir("/block") {
        Ok(entries) => entries,
        Err(e) => {
            log_warn!("Failed to read block directory: {}", e);
            return Ok(());
        }
    };
    for entry in entries {
        let entry = entry?;
        let path_buf = entry.path();
        let path = path_buf.to_str().ok_or_else(|| anyhow!("Invalid block device path"))?;
        let (client_end, server_end) = fidl::endpoints::create_endpoints();
        match fdio::service_connect(
            &format!("{}/fuchsia.storage.block.Block", path),
            server_end.into(),
        ) {
            Ok(()) => (),
            Err(e) => {
                log_warn!("Failed to connect to block device at {}: {}", path, e);
                continue;
            }
        }
        let name = entry.file_name();
        let name_str = name.to_str().unwrap();
        match kernel
            .expando
            .get::<RemoteBlockDeviceRegistry>()
            .create_remote_block_device(kernel, &name_str, client_end)
        {
            Ok(()) => (),
            Err(err) if err.downcast_ref::<Errno>().is_some_and(|e| *e == ENOENT) => {
                // `fshost` may publish grouping subdirectories (such as `/block/ota` or
                // `/block/bootmanager`) alongside top-level block service directories under
                // `/block`. Because `fdio::service_connect` is pipelined, non-block
                // subdirectories surface `ENOENT` when `RemoteBlockClient` connects.
                log_debug!("Skipping non-block directory entry at {}", path);
                continue;
            }
            Err(err) => {
                return Err(err)
                    .with_source_context(|| format!("creating remote block device: {name_str}"));
            }
        }
    }
    Ok(())
}

async fn wait_for_init_file(
    startup_file_path: &str,
    current_task: &CurrentTask,
    init_tid: tid_t,
) -> Result<(), Error> {
    // TODO(https://fxbug.dev/42178400): Use inotify machinery to wait for the file.
    loop {
        fasync::Timer::new(fasync::MonotonicDuration::from_millis(100).after_now()).await;

        let creds = security::creds_start_internal_operation(current_task);
        if let Some(result) = current_task.override_creds(creds, || {
            let root = current_task.fs().root();
            let mut context = LookupContext::default();

            match current_task.lookup_path(&mut context, root, startup_file_path.into()) {
                Ok(_) => return Some(Ok(())),
                Err(error) if error == ENOENT => {}
                Err(error) => return Some(Err(anyhow::Error::from(error))),
            };

            if current_task.get_task(init_tid).is_err() {
                return Some(Err(anyhow!(
                    "Init task terminated before startup_file_path was ready"
                )));
            }

            None
        }) {
            return result;
        }
    }
}

async fn serve_runtime_dir(runtime_dir: ServerEnd<fio::DirectoryMarker>) {
    let mut fs = fuchsia_component::server::ServiceFs::new();
    match create_job_id_vmo() {
        Ok(vmo) => {
            fs.dir("elf").add_vmo_file_at("job_id", vmo);
        }
        Err(e) => log_error!(e:%; "failed to create vmo with job id for debuggers"),
    }
    match fs.serve_connection(runtime_dir) {
        Ok(_) => {
            fs.add_fidl_service(|job_requests: TaskProviderRequestStream| {
                fuchsia_async::Task::local(async move {
                    if let Err(e) = serve_task_provider(job_requests).await {
                        log_warn!(e:?; "Error serving TaskProvider");
                    }
                })
                .detach();
            });
            fs.collect::<()>().await;
        }
        Err(e) => log_error!("Couldn't serve runtime directory: {e:?}"),
    }
}

fn create_job_id_vmo() -> Result<zx::Vmo, Error> {
    let job_id = fuchsia_runtime::job_default().koid().context("reading own job koid")?;
    let job_id_str = job_id.raw_koid().to_string();
    let job_id_vmo = zx::Vmo::create(job_id_str.len() as u64).context("creating job id vmo")?;
    job_id_vmo.write(job_id_str.as_bytes(), 0).context("write job id to vmo")?;
    Ok(job_id_vmo)
}

async fn serve_task_provider(mut job_requests: TaskProviderRequestStream) -> Result<(), Error> {
    while let Some(request) = job_requests.next().await {
        match request.context("getting next TaskProvider request")? {
            TaskProviderRequest::GetJob { responder } => {
                responder
                    .send(
                        fuchsia_runtime::job_default()
                            .duplicate_handle(zx::Rights::SAME_RIGHTS)
                            .map_err(|s| s.into_raw()),
                    )
                    .context("sending job for runtime dir")?;
            }
            unknown => bail!("Unknown TaskProvider method {unknown:?}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::{
        ANDROID_BOOTTIME_BOOTLOADER_FILE, CHOSEN_PLAT_BOOTLOADER_FILE, ContainerProgram,
        TaskSchedulerMapping, UclampRange, apply_androidboot_cmdline_args, cmdline_has_arg,
        get_bootloader_file_chosen_plat, get_bootloader_file_non_empty_utf8,
        init_remote_block_devices, insert_chosen_plat, load_devicetree, parse_rlimits,
        set_kernel_cmdline_arg, wait_for_init_file,
    };
    use bstr::BString;
    use devicetree::{Entry, RawDevicetree};
    use fidl::endpoints::{
        DiscoverableProtocolMarker as _, RequestStream as _, ServerEnd, create_proxy_and_stream,
    };
    use fidl_fuchsia_boot as fboot;
    use fidl_fuchsia_data::{Dictionary, DictionaryEntry, DictionaryValue};
    use fidl_fuchsia_io as fio;
    use fidl_fuchsia_storage_block::{
        BlockInfo, BlockMarker, BlockRequest, BlockRequestStream, DeviceFlag, SessionRequest, VmoId,
    };
    use fuchsia_async as fasync;
    use futures::channel::oneshot;
    use futures::{SinkExt, StreamExt, TryStreamExt as _};
    use starnix_core::fs::sysfs::BlockDeviceInfo as _;
    use starnix_core::task::{DEFAULT_SYSTEM_MODE, SchedulerManager, SchedulerState};
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::FdNumber;
    use starnix_uapi::CLONE_FS;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::resource_limits::Resource;
    use starnix_uapi::signals::SIGCHLD;
    use starnix_uapi::vfs::ResolveFlags;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[fuchsia::test]
    fn test_parse_rlimits() {
        let rlimits = vec![
            "RLIMIT_NOFILE=131072".to_string(),
            "RLIMIT_RTPRIO=20".to_string(),
            "RLIMIT_MEMLOCK=65536".to_string(),
        ];
        assert_eq!(
            parse_rlimits(&rlimits).expect("parse_rlimits"),
            vec![(Resource::NOFILE, 131072), (Resource::RTPRIO, 20), (Resource::MEMLOCK, 65536),]
        );

        assert!(parse_rlimits(&["RLIMIT_NOFILE".to_string()]).is_err());
        assert!(parse_rlimits(&["NOFILE=1024".to_string()]).is_err());
        assert!(parse_rlimits(&["RLIMIT_UNKNOWN=100".to_string()]).is_err());
        assert!(parse_rlimits(&["RLIMIT_NOFILE=not_a_number".to_string()]).is_err());
    }

    #[fuchsia::test]
    async fn test_init_file_already_exists() {
        spawn_kernel_and_run(async move |current_task| {
            let path = "/path";
            current_task
                .open_file_at(
                    FdNumber::AT_FDCWD,
                    path.into(),
                    OpenFlags::CREAT,
                    FileMode::default(),
                    ResolveFlags::empty(),
                )
                .expect("Failed to create file");

            wait_for_init_file(path, current_task, current_task.get_tid())
                .await
                .expect("failed to wait for file");
        })
        .await;
    }
    #[fuchsia::test]
    async fn test_init_file_wait_required() {
        spawn_kernel_and_run(async move |current_task| {
            let (mut sender, mut receiver) = futures::channel::mpsc::unbounded();

            let init_task = current_task.clone_task_for_test(CLONE_FS as u64, Some(SIGCHLD));
            let path = "/path";

            let test_init_tid = current_task.get_tid();

            let wait_fut = async {
                sender.send(()).await.expect("failed to send message");
                wait_for_init_file(path, &init_task, test_init_tid)
                    .await
                    .expect("failed to wait for file");
                sender.send(()).await.expect("failed to send message");
            };

            let create_fut = async {
                assert!(receiver.next().await.is_some());
                current_task
                    .open_file_at(
                        FdNumber::AT_FDCWD,
                        path.into(),
                        OpenFlags::CREAT,
                        FileMode::default(),
                        ResolveFlags::empty(),
                    )
                    .expect("Failed to create file");
                assert!(receiver.next().await.is_some());
            };

            futures::join!(wait_fut, create_fut);
        })
        .await;
    }
    #[fuchsia::test]
    async fn test_init_exits_before_file_exists() {
        spawn_kernel_and_run(async move |current_task| {
            let (mut sender, mut receiver) = futures::channel::mpsc::unbounded();

            let init_task = current_task.clone_task_for_test(CLONE_FS as u64, Some(SIGCHLD));
            const STARTUP_FILE_PATH: &str = "/path";

            let test_init_tid = init_task.get_tid();

            let wait_fut = async {
                sender.send(()).await.expect("failed to send message");
                wait_for_init_file(STARTUP_FILE_PATH, current_task, test_init_tid)
                    .await
                    .expect_err("Did not detect init exit");
                sender.send(()).await.expect("failed to send message");
            };

            let exit_fut = async {
                assert!(receiver.next().await.is_some());
                std::mem::drop(init_task);
                assert!(receiver.next().await.is_some());
            };

            futures::join!(wait_fut, exit_fut);
        })
        .await;
    }

    #[fuchsia::test]
    fn test_uclamp_range_deserialization() {
        let make_dict = |uclamp_min: DictionaryValue| Dictionary {
            entries: Some(vec![
                DictionaryEntry {
                    key: "role".to_string(),
                    value: Some(Box::new(DictionaryValue::Str("boosted_role".to_string()))),
                },
                DictionaryEntry {
                    key: "threads".to_string(),
                    value: Some(Box::new(DictionaryValue::StrVec(vec![
                        "RenderThread".to_string(),
                    ]))),
                },
                DictionaryEntry {
                    key: "uclamp_min".to_string(),
                    value: Some(Box::new(uclamp_min)),
                },
                DictionaryEntry {
                    key: "system_modes".to_string(),
                    value: Some(Box::new(DictionaryValue::StrVec(vec![
                        "LAUNCH".to_string(),
                        "GAME".to_string(),
                    ]))),
                },
            ]),
            ..Default::default()
        };

        // Inclusive range syntax ("min..=max").
        let mapping: TaskSchedulerMapping = runner::serde::deserialize_program(&make_dict(
            DictionaryValue::Str("1..=1024".to_string()),
        ))
        .expect("deserialize 1..=1024");
        assert_eq!(mapping.processes, None);
        assert_eq!(mapping.threads.as_deref(), Some(&["RenderThread".to_string()][..]));
        assert_eq!(mapping.uclamp_min, Some(UclampRange(1, 1024)));
        assert_eq!(
            mapping.system_modes.as_deref(),
            Some(&["LAUNCH".to_string(), "GAME".to_string()][..])
        );

        // Hyphenated range syntax ("min-max").
        let mapping: TaskSchedulerMapping = runner::serde::deserialize_program(&make_dict(
            DictionaryValue::Str("128-512".to_string()),
        ))
        .expect("deserialize 128-512");
        assert_eq!(mapping.uclamp_min, Some(UclampRange(128, 512)));

        // Single-integer shorthand ("min" -> min..=1024).
        let mapping: TaskSchedulerMapping =
            runner::serde::deserialize_program(&make_dict(DictionaryValue::Str("384".to_string())))
                .expect("deserialize single-integer shorthand");
        assert_eq!(mapping.uclamp_min, Some(UclampRange(384, 1024)));

        // 2-element string vector syntax (["min", "max"]).
        let mapping: TaskSchedulerMapping =
            runner::serde::deserialize_program(&make_dict(DictionaryValue::StrVec(vec![
                "256".to_string(),
                "1024".to_string(),
            ])))
            .expect("deserialize StrVec uclamp_min");
        assert_eq!(mapping.uclamp_min, Some(UclampRange(256, 1024)));

        // Invalid string formats must be rejected.
        for (invalid_str, expected_err) in [
            ("", "cannot parse integer from empty string"),
            ("abc", "invalid digit found in string"),
            ("100-abc", "invalid digit found in string"),
            ("abc..=500", "invalid digit found in string"),
            ("-1..=500", "invalid digit found in string"),
            ("5-", "cannot parse integer from empty string"),
            ("100-200-300", "invalid digit found in string"),
        ] {
            let err = runner::serde::deserialize_program::<TaskSchedulerMapping>(&make_dict(
                DictionaryValue::Str(invalid_str.to_string()),
            ))
            .expect_err("expected invalid uclamp_min string to fail");
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains(expected_err),
                "for {invalid_str:?}: expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }

        // Invalid sequence lengths and non-numeric sequence elements must be rejected.
        for (invalid_vec, expected_err) in [
            (vec![], "invalid length 0"),
            (vec!["256".to_string()], "invalid length 1"),
            (vec!["1".to_string(), "512".to_string(), "1024".to_string()], "invalid length 3"),
            (vec!["abc".to_string(), "1024".to_string()], "invalid digit found in string"),
        ] {
            let err = runner::serde::deserialize_program::<TaskSchedulerMapping>(&make_dict(
                DictionaryValue::StrVec(invalid_vec.clone()),
            ))
            .expect_err("expected invalid uclamp_min sequence to fail");
            let err_msg = format!("{err:#}");
            assert!(
                err_msg.contains(expected_err),
                "for {invalid_vec:?}: expected error containing {expected_err:?}, got {err_msg:?}"
            );
        }
    }

    #[fuchsia::test]
    fn test_task_scheduler_mapping_rejects_conflicting_empty_or_unknown_fields() {
        let entry = |key: &str, value: DictionaryValue| DictionaryEntry {
            key: key.to_string(),
            value: Some(Box::new(value)),
        };
        let str_entry = |key: &str, val: &str| entry(key, DictionaryValue::Str(val.to_string()));
        let str_vec_entry = |key: &str, vals: &[&str]| {
            entry(key, DictionaryValue::StrVec(vals.iter().map(|s| (*s).to_string()).collect()))
        };
        let build_rule = |mut rule_entries: Vec<DictionaryEntry>| {
            rule_entries.insert(0, str_entry("role", "custom_role"));
            let program_dict = Dictionary {
                entries: Some(vec![
                    str_entry("name", "test_container"),
                    entry("init", DictionaryValue::StrVec(vec![])),
                    entry(
                        "task_role_overrides",
                        DictionaryValue::ObjVec(vec![Dictionary {
                            entries: Some(rule_entries),
                            ..Default::default()
                        }]),
                    ),
                ]),
                ..Default::default()
            };
            let program: ContainerProgram =
                runner::serde::deserialize_program(&program_dict).expect("deserialize");
            program.build_role_overrides()
        };

        // Unknown field names (including removed singular and `*_regex` keys) fail deserialization.
        for unknown_key in ["thread", "thread_regex"] {
            let unknown_dict = Dictionary {
                entries: Some(vec![
                    str_entry("role", "custom_role"),
                    str_entry(unknown_key, "foo"),
                ]),
                ..Default::default()
            };
            let err = runner::serde::deserialize_program::<TaskSchedulerMapping>(&unknown_dict)
                .expect_err("unknown field must fail");
            assert!(
                format!("{err:#}").contains(&format!("unknown field `{unknown_key}`")),
                "{err:#}"
            );
        }

        // Conflicting list + prefix filters and empty lists fail `build_role_overrides`.
        for (rule_entries, expected_err) in [
            (
                vec![
                    str_vec_entry("threads", &["ActivityManager"]),
                    str_entry("thread_prefix", "binder:"),
                ],
                "at most one of `threads` or `thread_prefix` may be specified",
            ),
            (
                vec![entry("threads", DictionaryValue::StrVec(vec![]))],
                "thread filter list must not be empty",
            ),
        ] {
            let err = build_rule(rule_entries).expect_err("invalid rule must fail");
            assert!(format!("{err:#}").contains(expected_err), "{err:#}");
        }
    }

    #[fuchsia::test]
    fn test_build_role_overrides_forwards_all_filters() {
        let entry = |key: &str, value: DictionaryValue| DictionaryEntry {
            key: key.to_string(),
            value: Some(Box::new(value)),
        };
        let str_entry = |key: &str, val: &str| entry(key, DictionaryValue::Str(val.to_string()));
        let str_vec_entry = |key: &str, vals: &[&str]| {
            entry(key, DictionaryValue::StrVec(vals.iter().map(|s| (*s).to_string()).collect()))
        };

        let program_dict = Dictionary {
            entries: Some(vec![
                str_entry("name", "test_container"),
                entry("init", DictionaryValue::StrVec(vec![])),
                entry(
                    "task_role_overrides",
                    DictionaryValue::ObjVec(vec![
                        Dictionary {
                            entries: Some(vec![
                                str_entry("role", "role.leader"),
                                str_vec_entry("processes", &["app"]),
                                str_vec_entry("threads", &["app"]),
                                str_vec_entry("cgroups", &["/top-app"]),
                                str_entry("is_leader", "true"),
                            ]),
                            ..Default::default()
                        },
                        Dictionary {
                            entries: Some(vec![
                                str_entry("role", "role.filtered"),
                                str_vec_entry("processes", &["app"]),
                                str_vec_entry("threads", &["worker", "helper"]),
                                str_entry("min_nice", "-4"),
                                str_entry("max_nice", "4"),
                                str_entry("uclamp_min", "100..=500"),
                                str_vec_entry("system_modes", &["LAUNCH", "LAUNCH_EXTEND"]),
                            ]),
                            ..Default::default()
                        },
                        Dictionary {
                            entries: Some(vec![
                                str_entry("role", "role.binder"),
                                str_vec_entry("processes", &["app"]),
                                str_entry("thread_prefix", "binder:"),
                            ]),
                            ..Default::default()
                        },
                    ]),
                ),
            ]),
            ..Default::default()
        };

        let program: ContainerProgram =
            runner::serde::deserialize_program(&program_dict).expect("deserialize program");
        let overrides = program.build_role_overrides().expect("build role overrides");

        let default_state = SchedulerState::for_tests("SCHED_NORMAL", 0, 0, 0).expect("state");
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "app",
                "/top-app",
                true,
                &default_state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve")
            .0,
            "role.leader"
        );
        // Non-leader (even with inherited command name) or different cgroup must not match
        // `role.leader`.
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "app",
                "/top-app",
                false,
                &default_state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve")
            .0,
            "fuchsia.starnix.fair.16"
        );
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "app",
                "/",
                true,
                &default_state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve")
            .0,
            "fuchsia.starnix.fair.16"
        );

        let matching_worker =
            SchedulerState::for_tests("SCHED_NORMAL", 4, 0, 250).expect("matching worker");
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "worker",
                "/",
                false,
                &matching_worker,
                "LAUNCH",
            )
            .expect("resolve"),
            ("role.filtered", true)
        );
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "helper",
                "/",
                false,
                &matching_worker,
                "LAUNCH_EXTEND",
            )
            .expect("resolve"),
            ("role.filtered", true)
        );
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "binder:42",
                "/",
                false,
                &default_state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve"),
            ("role.binder", false)
        );
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "my_binder:42",
                "/",
                false,
                &default_state,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve"),
            ("fuchsia.starnix.fair.16", false)
        );
        // Mismatched system_mode, uclamp_min, or nice bounds must fall back.
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "worker",
                "/",
                false,
                &matching_worker,
                DEFAULT_SYSTEM_MODE,
            )
            .expect("resolve"),
            ("fuchsia.starnix.fair.14", true)
        );
        let low_uclamp = SchedulerState::for_tests("SCHED_NORMAL", 0, 0, 99).expect("low uclamp");
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides,
                "app",
                "worker",
                "/",
                false,
                &low_uclamp,
                "LAUNCH",
            )
            .expect("resolve")
            .0,
            "fuchsia.starnix.fair.16"
        );
        let high_nice = SchedulerState::for_tests("SCHED_NORMAL", 5, 0, 250).expect("high nice");
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides, "app", "worker", "/", false, &high_nice, "LAUNCH",
            )
            .expect("resolve")
            .0,
            "fuchsia.starnix.fair.13"
        );
        let low_nice = SchedulerState::for_tests("SCHED_NORMAL", -5, 0, 250).expect("low nice");
        assert_eq!(
            SchedulerManager::resolve_role_name_for_tests(
                &overrides, "app", "worker", "/", false, &low_nice, "LAUNCH",
            )
            .expect("resolve")
            .0,
            "fuchsia.starnix.fair.18"
        );
    }

    async fn serve_fake_block(
        mut requests: BlockRequestStream,
        block_count: u64,
        block_size: u32,
        scope: vfs::ExecutionScope,
    ) {
        const BLOCK_FIFO_ELEM_BYTES: usize = 64;
        const BLOCK_FIFO_DEPTH: usize = 16;

        while let Ok(Some(request)) = requests.try_next().await {
            match request {
                BlockRequest::GetInfo { responder } => {
                    let info = BlockInfo {
                        block_count,
                        block_size,
                        max_transfer_size: u32::MAX,
                        flags: DeviceFlag::empty(),
                    };
                    let _ = responder.send(Ok(&info));
                }
                BlockRequest::OpenSession { session, .. } => {
                    scope.spawn(async move {
                        let (_server_fifo, client_fifo) = zx::Fifo::<
                            [u8; BLOCK_FIFO_ELEM_BYTES],
                            [u8; BLOCK_FIFO_ELEM_BYTES],
                        >::create(
                            BLOCK_FIFO_DEPTH
                        )
                        .expect("create block fifo");
                        let mut client_fifo =
                            Some(zx::Fifo::from(zx::NullableHandle::from(client_fifo)));
                        let mut next_vmo_id: u16 = 1;
                        let mut session_stream = session.into_stream();
                        while let Ok(Some(session_req)) = session_stream.try_next().await {
                            match session_req {
                                SessionRequest::GetFifo { responder } => match client_fifo.take() {
                                    Some(fifo) => {
                                        let _ = responder.send(Ok(fifo));
                                    }
                                    None => {
                                        let _ =
                                            responder.send(Err(zx::Status::BAD_STATE.into_raw()));
                                    }
                                },
                                SessionRequest::AttachVmo { responder, .. } => {
                                    let vmo_id = VmoId { id: next_vmo_id };
                                    next_vmo_id += 1;
                                    let _ = responder.send(Ok(&vmo_id));
                                }
                                SessionRequest::Close { responder } => {
                                    let _ = responder.send(Ok(()));
                                    break;
                                }
                                _ => {}
                            }
                        }
                    });
                }
                _ => {}
            }
        }
    }

    fn block_service_dir(
        block_count: u64,
        block_size: u32,
    ) -> Arc<vfs::directory::immutable::Simple> {
        vfs::pseudo_directory! {
            BlockMarker::PROTOCOL_NAME => vfs::service::endpoint(move |scope, channel| {
                let inner_scope = scope.clone();
                scope.spawn(async move {
                    let stream = BlockRequestStream::from_channel(channel);
                    serve_fake_block(stream, block_count, block_size, inner_scope).await;
                });
            }),
        }
    }

    struct ScopedBlockNamespace {
        shutdown_tx: Option<oneshot::Sender<()>>,
        server_thread: Option<std::thread::JoinHandle<()>>,
    }

    impl ScopedBlockNamespace {
        fn bind(dir: Arc<vfs::directory::immutable::Simple>) -> Self {
            let (client_end, server_end) =
                fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let server_thread = std::thread::spawn(move || {
                let mut executor = fuchsia_async::LocalExecutor::default();
                executor.run_singlethreaded(async move {
                    let scope = vfs::ExecutionScope::new();
                    vfs::directory::serve_on(dir, fio::PERM_READABLE, scope.clone(), server_end);
                    let _ = shutdown_rx.await;
                    scope.shutdown();
                    scope.wait().await;
                });
            });
            let ns = fdio::Namespace::installed().expect("installed namespace");
            ns.bind("/block", client_end).expect("bind /block in test namespace");
            Self { shutdown_tx: Some(shutdown_tx), server_thread: Some(server_thread) }
        }
    }

    impl Drop for ScopedBlockNamespace {
        fn drop(&mut self) {
            if let Ok(ns) = fdio::Namespace::installed() {
                let _ = ns.unbind("/block");
            }
            drop(self.shutdown_tx.take());
            if let Some(handle) = self.server_thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[fuchsia::test]
    async fn test_init_remote_block_devices() {
        // Subcase 1: grouping subdirectories (`bootmanager`, `ota`) are skipped while top-level
        // block service directories (`misc`, `tee_persist`) are registered.
        {
            const BLOCK_SIZE: u32 = 512;
            const MISC_BLOCKS: u64 = 2;
            const PERSIST_BLOCKS: u64 = 4;
            const NESTED_BLOCKS: u64 = 8;

            let _bound_block = ScopedBlockNamespace::bind(vfs::pseudo_directory! {
                "bootmanager" => vfs::pseudo_directory! {
                    "devinfo" => block_service_dir(NESTED_BLOCKS, BLOCK_SIZE),
                },
                "misc" => block_service_dir(MISC_BLOCKS, BLOCK_SIZE),
                "ota" => vfs::pseudo_directory! {
                    "zircon_a" => block_service_dir(NESTED_BLOCKS, BLOCK_SIZE),
                    "zircon_b" => vfs::pseudo_directory! {},
                },
                "tee_persist" => block_service_dir(PERSIST_BLOCKS, BLOCK_SIZE),
            });

            spawn_kernel_and_run(async move |current_task| {
                let kernel = current_task.kernel();
                init_remote_block_devices(kernel)
                    .expect("init_remote_block_devices should skip grouping subdirectories");

                let registry = kernel.expando.get::<starnix_modules::RemoteBlockDeviceRegistry>();
                let mut registered_sizes: Vec<usize> = (0..8)
                    .filter_map(|minor| registry.open(minor).ok())
                    .map(|dev| dev.size().expect("device size"))
                    .collect();
                registered_sizes.sort_unstable();
                assert_eq!(
                    registered_sizes,
                    vec![
                        (MISC_BLOCKS as usize) * (BLOCK_SIZE as usize),
                        (PERSIST_BLOCKS as usize) * (BLOCK_SIZE as usize),
                    ],
                    "only top-level block service entries should be registered"
                );
            })
            .await;
        }

        // Subcase 2: non-ENOENT failures on real block entries still fail initialization.
        {
            let _bound_block = ScopedBlockNamespace::bind(vfs::pseudo_directory! {
                "broken_disk" => vfs::pseudo_directory! {
                    BlockMarker::PROTOCOL_NAME => vfs::service::endpoint(move |_scope, channel| {
                        let server_end: ServerEnd<BlockMarker> =
                            channel.into_zx_channel().into();
                        let _ = server_end.close_with_epitaph(zx::Status::IO);
                    }),
                },
            });

            spawn_kernel_and_run(async move |current_task| {
                let err = init_remote_block_devices(current_task.kernel())
                    .expect_err("non-ENOENT block failure must fail initialization");
                let err_msg = format!("{err:#}");
                assert!(
                    err_msg.contains("creating remote block device: broken_disk"),
                    "unexpected error chain: {err_msg}"
                );
            })
            .await;
        }
    }

    /// Creates a page-sized VMO pre-filled with non-zero sentinel bytes, writes `bytes` at
    /// offset 0, and sets `ZX_PROP_VMO_CONTENT_SIZE` to `bytes.len()`.
    fn create_page_sized_vmo(bytes: &[u8]) -> zx::Vmo {
        let page_size = zx::system_get_page_size() as usize;
        let alloc_size = bytes.len().max(page_size);
        let vmo = zx::Vmo::create(alloc_size as u64).expect("create VMO");
        vmo.write(&vec![0xffu8; alloc_size], 0).expect("poison VMO");
        if !bytes.is_empty() {
            vmo.write(bytes, 0).expect("write VMO content");
        }
        vmo.set_content_size(&(bytes.len() as u64)).expect("set content size");
        vmo
    }

    fn serve_fake_boot_items(
        files: HashMap<&'static str, Vec<u8>>,
    ) -> (fboot::ItemsProxy, fasync::Task<Vec<String>>) {
        let (proxy, mut stream) = create_proxy_and_stream::<fboot::ItemsMarker>();
        let task = fasync::Task::spawn(async move {
            let mut queries = Vec::new();
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fboot::ItemsRequest::GetBootloaderFile { filename, responder } => {
                        queries.push(filename.clone());
                        let vmo = files.get(filename.as_str()).map(|b| create_page_sized_vmo(b));
                        let _ = responder.send(vmo);
                    }
                    fboot::ItemsRequest::Get { responder, .. } => {
                        let _ = responder.send(None, 0);
                    }
                    fboot::ItemsRequest::Get2 { responder, .. } => {
                        let _ = responder.send(Ok(vec![]));
                    }
                }
            }
            queries
        });
        (proxy, task)
    }

    fn read_overlay_prop(dt: &RawDevicetree, path: &[&str]) -> Vec<u8> {
        let mut cur = dt.root_node();
        let (leaf, dirs) = path.split_last().expect("non-empty path");
        for dir in dirs {
            let Some(Entry::Directory(next)) = dt.lookup_entry(cur, dir.as_bytes()) else {
                panic!("missing directory {dir} in {path:?}");
            };
            cur = next;
        }
        let Some(Entry::File { range, .. }) = dt.lookup_entry(cur, leaf.as_bytes()) else {
            panic!("missing file {leaf} in {path:?}");
        };
        range.read(dt).into_owned()
    }

    #[fuchsia::test]
    async fn get_bootloader_file_non_empty_utf8_returns_none_when_absent() {
        let (items, server) = serve_fake_boot_items(HashMap::new());

        let result = get_bootloader_file_non_empty_utf8(&items, ANDROID_BOOTTIME_BOOTLOADER_FILE)
            .await
            .expect("absent item is Ok");
        assert!(result.is_none());
        drop(items);
        assert_eq!(server.await, vec!["androidboot.boottime"]);
    }

    #[fuchsia::test]
    async fn get_bootloader_file_non_empty_utf8_reads_exact_content_size() {
        let expected = "0BLE:10,1BLL:200,1BLE:400,2BLL:20,2BLE:80,3BLL:0,3BLE:500,SW:1000,KL:15,KD:0,ODT:25,AVB:90,FWL:0";
        let (items, server) = serve_fake_boot_items(HashMap::from([(
            "androidboot.boottime",
            expected.as_bytes().to_vec(),
        )]));

        let result = get_bootloader_file_non_empty_utf8(&items, ANDROID_BOOTTIME_BOOTLOADER_FILE)
            .await
            .expect("read boottime");
        assert_eq!(result.as_deref(), Some(expected));
        drop(items);
        assert_eq!(server.await, vec!["androidboot.boottime"]);
    }

    #[fuchsia::test]
    async fn get_bootloader_file_non_empty_utf8_returns_none_when_empty() {
        let (items, server) =
            serve_fake_boot_items(HashMap::from([("androidboot.boottime", vec![])]));

        let result = get_bootloader_file_non_empty_utf8(&items, ANDROID_BOOTTIME_BOOTLOADER_FILE)
            .await
            .expect("empty item is Ok");
        assert!(result.is_none());
        drop(items);
        assert_eq!(server.await, vec!["androidboot.boottime"]);
    }

    #[fuchsia::test]
    async fn get_bootloader_file_non_empty_utf8_rejects_invalid_utf8() {
        let (items, server) =
            serve_fake_boot_items(HashMap::from([("androidboot.boottime", vec![0xff, 0xfe])]));

        assert!(
            get_bootloader_file_non_empty_utf8(&items, ANDROID_BOOTTIME_BOOTLOADER_FILE)
                .await
                .is_err()
        );
        drop(items);
        assert_eq!(server.await, vec!["androidboot.boottime"]);
    }

    #[fuchsia::test]
    fn set_kernel_cmdline_arg_replaces_exact_key_and_returns_last_previous_value() {
        let mut cmdline = BString::from(
            "androidboot.hardware androidboot.hardware=starnix androidboot.hardware.ddr=16GiB androidboot.enable_vulkan=true",
        );

        let previous = set_kernel_cmdline_arg(&mut cmdline, "androidboot.hardware", "board_hw");
        assert_eq!(previous.as_deref(), Some("starnix"));
        assert_eq!(
            cmdline,
            "androidboot.hardware=board_hw androidboot.hardware.ddr=16GiB androidboot.enable_vulkan=true"
        );

        let previous_rev = set_kernel_cmdline_arg(&mut cmdline, "androidboot.hw.soc.rev", "2");
        assert_eq!(previous_rev, None);
        assert_eq!(
            cmdline,
            "androidboot.hardware=board_hw androidboot.hardware.ddr=16GiB androidboot.enable_vulkan=true androidboot.hw.soc.rev=2"
        );
        assert!(cmdline_has_arg(&cmdline, "androidboot.hardware"));
        assert!(cmdline_has_arg(&cmdline, "androidboot.hw.soc.rev"));
        assert!(!cmdline_has_arg(&cmdline, "androidboot.fstab_suffix"));
    }

    #[fuchsia::test]
    async fn apply_androidboot_replaces_hardware_preserves_fstab_suffix_and_forwards_soc_rev() {
        let mut cmdline = BString::from("androidboot.hardware=starnix androidboot.enable_vulkan=1");
        let (items, server) = serve_fake_boot_items(HashMap::from([
            ("androidboot.hardware", b"board_hw".to_vec()),
            ("androidboot.hardware.ddr", vec![]),
            ("androidboot.hw.soc.rev", b"2".to_vec()),
        ]));

        let result = apply_androidboot_cmdline_args(&mut cmdline, None, Some(&items), false).await;
        assert!(!result.has_serialno);
        assert_eq!(result.devicetree_bootreason, None);
        assert_eq!(
            cmdline,
            "androidboot.hardware=board_hw androidboot.enable_vulkan=1 androidboot.verifiedbootstate=orange androidboot.fstab_suffix=starnix androidboot.hw.soc.rev=2"
        );
        drop(items);
        assert_eq!(
            server.await,
            vec![
                "androidboot.hardware",
                "androidboot.hardware.ddr",
                "androidboot.hw.soc.rev",
                "androidboot.boottime",
            ]
        );
    }

    #[fuchsia::test]
    async fn apply_androidboot_does_not_overwrite_existing_fstab_suffix() {
        let mut cmdline =
            BString::from("androidboot.hardware=starnix androidboot.fstab_suffix=custom");
        let (items, server) =
            serve_fake_boot_items(HashMap::from([("androidboot.hardware", b"board_hw".to_vec())]));

        apply_androidboot_cmdline_args(&mut cmdline, None, Some(&items), false).await;
        assert_eq!(
            cmdline,
            "androidboot.hardware=board_hw androidboot.fstab_suffix=custom androidboot.verifiedbootstate=orange"
        );
        drop(items);
        let _ = server.await;
    }

    #[fuchsia::test]
    async fn apply_androidboot_skips_fstab_suffix_for_equal_or_empty_previous_hardware() {
        for initial in ["androidboot.hardware=board_hw", "androidboot.hardware="] {
            let mut cmdline = BString::from(initial);
            let (items, server) = serve_fake_boot_items(HashMap::from([(
                "androidboot.hardware",
                b"board_hw".to_vec(),
            )]));

            apply_androidboot_cmdline_args(&mut cmdline, None, Some(&items), false).await;
            assert_eq!(
                cmdline, "androidboot.hardware=board_hw androidboot.verifiedbootstate=orange",
                "initial={initial:?}"
            );
            drop(items);
            let _ = server.await;
        }
    }

    #[fuchsia::test]
    async fn apply_androidboot_prefers_devicetree_bootargs_over_bootloader_files() {
        let mut cmdline =
            BString::from("androidboot.hardware=starnix androidboot.hardware.ddr=4GiB");
        let bootargs = "androidboot.serialno=SN123 androidboot.verifiedbootstate=green androidboot.hardware=dt_hw androidboot.hardware.ddr=16GiB androidboot.hw.soc.rev=1 androidboot.boottime=0BLE:1 androidboot.bootreason=cold";
        let (items, server) = serve_fake_boot_items(HashMap::from([
            ("androidboot.hardware", b"file_hw".to_vec()),
            ("androidboot.hardware.ddr", b"8GiB".to_vec()),
            ("androidboot.hw.soc.rev", b"9".to_vec()),
            ("androidboot.boottime", b"0BLE:9".to_vec()),
        ]));

        let result =
            apply_androidboot_cmdline_args(&mut cmdline, Some(bootargs), Some(&items), true).await;
        assert!(result.has_serialno);
        assert_eq!(result.devicetree_bootreason.as_deref(), Some("cold"));
        assert_eq!(
            cmdline,
            "androidboot.hardware=dt_hw androidboot.hardware.ddr=16GiB androidboot.serialno=SN123 androidboot.verifiedbootstate=green androidboot.hw.soc.rev=1 androidboot.boottime=0BLE:1 androidboot.fstab_suffix=starnix"
        );
        drop(items);
        // None of the bootloader files should be queried when devicetree bootargs already set them.
        assert!(server.await.is_empty());

        // When devicetree bootargs sets both hardware and fstab_suffix, keep bootargs' fstab_suffix.
        let mut cmdline_with_suffix = BString::from("androidboot.hardware=starnix");
        apply_androidboot_cmdline_args(
            &mut cmdline_with_suffix,
            Some("androidboot.hardware=dt_hw androidboot.fstab_suffix=dt_fstab"),
            None,
            false,
        )
        .await;
        assert_eq!(
            cmdline_with_suffix,
            "androidboot.hardware=dt_hw androidboot.fstab_suffix=dt_fstab androidboot.verifiedbootstate=orange"
        );
    }

    #[fuchsia::test]
    async fn apply_androidboot_ignores_empty_bootargs_overrides() {
        let mut cmdline = BString::from("androidboot.hardware=starnix");
        let bootargs = "androidboot.hardware= androidboot.hardware.ddr androidboot.hw.soc.rev= androidboot.boottime=";
        let (items, server) = serve_fake_boot_items(HashMap::from([
            ("androidboot.hardware", b"file_hw".to_vec()),
            ("androidboot.hw.soc.rev", b"2".to_vec()),
        ]));

        apply_androidboot_cmdline_args(&mut cmdline, Some(bootargs), Some(&items), false).await;
        assert_eq!(
            cmdline,
            "androidboot.hardware=file_hw androidboot.verifiedbootstate=orange androidboot.fstab_suffix=starnix androidboot.hw.soc.rev=2"
        );
        drop(items);
        assert_eq!(
            server.await,
            vec![
                "androidboot.hardware",
                "androidboot.hardware.ddr",
                "androidboot.hw.soc.rev",
                "androidboot.boottime",
            ]
        );
    }

    #[fuchsia::test]
    async fn apply_androidboot_keeps_default_hardware_on_bootloader_file_error() {
        let mut cmdline = BString::from("androidboot.hardware=starnix");
        let (items, server) = serve_fake_boot_items(HashMap::from([
            ("androidboot.hardware", vec![0xff, 0xfe]),
            ("androidboot.hw.soc.rev", b"2".to_vec()),
        ]));

        apply_androidboot_cmdline_args(&mut cmdline, None, Some(&items), false).await;
        assert_eq!(
            cmdline,
            "androidboot.hardware=starnix androidboot.verifiedbootstate=orange androidboot.hw.soc.rev=2"
        );
        drop(items);
        assert_eq!(
            server.await,
            vec![
                "androidboot.hardware",
                "androidboot.hardware.ddr",
                "androidboot.hw.soc.rev",
                "androidboot.boottime",
            ]
        );
    }

    #[fuchsia::test]
    async fn get_bootloader_file_chosen_plat_returns_none_when_index_absent() {
        let (items, server) = serve_fake_boot_items(HashMap::new());

        let result = get_bootloader_file_chosen_plat(&items).await.expect("absent index is Ok");
        assert!(result.is_none());
        drop(items);
        assert_eq!(server.await, vec![CHOSEN_PLAT_BOOTLOADER_FILE]);
    }

    #[fuchsia::test]
    async fn get_bootloader_file_chosen_plat_parses_index_and_content_size() {
        let (items, server) = serve_fake_boot_items(HashMap::from([
            (CHOSEN_PLAT_BOOTLOADER_FILE, b"product\0stage\0variant\0".to_vec()),
            ("devicetree/chosen/plat/product", vec![0x80]),
            ("devicetree/chosen/plat/stage", vec![0, 0, 0, 7]),
            ("devicetree/chosen/plat/variant", vec![]),
        ]));

        let props = get_bootloader_file_chosen_plat(&items)
            .await
            .expect("read chosen/plat")
            .expect("node should be present");
        drop(items);
        let _ = server.await;
        assert_eq!(
            props,
            vec![
                ("product".to_string(), vec![0x80]),
                ("stage".to_string(), vec![0, 0, 0, 7]),
                ("variant".to_string(), vec![]),
            ]
        );
    }

    #[fuchsia::test]
    async fn get_bootloader_file_chosen_plat_errors_on_missing_property_file() {
        let (items, server) = serve_fake_boot_items(HashMap::from([
            (CHOSEN_PLAT_BOOTLOADER_FILE, b"product\0stage\0".to_vec()),
            ("devicetree/chosen/plat/product", vec![0x80]),
        ]));

        let err = get_bootloader_file_chosen_plat(&items)
            .await
            .expect_err("missing property file must fail");
        drop(items);
        let _ = server.await;
        assert!(format!("{err:#}").contains("stage"), "{err:#}");
    }

    #[fuchsia::test]
    async fn get_bootloader_file_chosen_plat_rejects_invalid_utf8_name() {
        let (items, server) = serve_fake_boot_items(HashMap::from([
            (CHOSEN_PLAT_BOOTLOADER_FILE, b"product\0\xff\0".to_vec()),
            ("devicetree/chosen/plat/product", vec![0x80]),
        ]));

        assert!(get_bootloader_file_chosen_plat(&items).await.is_err());
        drop(items);
        assert_eq!(server.await, vec![CHOSEN_PLAT_BOOTLOADER_FILE]);
    }

    #[fuchsia::test]
    async fn get_bootloader_file_chosen_plat_rejects_invalid_and_duplicate_names() {
        for bad_index in [
            b".\0".as_slice(),
            b"..\0".as_slice(),
            b"sub/prop\0".as_slice(),
            b"product\0product\0".as_slice(),
        ] {
            let (items, server) = serve_fake_boot_items(HashMap::from([
                (CHOSEN_PLAT_BOOTLOADER_FILE, bad_index.to_vec()),
                ("devicetree/chosen/plat/product", vec![0x80]),
            ]));

            assert!(
                get_bootloader_file_chosen_plat(&items).await.is_err(),
                "index {bad_index:?} should be rejected"
            );
            drop(items);
            assert_eq!(
                server.await,
                vec![CHOSEN_PLAT_BOOTLOADER_FILE],
                "index {bad_index:?} should not query per-property files"
            );
        }
    }

    #[fuchsia::test]
    fn insert_chosen_plat_creates_devicetree_when_absent() {
        let mut device_tree: Option<RawDevicetree> = None;

        insert_chosen_plat(&mut device_tree, vec![("product".to_string(), vec![5])]);

        let dt = device_tree.expect("synthetic devicetree should be created");
        assert_eq!(read_overlay_prop(&dt, &["chosen", "plat", "product"]), vec![5]);
    }

    #[fuchsia::test]
    fn insert_chosen_plat_preserves_existing_chosen_plat() {
        let mut device_tree = Some(RawDevicetree::from_overlay(
            &["chosen", "plat"],
            vec![("product".to_string(), vec![1])],
        ));

        insert_chosen_plat(&mut device_tree, vec![("product".to_string(), vec![5])]);

        let dt = device_tree.as_ref().unwrap();
        assert_eq!(read_overlay_prop(dt, &["chosen", "plat", "product"]), vec![1]);
    }

    #[fuchsia::test]
    async fn load_devicetree_synthesizes_pure_dml_tree() {
        let (items, server) = serve_fake_boot_items(HashMap::from([
            (CHOSEN_PLAT_BOOTLOADER_FILE, b"product\0stage\0security-secret\0".to_vec()),
            ("devicetree/chosen/plat/product", vec![0x80]),
            ("devicetree/chosen/plat/stage", vec![0, 0, 0, 7]),
            ("devicetree/chosen/plat/security-secret", b"hidden".to_vec()),
        ]));

        let dt = load_devicetree(&items)
            .await
            .expect("synthesized devicetree should be returned when /chosen/plat is forwarded");
        drop(items);
        let _ = server.await;

        assert_eq!(read_overlay_prop(&dt, &["chosen", "plat", "product"]), vec![0x80]);
        assert_eq!(read_overlay_prop(&dt, &["chosen", "plat", "stage"]), vec![0, 0, 0, 7]);
        assert_eq!(read_overlay_prop(&dt, &["chosen", "plat", "security-secret"]), b"hidden");
        assert_eq!(dt.bootargs(), Ok(None));
    }

    #[fuchsia::test]
    async fn load_devicetree_returns_none_when_zbi_and_chosen_plat_absent() {
        let (items, server) = serve_fake_boot_items(HashMap::new());

        assert!(load_devicetree(&items).await.is_none());
        drop(items);
        assert_eq!(server.await, vec![CHOSEN_PLAT_BOOTLOADER_FILE]);
    }
}
