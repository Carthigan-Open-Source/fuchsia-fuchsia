// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{Container, MemoryAttributionManager};
use anyhow::{Context as _, Error};
use fidl::endpoints::{RequestStream, ServerEnd};
use fidl_fuchsia_component_runner as frunner;
use fidl_fuchsia_element as felement;
use fidl_fuchsia_input_injection as finputinjection;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_memory_attribution as fattribution;
use fidl_fuchsia_posix as fposix;
use fidl_fuchsia_starnix_binder as fbinder;
use fidl_fuchsia_starnix_container as fstarcontainer;
use fidl_fuchsia_ui_composition_internal as fui_comp_internal;
use fuchsia_async::{
    DurationExt, {self as fasync},
};
use fuchsia_rcu::RcuReadScope;
use futures::channel::oneshot;
use futures::{
    AsyncReadExt, AsyncWriteExt, Future, FutureExt, StreamExt, TryFutureExt, TryStreamExt, pin_mut,
    select,
};
use starnix_core::execution::{create_init_child_process, execute_task_with_prerun_result};
use starnix_core::fs::fuchsia::create_fuchsia_pipe;
use starnix_core::task::dynamic_thread_spawner::SpawnRequestBuilder;
use starnix_core::task::{
    AbstractVsockSocketNamespace, CurrentTask, ExitStatus, Kernel, ProcessEntryRef,
};
use starnix_core::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
use starnix_core::vfs::file_server::serve_file_at_with_flags;
use starnix_core::vfs::{FdFlags, FileHandle};
use starnix_logging::{log_error, log_warn};
use starnix_modules::{Framebuffer, VsockSocket, create_main_and_replica};
use starnix_task_command::TaskCommand;
use starnix_uapi::auth::Credentials;
use starnix_uapi::errors::Errno;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::signals::UncheckedSignal;
use starnix_uapi::{errno, error, uapi};
use std::ffi::CString;

use super::start_component;

pub fn expose_root(
    system_task: &CurrentTask,
    server_end: ServerEnd<fio::DirectoryMarker>,
) -> Result<(), Error> {
    let root_file = system_task.open_file("/".into(), OpenFlags::RDONLY | OpenFlags::DIRECTORY)?;
    serve_file_at_with_flags(
        server_end.into_channel().into(),
        system_task,
        &root_file,
        Credentials::root(),
        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE,
    )?;
    Ok(())
}

pub async fn serve_component_runner(
    request_stream: frunner::ComponentRunnerRequestStream,
    system_task: &CurrentTask,
) -> Result<(), Error> {
    request_stream
        .try_for_each_concurrent(None, |event| async {
            match event {
                frunner::ComponentRunnerRequest::Start { start_info, controller, .. } => {
                    if let Err(e) = start_component(start_info, controller, system_task).await {
                        log_error!("failed to start component: {:?}", e);
                    }
                }
                frunner::ComponentRunnerRequest::_UnknownMethod { ordinal, .. } => {
                    log_warn!("Unknown ComponentRunner request: {ordinal}");
                }
            }
            Ok(())
        })
        .await
        .map_err(Error::from)
}

fn to_winsize(window_size: Option<fstarcontainer::ConsoleWindowSize>) -> uapi::winsize {
    window_size
        .map(|window_size| uapi::winsize {
            ws_row: window_size.rows,
            ws_col: window_size.cols,
            ws_xpixel: window_size.x_pixels,
            ws_ypixel: window_size.y_pixels,
        })
        .unwrap_or(uapi::winsize::default())
}

async fn spawn_console(
    kernel: &Kernel,
    payload: fstarcontainer::ControllerSpawnConsoleRequest,
) -> Result<Result<u8, fstarcontainer::SpawnConsoleError>, Error> {
    if let (Some(console_in), Some(console_out), Some(binary_path)) =
        (payload.console_in, payload.console_out, payload.binary_path)
    {
        let binary_path = CString::new(binary_path)?;
        let argv = payload
            .argv
            .unwrap_or(vec![])
            .into_iter()
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let environ = payload
            .environ
            .unwrap_or(vec![])
            .into_iter()
            .map(CString::new)
            .collect::<Result<Vec<_>, _>>()?;
        let window_size = to_winsize(payload.window_size);
        let current_task = create_init_child_process(
            &kernel.weak_self.upgrade().expect("Kernel must still be alive"),
            TaskCommand::new(binary_path.as_bytes()),
            Credentials::with_ids(0, 0),
            None,
        )?;
        let (sender, receiver) = oneshot::channel();
        let pty = execute_task_with_prerun_result(
            current_task,
            move |current_task| {
                let executable = current_task.open_file_for_exec(
                    starnix_core::vfs::FdNumber::AT_FDCWD,
                    binary_path.as_bytes().into(),
                    OpenFlags::empty(),
                )?;
                current_task.exec(executable, binary_path, argv, environ)?;
                let (pty, pts) = create_main_and_replica(&current_task, window_size)?;
                let fd_flags = FdFlags::empty();
                assert_eq!(0, current_task.add_file(pts.clone(), fd_flags)?.raw());
                assert_eq!(1, current_task.add_file(pts.clone(), fd_flags)?.raw());
                assert_eq!(2, current_task.add_file(pts, fd_flags)?.raw());
                Ok(pty)
            },
            move |result| {
                let _ = match result {
                    Ok(ExitStatus::Exit(exit_code)) => sender.send(Ok(exit_code)),
                    _ => sender.send(Err(fstarcontainer::SpawnConsoleError::Canceled)),
                };
            },
        )?;
        let _ = forward_to_pty(kernel, console_in, console_out, pty).map_err(|e| {
            log_error!("failed to forward to terminal {:?}", e);
        });

        Ok(receiver.await?)
    } else {
        Ok(Err(fstarcontainer::SpawnConsoleError::InvalidArgs))
    }
}

pub async fn serve_container_controller(
    request_stream: fstarcontainer::ControllerRequestStream,
    system_task: &CurrentTask,
) -> Result<(), Error> {
    request_stream
        .map_err(Error::from)
        .try_for_each_concurrent(None, |event| async {
            match event {
                fstarcontainer::ControllerRequest::VsockConnect {
                    payload:
                        fstarcontainer::ControllerVsockConnectRequest { port, bridge_socket, .. },
                    ..
                } => {
                    let Some(port) = port else {
                        log_warn!("vsock connection missing port");
                        return Ok(());
                    };
                    let Some(bridge_socket) = bridge_socket else {
                        log_warn!("vsock connection missing bridge_socket");
                        return Ok(());
                    };
                    connect_to_vsock(port, bridge_socket, system_task).await.unwrap_or_else(|e| {
                        log_error!("failed to connect to vsock {:?}", e);
                    });
                }
                fstarcontainer::ControllerRequest::SpawnConsole { payload, responder } => {
                    responder.send(spawn_console(system_task.kernel(), payload).await?)?;
                }
                fstarcontainer::ControllerRequest::GetVmoReferences { payload, responder } => {
                    if let Some(koid) = payload.koid {
                        let mut results = vec![];
                        for thread_group in
                            system_task.kernel().pids.get_thread_groups(&RcuReadScope::new())
                        {
                            if let Ok(leader) = thread_group.leader.get_task() {
                                if let Ok(files) = leader.files() {
                                    let fds = files.get_all_fds();
                                    for fd in fds {
                                        if let Ok(file) = files.get(fd) {
                                            if let Ok(memory) = file.get_memory(
                                                system_task,
                                                None,
                                                starnix_core::mm::ProtectionFlags::READ,
                                            ) {
                                                let memory_koid = memory
                                                    .info()
                                                    .expect("Failed to get memory info")
                                                    .koid;
                                                if memory_koid.raw_koid() == koid {
                                                    let process_name = thread_group
                                                        .process
                                                        .get_name()
                                                        .unwrap_or_default();
                                                    results.push(fstarcontainer::VmoReference {
                                                        process_name: Some(
                                                            process_name.to_string(),
                                                        ),
                                                        pid: Some(leader.get_pid() as u64),
                                                        fd: Some(fd.raw()),
                                                        koid: Some(koid),
                                                        ..Default::default()
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        let _ =
                            responder.send(&fstarcontainer::ControllerGetVmoReferencesResponse {
                                references: Some(results),
                                ..Default::default()
                            });
                    }
                }
                fstarcontainer::ControllerRequest::GetJobHandle { responder } => {
                    let _result = responder.send(fstarcontainer::ControllerGetJobHandleResponse {
                        job: Some(
                            fuchsia_runtime::job_default()
                                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                                .expect("Failed to dup handle"),
                        ),
                        ..Default::default()
                    });
                }
                fstarcontainer::ControllerRequest::SendSignal {
                    payload:
                        fstarcontainer::ControllerSendSignalRequest {
                            pid: Some(pid),
                            signal: Some(signal),
                            ..
                        },
                    responder,
                } => {
                    let pids = &system_task.kernel().pids;
                    if let Some(ProcessEntryRef::Process(target_thread_group)) =
                        pids.get(pid).ok().and_then(|p| p.get_process())
                    {
                        #[allow(
                            clippy::undocumented_unsafe_blocks,
                            reason = "Force documented unsafe blocks in Starnix"
                        )]
                        match unsafe {
                            target_thread_group.send_signal_unchecked_debug(
                                system_task,
                                UncheckedSignal::new(signal),
                            )
                        } {
                            Ok(_) => {
                                let _result = responder.send(Ok(()));
                            }
                            Err(_) => {
                                let _result =
                                    responder.send(Err(fstarcontainer::SignalError::InvalidSignal));
                            }
                        };
                    } else {
                        let _result =
                            responder.send(Err(fstarcontainer::SignalError::InvalidTarget));
                    };
                }
                // The request did not contain both a signal and a target pid.
                fstarcontainer::ControllerRequest::SendSignal { responder, .. } => {
                    log_error!("malformed SendSignal request");
                    let _result = responder.send(Err(fstarcontainer::SignalError::InvalidTarget));
                }
                fstarcontainer::ControllerRequest::SetSyscallLogFilter { payload, responder } => {
                    if let Some(process_name) = payload.process_name {
                        system_task.kernel().add_syscall_log_filter(&process_name);
                        let _ = responder.send(Ok(()));
                    } else {
                        let _ = responder.send(Err(
                            fstarcontainer::SetSyscallLogFilterError::MissingProcessName,
                        ));
                    }
                }
                fstarcontainer::ControllerRequest::ClearSyscallLogFilters { responder } => {
                    system_task.kernel().clear_syscall_log_filters();
                    let _ = responder.send();
                }
                fstarcontainer::ControllerRequest::_UnknownMethod { .. } => (),
            }
            Ok(())
        })
        .await
}

async fn connect_to_vsock(
    port: u32,
    bridge_socket: fidl::Socket,
    system_task: &CurrentTask,
) -> Result<(), Error> {
    let vsock_ns = system_task.kernel().expando.get::<AbstractVsockSocketNamespace>();
    let socket = loop {
        if let Ok(socket) = vsock_ns.lookup(&port) {
            break socket;
        };
        fasync::Timer::new(fasync::MonotonicDuration::from_millis(100).after_now()).await;
    };

    let pipe =
        create_fuchsia_pipe(system_task, bridge_socket, OpenFlags::RDWR | OpenFlags::NONBLOCK)?;
    socket.downcast_socket::<VsockSocket>().unwrap().remote_connection(
        &socket,
        system_task,
        pipe,
    )?;

    Ok(())
}

fn forward_to_pty(
    kernel: &Kernel,
    console_in: fidl::Socket,
    console_out: fidl::Socket,
    pty: FileHandle,
) -> Result<(), Error> {
    // Matches fuchsia.io.Transfer capacity, somewhat arbitrarily.
    const BUFFER_CAPACITY: usize = 8192;

    let mut rx = fuchsia_async::Socket::from_socket(console_in);
    let mut tx = fuchsia_async::Socket::from_socket(console_out);
    let pty_sink = pty.clone();
    let closure = async move |current_task: &CurrentTask| {
        let _result: Result<(), Error> = (async || {
            let mut buffer = vec![0u8; BUFFER_CAPACITY];
            loop {
                let bytes = rx.read(&mut buffer[..]).await?;
                if bytes == 0 {
                    return Ok(());
                }
                pty_sink.write(current_task, &mut VecInputBuffer::new(&buffer[..bytes]))?;
            }
        })()
        .await;
    };
    let req = SpawnRequestBuilder::new()
        .with_debug_name("forward-to-pty-in")
        .with_async_closure(closure)
        .build();
    kernel.kthreads.spawner().spawn_from_request(req);

    let pty_source = pty;
    let closure = move |current_task: &CurrentTask| {
        let _result: Result<(), Error> =
            fasync::LocalExecutor::default().run_singlethreaded(async {
                let mut buffer = VecOutputBuffer::new(BUFFER_CAPACITY);
                loop {
                    buffer.reset();
                    let bytes = pty_source.read(current_task, &mut buffer)?;
                    if bytes == 0 {
                        return Ok(());
                    }
                    tx.write_all(buffer.data()).await?;
                }
            });
    };
    let req = SpawnRequestBuilder::new()
        .with_debug_name("forward-to-pty-out")
        .with_sync_closure(closure)
        .build();
    kernel.kthreads.spawner().spawn_from_request(req);

    Ok(())
}

pub async fn serve_container_info(
    request_stream: fstarcontainer::InfoRequestStream,
) -> Result<(), Error> {
    request_stream
        .map_err(Error::from)
        .try_for_each_concurrent(None, |event| async {
            match event {
                fstarcontainer::InfoRequest::GetJobKoid { responder } => {
                    let koid = fuchsia_runtime::job_default()
                        .koid()
                        .unwrap_or(zx::Koid::from_raw(zx::sys::ZX_KOID_INVALID));
                    responder.send(&fstarcontainer::InfoGetJobKoidResponse {
                        koid: Some(koid.raw_koid()),
                        ..Default::default()
                    })?;
                }
                fstarcontainer::InfoRequest::_UnknownMethod { ordinal, .. } => {
                    starnix_logging::log_warn!("Unknown InfoRequest method: {}", ordinal);
                }
            }
            Ok(())
        })
        .await
}

#[derive(Default)]
struct PrimaryDisplayIdCache(std::sync::OnceLock<Option<u64>>);

async fn query_primary_display_id(kernel: &Kernel) -> Option<u64> {
    let client_end = kernel
        .connect_to_protocol_at_container_svc::<fui_comp_internal::DisplayRegistryMarker>()
        .ok()?;
    let proxy = client_end.into_proxy();
    let resp = proxy.watch_displays().await.ok()?;
    resp.displays?.into_iter().find_map(|desc| {
        if desc.is_primary.unwrap_or(false) { desc.display_id.map(|id| id.value) } else { None }
    })
}

async fn get_primary_display_id(kernel: &Kernel) -> Option<u64> {
    let cache = kernel.expando.get::<PrimaryDisplayIdCache>();
    if let Some(&cached) = cache.0.get() {
        return cached;
    }
    let primary_id = query_primary_display_id(kernel).await;
    let _ = cache.0.set(primary_id);
    primary_id
}

/// Serves `fuchsia.element.GraphicalPresenter` for the Starnix container.
///
/// Routing rules for `PresentView`:
/// - `ViewSpec.viewport_creation_token` is required; omitting it replies with
///   `PresentViewError::InvalidArgs` while keeping the stream open.
/// - `ViewSpec.display_id == None`, or `Some(id)` matching the primary hardware display ID
///   discovered via the optional container `/svc/fuchsia.ui.composition.internal.DisplayRegistry`
///   protocol, routes to `Framebuffer::present_view()` so primary-display input ownership and the
///   container's framebuffer view hierarchy stay intact.
/// - Any other explicit `ViewSpec.display_id` (a secondary display) sanitizes `ViewSpec` to
///   forward only `viewport_creation_token` and `display_id` (stripping caller-supplied
///   annotations and legacy GFX tokens, and dropping `annotation_controller`) along with
///   `view_controller_request` to the container's incoming `fuchsia.element.GraphicalPresenter`.
pub async fn serve_graphical_presenter(
    mut request_stream: felement::GraphicalPresenterRequestStream,
    kernel: &Kernel,
) -> Result<(), Error> {
    while let Some(request) = request_stream.next().await {
        match request.context("reading graphical presenter request")? {
            felement::GraphicalPresenterRequest::PresentView {
                view_spec,
                annotation_controller: _,
                view_controller_request,
                responder,
            } => {
                let Some(token) = view_spec.viewport_creation_token else {
                    let _ = responder.send(Err(felement::PresentViewError::InvalidArgs));
                    continue;
                };
                if let Some(display_id) = view_spec.display_id {
                    let primary_display_id = get_primary_display_id(kernel).await;
                    if primary_display_id != Some(display_id) {
                        // Explicit secondary target display: forward only the viewport creation
                        // token and display_id (stripping caller-supplied annotations/legacy
                        // tokens) to the container's incoming GraphicalPresenter so secondary
                        // displays attach to their own DisplayScene rather than the primary
                        // Starnix framebuffer view.
                        let sanitized_spec = felement::ViewSpec {
                            viewport_creation_token: Some(token),
                            display_id: Some(display_id),
                            ..Default::default()
                        };
                        let presenter = kernel
                            .connect_to_protocol_at_container_svc::<felement::GraphicalPresenterMarker>()
                            .map_err(|err| {
                                log_error!("Failed to connect to GraphicalPresenter: {err:?}");
                                felement::PresentViewError::InvalidArgs
                            });
                        match presenter {
                            Ok(client_end) => {
                                let proxy = client_end.into_proxy();
                                match proxy
                                    .present_view(sanitized_spec, None, view_controller_request)
                                    .await
                                {
                                    Ok(res) => {
                                        let _ = responder.send(res);
                                    }
                                    Err(err) => {
                                        log_error!(
                                            "GraphicalPresenter::PresentView forward failed: {err:?}"
                                        );
                                        let _ = responder
                                            .send(Err(felement::PresentViewError::InvalidArgs));
                                    }
                                }
                            }
                            Err(err) => {
                                let _ = responder.send(Err(err));
                            }
                        }
                        continue;
                    }
                }
                let fb = Framebuffer::get(kernel).context("getting framebuffer from kernel")?;
                fb.present_view(token);
                let _ = responder.send(Ok(()));
            }
        }
    }
    Ok(())
}

/// Serves the memory attribution provider for the Kernel ELF component.
pub fn serve_memory_attribution_provider_elfkernel(
    mut request_stream: fattribution::ProviderRequestStream,
    container: &Container,
) -> impl Future<Output = Result<(), Error>> {
    let observer = container.new_memory_attribution_observer(request_stream.control_handle());
    async move {
        while let Some(event) = request_stream.try_next().await? {
            match event {
                fattribution::ProviderRequest::Get { responder } => {
                    observer.next(responder);
                }
                fattribution::ProviderRequest::_UnknownMethod {
                    ordinal, control_handle, ..
                } => {
                    log_error!("Invalid request to AttributionProvider: {ordinal}");
                    control_handle.shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                }
            }
        }
        Ok(())
    }
}

/// Serves `fuchsia.input.injection.InputDeviceRegistry` on the given request stream
/// using the kernel's active `DirectInputManager`.
pub fn serve_input_device_registry(
    kernel: &Kernel,
    stream: finputinjection::InputDeviceRegistryRequestStream,
) {
    starnix_modules::serve_input_device_registry(kernel, stream);
}

/// Serves the memory attribution provider for the Container component.
pub fn serve_memory_attribution_provider_container(
    mut request_stream: fattribution::ProviderRequestStream,
    memory_attribution_manager: &MemoryAttributionManager,
) -> impl Future<Output = ()> + use<> {
    let observer = memory_attribution_manager.new_observer(request_stream.control_handle());
    async move {
        while let Some(event) = request_stream
            .try_next()
            .await
            .inspect_err(|err| {
                log_warn!("Error while serving container memory attribution: {:?}", err)
            })
            .ok()
            .flatten()
        {
            match event {
                fattribution::ProviderRequest::Get { responder } => {
                    observer.next(responder);
                }
                fattribution::ProviderRequest::_UnknownMethod {
                    ordinal, control_handle, ..
                } => {
                    log_error!("Invalid request to AttributionProvider: {ordinal}");
                    control_handle.shutdown_with_epitaph(zx::Status::INVALID_ARGS);
                }
            }
        }
    }
}

async fn select_first<O>(f1: impl Future<Output = O>, f2: impl Future<Output = O>) -> O {
    let f1 = f1.fuse();
    let f2 = f2.fuse();
    pin_mut!(f1, f2);
    select! {
        f1 = f1 => f1,
        f2 = f2 => f2,
    }
}

/// Serve the LutexController protocol.
pub async fn serve_lutex_controller(
    request_stream: fbinder::LutexControllerRequestStream,
    current_task: &CurrentTask,
) -> Result<(), Error> {
    let kernel = current_task.kernel();
    request_stream
        .map_err(Error::from)
        .try_for_each_concurrent(None, |event| async move {
            match event {
                fbinder::LutexControllerRequest::WaitBitset { payload, responder } => {
                    let deadline_and_receiver = (|| {
                        let vmo = payload.vmo.ok_or_else(|| errno!(EINVAL))?;
                        let offset = payload.offset.ok_or_else(|| errno!(EINVAL))?;
                        let value = payload.value.ok_or_else(|| errno!(EINVAL))?;
                        let mask = payload.mask.unwrap_or(u32::MAX);
                        let deadline = payload.deadline.map(zx::MonotonicInstant::from_nanos);
                        kernel
                            .shared_futexes
                            .external_wait(vmo.into(), offset, value, mask)
                            .map(|(event, receiver)| (deadline, event, receiver))
                    })();
                    let result = match deadline_and_receiver {
                        Ok((deadline, event, receiver)) => {
                            // We construct a specific `wait_fut` to explicitly bind the lifecycle
                            // of the `event` to the duration of this wait operation. If the FIDL
                            // client disconnects (or the future is otherwise dropped/cancelled),
                            // the `event` is immediately dropped. This zeros the strong reference
                            // count on the `InterruptibleEvent`, signaling to the `FutexTable`
                            // that this external waiter is now stale and should be garbage
                            // collected on its next cleanup pass.
                            let wait_fut = async move {
                                let _event = event;
                                let receiver = receiver.map_err(|_| errno!(EINTR));
                                if let Some(deadline) = deadline {
                                    let timer =
                                        fasync::Timer::new(deadline).map(|_| error!(ETIMEDOUT));
                                    select_first(timer, receiver).await
                                } else {
                                    receiver.await
                                }
                            };
                            wait_fut.await
                        }
                        Err(e) => Err(e),
                    };
                    let result = result.map_err(|e: Errno| {
                        fposix::Errno::from_primitive(e.code.error_code() as i32)
                            .unwrap_or(fposix::Errno::Einval)
                    });
                    responder
                        .send(result)
                        .context("Unable to send LutexControllerRequest::WaitBitset response")?;
                }
                fbinder::LutexControllerRequest::WakeBitset { payload, responder } => {
                    let result = (|| {
                        let vmo = payload.vmo.ok_or_else(|| errno!(EINVAL))?;
                        let offset = payload.offset.ok_or_else(|| errno!(EINVAL))?;
                        let count = payload.count.ok_or_else(|| errno!(EINVAL))?;
                        let mask = payload.mask.unwrap_or(u32::MAX);
                        kernel.shared_futexes.external_wake(
                            vmo.into(),
                            offset,
                            count as usize,
                            mask,
                        )
                    })();
                    let result = result
                        .map(|count| fbinder::WakeResponse {
                            count: Some(count as u64),
                            ..fbinder::WakeResponse::default()
                        })
                        .map_err(|e: Errno| {
                            fposix::Errno::from_primitive(e.code.error_code() as i32)
                                .unwrap_or(fposix::Errno::Einval)
                        });
                    responder
                        .send(result)
                        .context("Unable to send LutexControllerRequest::WakeBitset response")?;
                }
                fbinder::LutexControllerRequest::CmpRequeue { payload, responder } => {
                    let result = (|| {
                        let first_vmo = payload.first_vmo.ok_or_else(|| errno!(EINVAL))?;
                        let first_offset = payload.first_offset.ok_or_else(|| errno!(EINVAL))?;
                        let second_vmo = payload.second_vmo;
                        let second_offset = payload.second_offset.ok_or_else(|| errno!(EINVAL))?;
                        let wake_count = payload.wake_count.ok_or_else(|| errno!(EINVAL))?;
                        let requeue_count = payload.requeue_count.ok_or_else(|| errno!(EINVAL))?;
                        let cmp_val = payload.cmp_val;
                        kernel.shared_futexes.external_requeue(
                            first_vmo.into(),
                            first_offset,
                            second_vmo.map(Into::into),
                            second_offset,
                            wake_count as usize,
                            requeue_count as usize,
                            cmp_val,
                        )
                    })();
                    let result = result
                        .map(|count| fbinder::CmpRequeueResponse {
                            count: Some(count as u64),
                            ..fbinder::CmpRequeueResponse::default()
                        })
                        .map_err(|e: Errno| {
                            fposix::Errno::from_primitive(e.code.error_code() as i32)
                                .unwrap_or(fposix::Errno::Einval)
                        });
                    responder
                        .send(result)
                        .context("Unable to send LutexControllerRequest::Requeue response")?;
                }
                fbinder::LutexControllerRequest::_UnknownMethod { ordinal, .. } => {
                    log_warn!("Unknown LutexController ordinal: {}", ordinal);
                }
            }
            Ok(())
        })
        .await
        .context("failed fbinder::LutexController request")
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl::endpoints::Proxy as _;
    use fidl_fuchsia_posix as fposix;
    use starnix_core::task::container_namespace::ContainerNamespace;
    use starnix_core::testing::*;
    use vfs::directory::helper::DirectlyMutable;
    use zx;

    #[fuchsia::test]
    async fn lutex_controller_test() {
        spawn_kernel_and_run(async |current_task| {
            let (sender, receiver) = oneshot::channel::<()>();
            current_task.kernel.kthreads.spawn_future(
                {
                    let kernel = current_task.kernel.clone();
                    move || async move {
                        let (lutex_controller, stream) = fidl::endpoints::create_proxy_and_stream::<
                            fbinder::LutexControllerMarker,
                        >();

                        // Spawn the server
                        let server_fut =
                            serve_lutex_controller(stream, kernel.kthreads.system_task());

                        let client_fut = async move {
                            const VMO_SIZE: usize = 4 * 1024;
                            let vmo = zx::Vmo::create(VMO_SIZE as u64).expect("Vmo::create");
                            // Wait on an incorrect value.
                            let wait = lutex_controller
                                .wait_bitset(fbinder::WaitBitsetRequest {
                                    vmo: Some(
                                        vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .expect("duplicate vmo"),
                                    ),
                                    offset: Some(0),
                                    value: Some(1),
                                    ..Default::default()
                                })
                                .await
                                .expect("got_answer");
                            assert_matches!(wait, Err(fposix::Errno::Eagain));

                            // Wait with a timeout
                            let wait = lutex_controller
                                .wait_bitset(fbinder::WaitBitsetRequest {
                                    vmo: Some(
                                        vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .expect("duplicate vmo"),
                                    ),
                                    offset: Some(0),
                                    value: Some(0),
                                    deadline: Some(0),
                                    ..Default::default()
                                })
                                .await
                                .expect("got_answer");
                            assert_matches!(wait, Err(fposix::Errno::Etimedout));

                            let mut wait = Box::pin(
                                lutex_controller.wait_bitset(fbinder::WaitBitsetRequest {
                                    vmo: Some(
                                        vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .expect("duplicate vmo"),
                                    ),
                                    offset: Some(0),
                                    value: Some(0),
                                    deadline: None,
                                    ..Default::default()
                                }),
                            );
                            // The wait is correct, the future should stay pending until a wake.
                            assert!(futures::poll!(&mut wait).is_pending());

                            let waken_up: fbinder::WakeResponse = lutex_controller
                                .wake_bitset(fbinder::WakeBitsetRequest {
                                    vmo: Some(
                                        vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                            .expect("duplicate vmo"),
                                    ),
                                    offset: Some(0),
                                    count: Some(1),
                                    mask: None,
                                    ..Default::default()
                                })
                                .await
                                .expect("wake_answer")
                                .expect("wake_response");
                            assert_eq!(waken_up.count, Some(1));

                            // The wait should now return.
                            assert!(wait.await.expect("await_answer").is_ok());

                            // test cmp_requeue
                            {
                                let vmo2 = zx::Vmo::create(VMO_SIZE as u64).expect("Vmo::create");
                                let mut wait1 = Box::pin(
                                    lutex_controller.wait_bitset(fbinder::WaitBitsetRequest {
                                        vmo: Some(
                                            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                .expect("duplicate vmo"),
                                        ),
                                        offset: Some(4),
                                        value: Some(0),
                                        deadline: None,
                                        ..Default::default()
                                    }),
                                );
                                let mut wait2 = Box::pin(
                                    lutex_controller.wait_bitset(fbinder::WaitBitsetRequest {
                                        vmo: Some(
                                            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                .expect("duplicate vmo"),
                                        ),
                                        offset: Some(4),
                                        value: Some(0),
                                        deadline: None,
                                        ..Default::default()
                                    }),
                                );
                                let cmp_requeue_response = lutex_controller
                                    .cmp_requeue(fbinder::CmpRequeueRequest {
                                        first_vmo: Some(
                                            vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                .expect("duplicate vmo"),
                                        ),
                                        first_offset: Some(4),
                                        second_vmo: Some(
                                            vmo2.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                .expect("duplicate vmo"),
                                        ),
                                        second_offset: Some(8),
                                        wake_count: Some(1),
                                        requeue_count: Some(1),
                                        cmp_val: Some(0xBAD),
                                        ..Default::default()
                                    })
                                    .await
                                    .expect("got_answer")
                                    .unwrap_err();
                                // 0xBAD is not 0x0, so EAGAIN expected
                                assert_matches!(cmp_requeue_response, fposix::Errno::Eagain);
                                let cmp_requeue_response2: fbinder::CmpRequeueResponse =
                                    lutex_controller
                                        .cmp_requeue(fbinder::CmpRequeueRequest {
                                            first_vmo: Some(
                                                vmo.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                    .expect("duplicate vmo"),
                                            ),
                                            first_offset: Some(4),
                                            second_vmo: Some(
                                                vmo2.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                    .expect("duplicate vmo"),
                                            ),
                                            second_offset: Some(8),
                                            wake_count: Some(1),
                                            requeue_count: Some(1),
                                            cmp_val: Some(0x0),
                                            ..Default::default()
                                        })
                                        .await
                                        .expect("got_answer")
                                        .expect("got_response");
                                // 1 woken, 1 re-queued
                                assert_matches!(cmp_requeue_response2.count, Some(2));
                                // give wait1 and wait2 a chance to complete; we don't rely on this
                                // being long enough however
                                fasync::Timer::new(
                                    fasync::MonotonicDuration::from_millis(100).after_now(),
                                )
                                .await;
                                let mut still_pending_count: u32 = 0;
                                // Up to one of wait1 and wait2 can be completed by this point, so at
                                // least one must still be pending.
                                let wait1_poll = futures::poll!(&mut wait1);
                                if wait1_poll.is_pending() {
                                    still_pending_count += 1;
                                }
                                let wait2_poll = futures::poll!(&mut wait2);
                                if wait2_poll.is_pending() {
                                    still_pending_count += 1;
                                }
                                assert!(still_pending_count >= 1);
                                // at this point exactly one of wait1 or wait2 will remain pending until
                                // we wake it via vmo2 - we don't know which of wait1 or wait2 we're
                                // waking here (which is fine)
                                let vmo2_wake_response: fbinder::WakeResponse = lutex_controller
                                    .wake_bitset(fbinder::WakeBitsetRequest {
                                        vmo: Some(
                                            vmo2.duplicate_handle(zx::Rights::SAME_RIGHTS)
                                                .expect("duplicate vmo"),
                                        ),
                                        offset: Some(8),
                                        count: Some(1),
                                        mask: None,
                                        ..Default::default()
                                    })
                                    .await
                                    .expect("wake_answer")
                                    .expect("wake_response");
                                assert_eq!(vmo2_wake_response.count, Some(1));
                                // Now we know that both wait1 and wait2 are unblocked, so we can
                                // wait on both of them.
                                if wait1_poll.is_pending() {
                                    assert!(wait1.await.expect("await_answer").is_ok());
                                }
                                if wait2_poll.is_pending() {
                                    assert!(wait2.await.expect("await_answer").is_ok());
                                }
                            }
                        };

                        let (server_res, _) = futures::join!(server_fut, client_fut);
                        server_res.expect("server failed");
                        let _ = sender.send(());
                    }
                },
                "lutex_controller_test",
            );
            receiver.await.expect("test failed");
        })
        .await;
    }

    #[fuchsia::test]
    async fn container_info_test() {
        let (info_proxy, stream) =
            fidl::endpoints::create_proxy_and_stream::<fstarcontainer::InfoMarker>();

        let server_fut = serve_container_info(stream);
        let client_fut = async move {
            let response = info_proxy.get_job_koid().await.expect("get_job_koid failed");
            let expected_koid = fuchsia_runtime::job_default()
                .koid()
                .unwrap_or(zx::Koid::from_raw(zx::sys::ZX_KOID_INVALID));
            assert_eq!(response.koid, Some(expected_koid.raw_koid()));
            assert_ne!(response.koid, Some(zx::sys::ZX_KOID_INVALID));
            drop(info_proxy);
        };

        let (server_res, ()) = futures::join!(server_fut, client_fut);
        server_res.expect("server failed");
    }

    #[fuchsia::test]
    async fn expose_root_test() {
        spawn_kernel_and_run(async |current_task| {
            let (root_proxy, root_server) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            expose_root(current_task, root_server).expect("expose_root");

            let flags = root_proxy
                .get_flags()
                .await
                .expect("get_flags fidl")
                .map_err(zx::Status::err_from_raw)
                .expect("get_flags");
            assert!(
                flags.contains(
                    fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE
                ),
                "expected writable directory flags from expose_root, got {flags:?}"
            );

            let (file_proxy, file_server) = fidl::endpoints::create_proxy::<fio::FileMarker>();
            root_proxy
                .open(
                    "expose_root_test_file",
                    fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FLAG_MUST_CREATE
                        | fio::Flags::PROTOCOL_FILE,
                    &fio::Options::default(),
                    file_server.into_channel(),
                )
                .expect("open file fidl");
            let written = file_proxy
                .write(b"ok")
                .await
                .expect("write fidl")
                .map_err(zx::Status::err_from_raw)
                .expect("write file");
            assert_eq!(written, 2);

            let (cloned_proxy, cloned_server) =
                fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
            root_proxy.clone(cloned_server.into_channel().into()).expect("clone root fidl");
            let cloned_flags = cloned_proxy
                .get_flags()
                .await
                .expect("cloned get_flags fidl")
                .map_err(zx::Status::err_from_raw)
                .expect("cloned get_flags");
            assert!(
                cloned_flags.contains(
                    fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::PERM_WRITABLE
                ),
                "expected cloned expose_root to preserve writable directory flags, got {cloned_flags:?}"
            );

            let reopened = current_task
                .open_file("/expose_root_test_file".into(), OpenFlags::RDONLY)
                .expect("reopen created file via Starnix VFS");
            let mut buf = VecOutputBuffer::new(16);
            assert_eq!(reopened.read(current_task, &mut buf).expect("read reopened"), 2);
            assert_eq!(buf.data(), b"ok");
            drop(reopened);
            let _ = file_proxy.close().await;
            let _ = cloned_proxy.close().await;
            let _ = root_proxy.close().await;
        })
        .await;
    }

    #[derive(Debug)]
    struct RecordedPresentView {
        viewport_token_koid: Option<zx::Koid>,
        display_id: Option<u64>,
        has_annotations: bool,
        has_view_holder_token: bool,
        has_view_ref: bool,
        has_annotation_controller: bool,
        view_controller_koid: Option<zx::Koid>,
    }

    enum MockPresenterAction {
        Respond(Result<(), felement::PresentViewError>),
        DropWithoutReplying,
    }

    fn make_mock_svc_namespace(
        presenter_actions: Option<Vec<MockPresenterAction>>,
        display_registry_displays: Option<Vec<fui_comp_internal::DisplayDescriptor>>,
    ) -> (
        ContainerNamespace,
        vfs::ExecutionScope,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        std::sync::Arc<futures::lock::Mutex<Vec<RecordedPresentView>>>,
    ) {
        use fidl::endpoints::DiscoverableProtocolMarker;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let call_count = Arc::new(AtomicUsize::new(0));
        let recorded = Arc::new(futures::lock::Mutex::new(Vec::new()));
        let svc_dir = vfs::directory::immutable::simple();

        if let Some(actions) = presenter_actions {
            let actions =
                Arc::new(futures::lock::Mutex::new(std::collections::VecDeque::from(actions)));
            let call_count_for_svc = Arc::clone(&call_count);
            let recorded_for_svc = Arc::clone(&recorded);
            svc_dir
                .add_entry(
                    felement::GraphicalPresenterMarker::PROTOCOL_NAME,
                    vfs::service::host(
                        move |mut stream: felement::GraphicalPresenterRequestStream| {
                            let actions = Arc::clone(&actions);
                            let call_count = Arc::clone(&call_count_for_svc);
                            let recorded = Arc::clone(&recorded_for_svc);
                            async move {
                                while let Ok(Some(req)) = stream.try_next().await {
                                    let felement::GraphicalPresenterRequest::PresentView {
                                        view_spec,
                                        annotation_controller,
                                        view_controller_request,
                                        responder,
                                    } = req;
                                    call_count.fetch_add(1, Ordering::SeqCst);
                                    let vc_koid = view_controller_request
                                        .as_ref()
                                        .and_then(|s| s.channel().koid().ok());
                                    recorded.lock().await.push(RecordedPresentView {
                                        viewport_token_koid: view_spec
                                            .viewport_creation_token
                                            .as_ref()
                                            .and_then(|t| t.value.koid().ok()),
                                        display_id: view_spec.display_id,
                                        has_annotations: view_spec.annotations.is_some(),
                                        has_view_holder_token: view_spec
                                            .view_holder_token
                                            .is_some(),
                                        has_view_ref: view_spec.view_ref.is_some(),
                                        has_annotation_controller: annotation_controller.is_some(),
                                        view_controller_koid: vc_koid,
                                    });
                                    let action = actions
                                        .lock()
                                        .await
                                        .pop_front()
                                        .unwrap_or(MockPresenterAction::Respond(Ok(())));
                                    match action {
                                        MockPresenterAction::Respond(res) => {
                                            if res.is_ok()
                                                && let Some(vc_server) = view_controller_request
                                            {
                                                let vc_stream = vc_server.into_stream();
                                                let _ =
                                                    vc_stream.control_handle().send_on_presented();
                                            }
                                            let _ = responder.send(res);
                                        }
                                        MockPresenterAction::DropWithoutReplying => {
                                            drop(responder);
                                        }
                                    }
                                }
                            }
                        },
                    ),
                )
                .expect("add GraphicalPresenter entry");
        }

        if let Some(displays) = display_registry_displays {
            svc_dir
                .add_entry(
                    fui_comp_internal::DisplayRegistryMarker::PROTOCOL_NAME,
                    vfs::service::host(
                        move |mut stream: fui_comp_internal::DisplayRegistryRequestStream| {
                            let displays = displays.clone();
                            async move {
                                while let Ok(Some(req)) = stream.try_next().await {
                                    if let fui_comp_internal::DisplayRegistryRequest::WatchDisplays {
                                        responder,
                                    } = req
                                    {
                                        let _ = responder.send(
                                            &fui_comp_internal::DisplayRegistryWatchDisplaysResponse {
                                                displays: Some(displays.clone()),
                                                ..Default::default()
                                            },
                                        );
                                    }
                                }
                            }
                        },
                    ),
                )
                .expect("add DisplayRegistry entry");
        }

        let scope = vfs::ExecutionScope::new();
        let svc_proxy = vfs::directory::serve_read_only(svc_dir, scope.clone());
        let ns = ContainerNamespace::from(vec![frunner::ComponentNamespaceEntry {
            path: Some("/svc".to_string()),
            directory: Some(svc_proxy.into_client_end().expect("svc client_end")),
            ..Default::default()
        }]);
        (ns, scope, call_count, recorded)
    }

    #[fuchsia::test]
    async fn graphical_presenter_forwards_secondary_display_sanitized() {
        use fidl_fuchsia_ui_views as fuiviews;
        use std::sync::atomic::Ordering;

        let (ns, scope, call_count, recorded) = make_mock_svc_namespace(
            Some(vec![
                MockPresenterAction::Respond(Ok(())),
                MockPresenterAction::Respond(Err(felement::PresentViewError::InvalidArgs)),
            ]),
            None,
        );

        let recorded_clone = std::sync::Arc::clone(&recorded);
        let call_count_clone = std::sync::Arc::clone(&call_count);
        spawn_kernel_with_namespace_and_run(ns, async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                // First request: explicit display_id=2 with caller-supplied annotations, legacy
                // tokens, annotation_controller, and view_controller_request.
                let (token_client, _token_peer) = zx::Channel::create();
                let expected_token_koid = token_client.koid().unwrap();
                let (vh_ep, _vh_peer) = zx::EventPair::create();
                let (vr_ep, _vr_peer) = zx::EventPair::create();
                let (ac_client, _ac_server) =
                    fidl::endpoints::create_endpoints::<felement::AnnotationControllerMarker>();
                let (vc_proxy, vc_server) =
                    fidl::endpoints::create_proxy::<felement::ViewControllerMarker>();
                let expected_vc_server_koid = vc_server.channel().koid().unwrap();

                let spec1 = felement::ViewSpec {
                    viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                        value: token_client,
                    }),
                    view_holder_token: Some(fuiviews::ViewHolderToken { value: vh_ep }),
                    view_ref: Some(fuiviews::ViewRef { reference: vr_ep }),
                    annotations: Some(vec![felement::Annotation {
                        key: felement::AnnotationKey {
                            namespace: "test".to_string(),
                            value: "k".to_string(),
                        },
                        value: felement::AnnotationValue::Text("v".to_string()),
                    }]),
                    display_id: Some(2),
                    ..Default::default()
                };
                let res1 = proxy
                    .present_view(spec1, Some(ac_client), Some(vc_server))
                    .await
                    .expect("fidl call 1");
                assert_eq!(res1, Ok(()));
                let mut vc_events = vc_proxy.take_event_stream();
                assert_matches!(
                    vc_events.next().await,
                    Some(Ok(felement::ViewControllerEvent::OnPresented {}))
                );

                // Second request: upstream returns InvalidArgs, view_controller_request is None,
                // stream stays open.
                let (token2_client, _token2_peer) = zx::Channel::create();
                let expected_token2_koid = token2_client.koid().unwrap();
                let spec2 = felement::ViewSpec {
                    viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                        value: token2_client,
                    }),
                    display_id: Some(2),
                    ..Default::default()
                };
                let res2 = proxy.present_view(spec2, None, None).await.expect("fidl call 2");
                assert_eq!(res2, Err(felement::PresentViewError::InvalidArgs));

                drop(proxy);
                (expected_token_koid, expected_vc_server_koid, expected_token2_koid)
            };

            let (server_res, (koid1, vc_koid1, koid2)) = futures::join!(server_fut, client_fut);
            server_res.expect("serve_graphical_presenter should return Ok(())");
            assert_eq!(call_count_clone.load(Ordering::SeqCst), 2);

            let recs = recorded_clone.lock().await;
            assert_eq!(recs.len(), 2);
            assert_eq!(recs[0].viewport_token_koid, Some(koid1));
            assert_eq!(recs[0].display_id, Some(2));
            assert!(!recs[0].has_annotations);
            assert!(!recs[0].has_view_holder_token);
            assert!(!recs[0].has_view_ref);
            assert!(!recs[0].has_annotation_controller);
            assert_eq!(recs[0].view_controller_koid, Some(vc_koid1));

            assert_eq!(recs[1].viewport_token_koid, Some(koid2));
            assert_eq!(recs[1].display_id, Some(2));
            assert_eq!(recs[1].view_controller_koid, None);
        })
        .await;

        scope.shutdown();
        scope.wait().await;
    }

    #[fuchsia::test]
    async fn graphical_presenter_rejects_missing_viewport_creation_token() {
        use std::sync::atomic::Ordering;

        let (ns, scope, call_count, _recorded) =
            make_mock_svc_namespace(Some(vec![MockPresenterAction::Respond(Ok(()))]), None);
        let call_count_clone = std::sync::Arc::clone(&call_count);

        spawn_kernel_with_namespace_and_run(ns, async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                let res_secondary = proxy
                    .present_view(
                        felement::ViewSpec { display_id: Some(2), ..Default::default() },
                        None,
                        None,
                    )
                    .await
                    .expect("fidl call secondary");
                assert_eq!(res_secondary, Err(felement::PresentViewError::InvalidArgs));

                let res_none = proxy
                    .present_view(felement::ViewSpec::default(), None, None)
                    .await
                    .expect("fidl call none");
                assert_eq!(res_none, Err(felement::PresentViewError::InvalidArgs));

                drop(proxy);
            };
            let (server_res, ()) = futures::join!(server_fut, client_fut);
            server_res.expect("serve_graphical_presenter should stay open and return Ok(())");
            assert_eq!(call_count_clone.load(Ordering::SeqCst), 0);
        })
        .await;

        scope.shutdown();
        scope.wait().await;
    }

    #[fuchsia::test]
    async fn graphical_presenter_handles_connect_and_transport_errors() {
        use fidl_fuchsia_ui_views as fuiviews;

        // 1. No /svc namespace entry.
        spawn_kernel_with_namespace_and_run(ContainerNamespace::new(), async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                for _ in 0..2 {
                    let (token, _peer) = zx::Channel::create();
                    let res = proxy
                        .present_view(
                            felement::ViewSpec {
                                viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                    value: token,
                                }),
                                display_id: Some(2),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .await
                        .expect("fidl reply");
                    assert_eq!(res, Err(felement::PresentViewError::InvalidArgs));
                }
                drop(proxy);
            };
            let (server_res, ()) = futures::join!(server_fut, client_fut);
            server_res.expect("no /svc should keep stream open and return Ok(())");
        })
        .await;

        // 2. Empty /svc directory (no GraphicalPresenter protocol).
        let (ns_empty, scope_empty, _, _) = make_mock_svc_namespace(None, None);
        spawn_kernel_with_namespace_and_run(ns_empty, async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                for _ in 0..2 {
                    let (token, _peer) = zx::Channel::create();
                    let res = proxy
                        .present_view(
                            felement::ViewSpec {
                                viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                    value: token,
                                }),
                                display_id: Some(2),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .await
                        .expect("fidl reply");
                    assert_eq!(res, Err(felement::PresentViewError::InvalidArgs));
                }
                drop(proxy);
            };
            let (server_res, ()) = futures::join!(server_fut, client_fut);
            server_res.expect("empty /svc should keep stream open and return Ok(())");
        })
        .await;
        scope_empty.shutdown();
        scope_empty.wait().await;

        // 3. Mock drops first request without replying, then replies Ok(()) on follow-up.
        let (ns_drop, scope_drop, _, _) = make_mock_svc_namespace(
            Some(vec![
                MockPresenterAction::DropWithoutReplying,
                MockPresenterAction::Respond(Ok(())),
            ]),
            None,
        );
        spawn_kernel_with_namespace_and_run(ns_drop, async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                let (token1, _peer1) = zx::Channel::create();
                let res1 = proxy
                    .present_view(
                        felement::ViewSpec {
                            viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                value: token1,
                            }),
                            display_id: Some(2),
                            ..Default::default()
                        },
                        None,
                        None,
                    )
                    .await
                    .expect("fidl reply 1");
                assert_eq!(res1, Err(felement::PresentViewError::InvalidArgs));

                let (token2, _peer2) = zx::Channel::create();
                let res2 = proxy
                    .present_view(
                        felement::ViewSpec {
                            viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                value: token2,
                            }),
                            display_id: Some(2),
                            ..Default::default()
                        },
                        None,
                        None,
                    )
                    .await
                    .expect("fidl reply 2");
                assert_eq!(res2, Ok(()));
                drop(proxy);
            };
            let (server_res, ()) = futures::join!(server_fut, client_fut);
            server_res.expect("transport error should keep stream open and return Ok(())");
        })
        .await;
        scope_drop.shutdown();
        scope_drop.wait().await;
    }

    #[fuchsia::test]
    async fn graphical_presenter_routes_none_and_primary_display_id_to_framebuffer() {
        use fidl_fuchsia_hardware_display_types::DisplayId;
        use fidl_fuchsia_ui_views as fuiviews;
        use std::sync::atomic::Ordering;

        // Without Framebuffer::device_init(), display_id: None returns Err without calling mock.
        let (ns_no_fb, scope_no_fb, call_count_no_fb, _) =
            make_mock_svc_namespace(Some(vec![MockPresenterAction::Respond(Ok(()))]), None);
        let call_count_no_fb_clone = std::sync::Arc::clone(&call_count_no_fb);
        spawn_kernel_with_namespace_and_run(ns_no_fb, async move |current_task| {
            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                let (token, _peer) = zx::Channel::create();
                let _ = proxy
                    .present_view(
                        felement::ViewSpec {
                            viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                value: token,
                            }),
                            ..Default::default()
                        },
                        None,
                        None,
                    )
                    .await;
                drop(proxy);
            };
            let (server_res, ()) = futures::join!(server_fut, client_fut);
            assert!(server_res.is_err(), "expected Err when Framebuffer is uninitialized");
            assert_eq!(call_count_no_fb_clone.load(Ordering::SeqCst), 0);
        })
        .await;
        scope_no_fb.shutdown();
        scope_no_fb.wait().await;

        // With Framebuffer::device_init() and DisplayRegistry reporting primary=1, secondary=2:
        // - display_id: None routes to Framebuffer without calling mock upstream;
        // - display_id: Some(1) (primary) routes to Framebuffer without calling mock upstream;
        // - display_id: Some(2) (secondary) forwards to mock upstream.
        let displays = vec![
            fui_comp_internal::DisplayDescriptor {
                display_id: Some(DisplayId { value: 1 }),
                is_primary: Some(true),
                ..Default::default()
            },
            fui_comp_internal::DisplayDescriptor {
                display_id: Some(DisplayId { value: 2 }),
                is_primary: Some(false),
                ..Default::default()
            },
        ];
        let (ns, scope, call_count, recorded) = make_mock_svc_namespace(
            Some(vec![MockPresenterAction::Respond(Ok(()))]),
            Some(displays),
        );
        let call_count_clone = std::sync::Arc::clone(&call_count);
        let recorded_clone = std::sync::Arc::clone(&recorded);
        spawn_kernel_with_namespace_and_run(ns, async move |current_task| {
            Framebuffer::device_init(current_task.kernel(), &[], false, String::new())
                .expect("Framebuffer::device_init");

            let (proxy, stream) =
                fidl::endpoints::create_proxy_and_stream::<felement::GraphicalPresenterMarker>();
            let server_fut = serve_graphical_presenter(stream, current_task.kernel());
            let client_fut = async move {
                let (token_none, _p1) = zx::Channel::create();
                assert_eq!(
                    proxy
                        .present_view(
                            felement::ViewSpec {
                                viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                    value: token_none,
                                }),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .await
                        .expect("fidl none"),
                    Ok(())
                );

                let (token_primary, _p2) = zx::Channel::create();
                assert_eq!(
                    proxy
                        .present_view(
                            felement::ViewSpec {
                                viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                    value: token_primary,
                                }),
                                display_id: Some(1),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .await
                        .expect("fidl primary"),
                    Ok(())
                );

                let (token_secondary, _p3) = zx::Channel::create();
                let secondary_koid = token_secondary.koid().unwrap();
                assert_eq!(
                    proxy
                        .present_view(
                            felement::ViewSpec {
                                viewport_creation_token: Some(fuiviews::ViewportCreationToken {
                                    value: token_secondary,
                                }),
                                display_id: Some(2),
                                ..Default::default()
                            },
                            None,
                            None,
                        )
                        .await
                        .expect("fidl secondary"),
                    Ok(())
                );

                drop(proxy);
                secondary_koid
            };

            let (server_res, secondary_koid) = futures::join!(server_fut, client_fut);
            server_res.expect("serve_graphical_presenter should return Ok(())");
            assert_eq!(call_count_clone.load(Ordering::SeqCst), 1);
            let recs = recorded_clone.lock().await;
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0].display_id, Some(2));
            assert_eq!(recs[0].viewport_token_koid, Some(secondary_koid));
        })
        .await;
        scope.shutdown();
        scope.wait().await;
    }
}
