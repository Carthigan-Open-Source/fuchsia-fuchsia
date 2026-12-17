// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "256"]
#![allow(clippy::too_many_arguments)]
// TODO(https://fxbug.dev/42073005): Remove this allow once the lint is fixed.
#![allow(unknown_lints, clippy::extra_unused_type_parameters)]

// Avoid unused crate warnings on non-test/non-debug builds because this needs to be an
// unconditional dependency for rustdoc generation.
use extended_pstate as _;
use tracing_mutex as _;

use anyhow::{Context as _, Error};
use async_lock::OnceCell;
use fidl_fuchsia_component_runner as frunner;
use fidl_fuchsia_input_injection as finputinjection;
use fidl_fuchsia_memory_attribution as fattribution;
use fidl_fuchsia_process_lifecycle as flifecycle;
use fidl_fuchsia_starnix_container as fstarcontainer;
use fuchsia_async as fasync;
use fuchsia_component::server::ServiceFs;
use fuchsia_inspect::health::Reporter;
use fuchsia_runtime as fruntime;
use futures::{StreamExt, TryStreamExt};
use starnix_core::mm::{init_usercopy, zxio_maybe_faultable_copy_impl};
use starnix_core::task::OomWatermarksMb;
use starnix_kernel_runner::{
    Container, ContainerServiceConfig, create_component_from_start_request, serve_component_runner,
    serve_container_controller, serve_input_device_registry,
    serve_memory_attribution_provider_elfkernel,
};
use starnix_kernel_structured_config::Config as KernelStructuredConfig;
use starnix_logging::{
    CATEGORY_STARNIX, NAME_START_KERNEL, log_debug, log_error, log_info, log_warn,
};
use starnix_module_registry::ModuleRegistry;
use std::rc::Rc;
use std::sync::Arc;

mod lockup_detector;

/// Overrides the `zxio_maybe_faultable_copy` weak symbol found in zxio.
#[unsafe(no_mangle)]
unsafe extern "C" fn zxio_maybe_faultable_copy(
    dest: *mut u8,
    src: *const u8,
    count: usize,
    ret_dest: bool,
) -> bool {
    // SAFETY: we know that we are either copying from or to a buffer that
    // zxio (and thus Starnix) owns per `zxio_maybe_faultable_copy`'s
    // documentation.
    unsafe { zxio_maybe_faultable_copy_impl(dest, src, count, ret_dest) }
}

/// Overrides the `zxio_fault_catching_disabled` weak symbol found in zxio.
#[unsafe(no_mangle)]
extern "C" fn zxio_fault_catching_disabled() -> bool {
    false
}

mod zxio_ffi {
    unsafe extern "C" {
        pub fn zxio_fault_catching_disabled() -> bool;
        pub fn zxio_maybe_faultable_copy(
            dest: *mut u8,
            src: *const u8,
            count: usize,
            ret_dest: bool,
        ) -> bool;
        pub fn zxio_default_maybe_faultable_copy(
            dest: *mut u8,
            src: *const u8,
            count: usize,
            ret_dest: bool,
        ) -> bool;
    }
}

/// Forces the linker to extract and retain the strong `zxio` fault-catcher symbol overrides from
/// this library archive so they override `zxio_static`'s weak defaults in dependent binaries, and
/// verifies that C callers resolve both overrides rather than `zxio_static`'s defaults.
pub fn ensure_zxio_fault_catcher_linked() {
    type FaultableCopyFn = unsafe extern "C" fn(*mut u8, *const u8, usize, bool) -> bool;

    // Directly reference our local strong definitions so their codegen unit is never dropped when
    // linking from `libstarnix_kernel_lib.rlib`.
    std::hint::black_box(zxio_maybe_faultable_copy as FaultableCopyFn);
    std::hint::black_box(zxio_fault_catching_disabled as extern "C" fn() -> bool);

    // SAFETY: `zxio_fault_catching_disabled` has no preconditions and returns a bool.
    let fault_catching_disabled = unsafe { zxio_ffi::zxio_fault_catching_disabled() };
    assert!(
        !fault_catching_disabled,
        "zxio_fault_catching_disabled weak symbol must be overridden"
    );
    assert!(
        !std::ptr::fn_addr_eq(
            zxio_ffi::zxio_maybe_faultable_copy as FaultableCopyFn,
            zxio_ffi::zxio_default_maybe_faultable_copy as FaultableCopyFn,
        ),
        "zxio_maybe_faultable_copy weak symbol must be overridden"
    );
}

fn maybe_serve_lifecycle(container: Rc<OnceCell<Container>>) -> Option<fasync::Task<()>> {
    if let Some(lifecycle) =
        fruntime::take_startup_handle(fruntime::HandleInfo::new(fruntime::HandleType::Lifecycle, 0))
    {
        Some(fasync::Task::local(async move {
            let mut stream =
                fidl::endpoints::ServerEnd::<flifecycle::LifecycleMarker>::new(lifecycle.into())
                    .into_stream();
            if let Ok(Some(request)) = stream.try_next().await {
                match request {
                    flifecycle::LifecycleRequest::Stop { .. } => {
                        if let Some(container) = container.get() {
                            container.kernel.shut_down();
                        } else {
                            log_warn!("Stopping kernel process without a running container.");
                            std::process::exit(0);
                        }
                    }
                }
            }
        }))
    } else {
        log_warn!("No lifecycle channel received from ELF runner.");
        None
    }
}

enum KernelServices {
    /// This service lets clients start a single container using this kernel.
    ///
    /// The `starnix_kernel` is capable of running a single container, which can be started using
    /// this protocol. Attempts to use this protocol a second time will fail.
    ///
    /// This service uses the `ComponentRunner` protocol but the service is exposed using the name
    /// `fuchsia.starnix.container.Runner` to reduce confusion with the instance of the
    /// `ComponentRunner` protocol that runs components inside the container.
    ContainerRunner(frunner::ComponentRunnerRequestStream),

    /// This service lets clients run components inside the container being run by this kernel.
    ///
    /// This service will wait to process any requests until the kernel starts a container.
    ///
    /// This service is also exposed via the container itself.
    ComponentRunner(frunner::ComponentRunnerRequestStream),

    /// This service lets clients control the container being run by this kernel.
    ///
    /// This service will wait to process any requests until the kernel starts a container.
    ///
    /// This service is also exposed via the container itself.
    ContainerController(fstarcontainer::ControllerRequestStream),

    /// This service lets clients read which memory resources are used to run the
    /// various starnix programs in the container.
    ///
    /// It provides a finer grained attribution than possible with Zircon process level
    /// tooling, because all starnix processes in a container share the same handle table.
    /// This protocol lets the kernel report exactly which VMOs it used to run a starnix
    /// program, out of VMOs in the shared handle table.
    ///
    /// The starnix runner connects to this protocol to report memory attribution
    /// information for each container it runs.
    MemoryAttributionProvider(fattribution::ProviderRequestStream),

    /// This service lets test frameworks and synthetic input devices inject
    /// input reports into Starnix direct input.
    InputDeviceRegistry(finputinjection::InputDeviceRegistryRequestStream),
}

/// Initializes Starnix kernel logging and runs the kernel main loop on a single-threaded
/// `fuchsia_async` executor using the statically registered modules in `module_registry`.
///
/// Alternate kernel binaries (for example in `//vendor/google`) should invoke this entrypoint so
/// they inherit Starnix's standard empty log tags and panic prefix.
pub fn main_with_modules(module_registry: Arc<ModuleRegistry>) -> Result<(), Error> {
    fasync::LocalExecutor::default().run_singlethreaded(async move {
        // Don't add any statically declared tags to reduce right-ward drift in log output. In
        // practice all logs get tagged with task info that makes it clear from context the log
        // comes from Starnix.
        diagnostics_log::initialize(
            diagnostics_log::PublishOptions::default()
                .tags(&[])
                // LINT.IfChange(starnix_panic_tefmo)
                .panic_prefix("\n\n\n\nSTARNIX KERNEL PANIC\n\n\n\n"),
            // LINT.ThenChange(//tools/testing/tefmocheck/check-configs.yaml:starnix_panic_tefmo)
        )
        .context("initializing diagnostics logging")?;
        let result = run_with_modules(module_registry).await;
        if let Err(ref err) = result {
            log_error!("{err:?}");
        }
        result
    })
}

/// Runs the Starnix kernel component main loop using the statically registered modules in
/// `module_registry`.
///
/// Binaries invoking this entrypoint should use a component manifest compatible with
/// `//src/starnix/kernel/meta/starnix_kernel.cml` (including its structured config schema and
/// `bin/starnix_kernel` binary path when `prefetch` is enabled).
pub async fn run_with_modules(module_registry: Arc<ModuleRegistry>) -> Result<(), Error> {
    ensure_zxio_fault_catcher_linked();
    let _rcu_registration = fuchsia_rcu::register_thread();

    // Make sure that if this process panics in normal mode that the whole kernel's job is killed.
    fruntime::job_default()
        .set_critical(zx::JobCriticalOptions::RETCODE_NONZERO, &fruntime::process_self())
        .context("ensuring main process panics kill whole kernel")?;

    let kernel_structured_config = KernelStructuredConfig::take_from_startup_handle();
    let KernelStructuredConfig {
        extra_features: kernel_extra_features,
        out_of_memory_mb_threshold,
        critical_mb_threshold,
        warning_mb_threshold,
        prefetch,
    } = kernel_structured_config;
    let oom_watermarks_mb = OomWatermarksMb {
        out_of_memory_mb: out_of_memory_mb_threshold,
        critical_mb: critical_mb_threshold,
        warning_mb: warning_mb_threshold,
    };

    if prefetch {
        let file_proxy = fuchsia_fs::file::open_in_namespace(
            "/pkg/bin/starnix_kernel",
            fidl_fuchsia_io::PERM_READABLE | fidl_fuchsia_io::PERM_EXECUTABLE,
        )
        .context("open /pkg/bin/starnix_kernel")?;

        let vmo = file_proxy
            .get_backing_memory(
                fidl_fuchsia_io::VmoFlags::READ | fidl_fuchsia_io::VmoFlags::EXECUTE,
            )
            .await
            .context("call get_backing_memory")?
            .map_err(zx::Status::err_from_raw)
            .context("get_backing_memory")?;
        let size = vmo.get_size().context("get executable vmo size")?;
        vmo.op_range(zx::VmoOp::ALWAYS_NEED, 0, size).context("pin executable vmo")?;

        log_info!("Prefetched starnix_kernel binary");
    }

    let _inspect_server_task = inspect_runtime::publish(
        fuchsia_inspect::component::init_inspector_with_size(1_000_000),
        inspect_runtime::PublishOptions::default(),
    );
    fuchsia_inspect::component::serve_inspect_stats();
    let mut health = fuchsia_inspect::component::health();
    health.set_starting_up();

    let scope_dispatcher = libasync_scope_dispatcher::ScopeDispatcher::new();
    let trace_provider =
        fuchsia_trace_provider::TraceProvider::new_with_fdio(&scope_dispatcher, None);
    fuchsia_trace::instant!(CATEGORY_STARNIX, NAME_START_KERNEL, fuchsia_trace::Scope::Thread);

    let _lockup_detector_task = lockup_detector::start_thread_lockup_detector();

    starnix_kernel_runner::initialize();
    let container = Rc::new(OnceCell::<Container>::new());
    let _lifecycle_task = maybe_serve_lifecycle(container.clone());

    let mut fs = ServiceFs::new_local();
    fs.dir("svc")
        .add_fidl_service_at("fuchsia.starnix.container.Runner", KernelServices::ContainerRunner)
        .add_fidl_service(KernelServices::ComponentRunner)
        .add_fidl_service(KernelServices::ContainerController)
        .add_fidl_service(KernelServices::MemoryAttributionProvider)
        .add_fidl_service(KernelServices::InputDeviceRegistry);

    let inspector = fuchsia_inspect::component::inspector();
    #[cfg(target_arch = "x86_64")]
    {
        inspector.root().record_string(
            "x86_64_extended_pstate_strategy",
            format!("{:?}", *extended_pstate::x86_64::PREFERRED_STRATEGY),
        );
    }
    inspector.root().record_lazy_child("not_found", starnix_logging::not_found_lazy_node_callback);
    inspector.root().record_lazy_child("stubs", starnix_logging::track_stub_lazy_node_callback);
    inspector
        .root()
        .record_lazy_child("thread_lockup_detector", lockup_detector::inspect_lazy_node_callback);
    starnix_logging::register_stub_context_callback();

    log_debug!("Serving kernel services on outgoing directory handle.");
    fs.take_and_serve_directory_handle()?;
    health.set_ok();

    // We call this early during Starnix boot to make sure the usercopy utilities
    // are ready for use before any restricted-mode/Linux processes are created.
    init_usercopy();

    while let Some(request) = fs.next().await {
        match request {
            KernelServices::ContainerRunner(stream) => {
                let container = container.clone();
                let kernel_extra_features = kernel_extra_features.clone();
                let module_registry = module_registry.clone();
                fuchsia_async::Task::local(async move {
                    // Wait for a Start request before initializing the container so a runner
                    // channel closed without sending Start (e.g. from a cancelled start action)
                    // does not fail initialization or log a spurious error.
                    let Some((start_info, controller)) = next_container_start_request(stream).await
                    else {
                        return;
                    };
                    let mut config: Option<ContainerServiceConfig> = None;
                    let container = container
                        .get_or_try_init(|| async {
                            create_component_from_start_request(
                                start_info,
                                controller,
                                kernel_extra_features,
                                oom_watermarks_mb,
                                module_registry,
                            )
                            .await
                            .map(|(container, new_config)| {
                                config = Some(new_config);
                                container
                            })
                        })
                        .await
                        .expect("failed to start container");
                    if let Some(config) = config {
                        container
                            .serve(config)
                            .await
                            .expect("failed to serve the expected services from the container");
                    } else {
                        log_error!("No config provided for container, not running it.");
                    }
                })
                .detach();
            }
            KernelServices::ComponentRunner(stream) => {
                let container = container.clone();
                fuchsia_async::Task::local(async move {
                    serve_component_runner(stream, container.wait().await.system_task())
                        .await
                        .expect("failed to start component runner");
                })
                .detach();
            }
            KernelServices::ContainerController(stream) => {
                let container = container.clone();
                fuchsia_async::Task::local(async move {
                    serve_container_controller(stream, container.wait().await.system_task())
                        .await
                        .expect("failed to start container controller");
                })
                .detach();
            }
            KernelServices::MemoryAttributionProvider(stream) => {
                let container = container.clone();
                fuchsia_async::Task::local(async move {
                    serve_memory_attribution_provider_elfkernel(stream, container.wait().await)
                        .await
                        .expect("failed to start memory attribution provider");
                })
                .detach();
            }
            KernelServices::InputDeviceRegistry(stream) => {
                let container = container.clone();
                fuchsia_async::Task::local(async move {
                    let container = container.wait().await;
                    serve_input_device_registry(&container.kernel, stream);
                })
                .detach();
            }
        }
    }

    drop(trace_provider);
    scope_dispatcher.shutdown().await;

    Ok(())
}

async fn next_container_start_request(
    mut request_stream: frunner::ComponentRunnerRequestStream,
) -> Option<(
    frunner::ComponentStartInfo,
    fidl::endpoints::ServerEnd<frunner::ComponentControllerMarker>,
)> {
    loop {
        match request_stream.try_next().await {
            Ok(Some(frunner::ComponentRunnerRequest::Start { start_info, controller, .. })) => {
                return Some((start_info, controller));
            }
            Ok(Some(frunner::ComponentRunnerRequest::_UnknownMethod { ordinal, .. })) => {
                log_warn!("Unknown ComponentRunner request: {ordinal}");
            }
            Ok(None) => return None,
            Err(error) => {
                log_warn!(error:?; "ContainerRunner stream failed before receiving Start");
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ensure_zxio_fault_catcher_linked, next_container_start_request};
    use fidl_fuchsia_component_runner as frunner;

    #[fuchsia::test]
    fn zxio_fault_catching_is_enabled() {
        ensure_zxio_fault_catcher_linked();
    }

    #[fuchsia::test]
    async fn next_container_start_request_returns_none_on_closed_stream() {
        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<frunner::ComponentRunnerMarker>();
        drop(proxy);
        assert!(next_container_start_request(stream).await.is_none());
    }

    #[fuchsia::test]
    async fn next_container_start_request_returns_start_info() {
        let (proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<frunner::ComponentRunnerMarker>();
        let (_controller_client, controller_server) =
            fidl::endpoints::create_endpoints::<frunner::ComponentControllerMarker>();
        proxy
            .start(
                frunner::ComponentStartInfo {
                    resolved_url: Some("test://container".to_string()),
                    ..Default::default()
                },
                controller_server,
            )
            .expect("send start request");

        let (start_info, _controller) =
            next_container_start_request(stream).await.expect("expected Start request");
        assert_eq!(start_info.resolved_url.as_deref(), Some("test://container"));
    }
}
