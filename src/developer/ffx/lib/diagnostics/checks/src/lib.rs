// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use addr::TargetAddr;
use discovery::{TargetHandle, TargetState};
use ffx_config::EnvironmentContext;
use ffx_diagnostics::{Check, CheckExt, Notifier};
use ffx_target::connection::ConnectionError;
use ffx_target::{Connection, TransportConnector};
use fuchsia_async::TimeoutExt;
use safe_string::TermSafe;
use std::cmp::Ordering;
use std::time::Duration;
use termio::Colors;

mod check_fastboot;
mod check_target_specifier;
mod connect_rcs;
mod connect_ssh;
mod connect_transport;
mod discovery_stream;
mod resolve_target;
mod verify_ssh_keys;

pub use discovery_stream::{DiagnosticsResolver, NotifierMessage, SingleTargetResolver};

use check_fastboot::check_fastboot_device;
use check_target_specifier::GetTargetSpecifier;
use connect_rcs::{ConnectRemoteControlProxy, RcsTransport};
use connect_ssh::{ConnectSsh, DefaultSshConnectorProvider};
use connect_transport::{ConnectTransport, DefaultTransportConnectorProvider, DirectTransport};
use resolve_target::ResolveTarget;
use verify_ssh_keys::{DefaultKeyVerifier, VerifySshKeys};

const DEFAULT_PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) fn colors_for_context(ctx: &EnvironmentContext) -> Colors {
    if ctx.is_strict() { Colors::disabled() } else { Colors::current() }
}

pub(crate) fn is_missing_or_strict_ignored_config_err(err: &ffx_config::api::ConfigError) -> bool {
    matches!(
        err,
        ffx_config::api::ConfigError::KeyNotFound
            | ffx_config::api::ConfigError::NoValueSet(_)
            | ffx_config::api::ConfigError::BadValue { .. }
    )
}

pub async fn ffx_diagnostics_analytics<N>(notifier: &mut N) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    if ffx_diagnostics_analytics::is_analytics_enabled().await {
        notifier.info("Analytics enabled.")?;
    } else {
        notifier.info("Analytics NOT enabled. Skipping.")?;
    }
    Ok(())
}

pub async fn run_diagnostics_with_handle<N>(
    env_context: &EnvironmentContext,
    target_handle: TargetHandle,
    notifier: &mut N,
    product_timeout: Duration,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    ffx_diagnostics_analytics(notifier).await?;
    run_diagnostics_with_handle_inner(env_context, target_handle, notifier, product_timeout).await
}

pub async fn run_diagnostics<N>(
    env: &EnvironmentContext,
    notifier: &mut N,
    product_timeout: Duration,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    ffx_diagnostics_analytics(notifier).await?;
    let (target, notifier) = GetTargetSpecifier::new(&env)
        .check_with_notifier((), notifier)
        .and_then_check(ResolveTarget::<N>::new(&env))
        .await?;
    run_diagnostics_with_handle_inner(&env, target, notifier, product_timeout).await?;
    Ok(())
}

/// Runs host diagnostics against the default target and appends the formatted output to `error`.
pub async fn format_error_with_diagnostics(
    env: &EnvironmentContext,
    product_timeout: Duration,
    error: impl std::fmt::Display,
) -> String {
    let mut notifier = ffx_diagnostics::StringNotifier::new();
    if let Err(e) = Box::pin(run_diagnostics(env, &mut notifier, product_timeout)).await {
        notifier.on_error(format!("{e}")).expect("StringNotifier::on_error is infallible");
    }
    let diagnostics: String = notifier.into();
    format!("{error}\nDiagnostics:{diagnostics}")
}

/// Helper function so that both `run_diagnostics_with_handle` and `run_diagnostics`, as top level
/// functions, can invoke `ffx_diagnostics_analytics` exactly once.
async fn run_diagnostics_with_handle_inner<N>(
    env_context: &EnvironmentContext,
    target_handle: TargetHandle,
    notifier: &mut N,
    product_timeout: Duration,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    match target_handle.state {
        TargetState::Product { .. } => {
            check_product_device(env_context, notifier, target_handle, product_timeout).await?
        }
        TargetState::Fastboot(_) => {
            check_fastboot_device(env_context, notifier, target_handle).await?
        }
        TargetState::Unknown => {
            fho::return_user_error!("Device is in an unknown state. No way to check status.")
        }
        TargetState::Zedboot => {
            fho::return_user_error!("Zedboot is not currently supported for this command.")
        }
    }
    notifier.on_success("All checks passed.")?;
    Ok(())
}

#[derive(thiserror::Error, Debug)]
#[error("Failed to emit status notification: {0}")]
pub(crate) struct NotifyError(pub String);

pub(crate) fn format_timeout_secs(timeout: Duration) -> String {
    let secs = timeout.as_secs_f64();
    if secs.fract() == 0.0 { format!("{}", secs as u64) } else { format!("{secs:.1}") }
}

pub(crate) fn read_proxy_connect_timeout<N: Notifier>(
    ctx: &EnvironmentContext,
    transport_label: &'static str,
    notifier: &mut N,
) -> Result<Duration, NotifyError> {
    let timeout = match ctx.get::<Option<f64>, _>(ffx_config::keys::PROXY_TIMEOUT) {
        Ok(Some(secs)) if secs == 0.0 => {
            notifier
                .info(format!("{transport_label} connect timeout is disabled (0 seconds)."))
                .map_err(|err| NotifyError(err.to_string()))?;
            Duration::ZERO
        }
        Ok(Some(secs)) if secs.is_finite() && secs > 0.0 => {
            let dur = Duration::from_secs_f64(secs);
            notifier
                .info(format!(
                    "Using configured {transport_label} connect timeout of {} seconds.",
                    format_timeout_secs(dur)
                ))
                .map_err(|err| NotifyError(err.to_string()))?;
            dur
        }
        Ok(_) => {
            notifier
                .info(format!(
                    "No {transport_label} connect timeout configured; using default of {} seconds.",
                    DEFAULT_PROXY_CONNECT_TIMEOUT.as_secs()
                ))
                .map_err(|err| NotifyError(err.to_string()))?;
            DEFAULT_PROXY_CONNECT_TIMEOUT
        }
        Err(err) => {
            log::warn!(
                "Failed to read '{}': {err}. Using default timeout of {} seconds.",
                ffx_config::keys::PROXY_TIMEOUT,
                DEFAULT_PROXY_CONNECT_TIMEOUT.as_secs()
            );
            notifier
                .info(format!(
                    "Failed to read '{}': {err}. Using default {transport_label} connect timeout of {} seconds.",
                    ffx_config::keys::PROXY_TIMEOUT,
                    DEFAULT_PROXY_CONNECT_TIMEOUT.as_secs()
                ))
                .map_err(|notify_err| NotifyError(notify_err.to_string()))?;
            DEFAULT_PROXY_CONNECT_TIMEOUT
        }
    };
    Ok(timeout)
}

pub(crate) fn write_transport_preamble<N: Notifier>(
    ctx: &EnvironmentContext,
    transport_label: &str,
    input: &TargetHandle,
    notifier: &mut N,
) -> anyhow::Result<()> {
    let state_str = ffx_diagnostics_formatting::format_target_state(&input.state);
    if let Some(name) = &input.node_name {
        let colors = colors_for_context(ctx);
        let safe_name = TermSafe::from_str_escaped(name);
        notifier.info(format!(
            "Attempting to connect {transport_label} to device node: \"{}{}{}\" {state_str}",
            colors.green, safe_name, colors.reset
        ))
    } else {
        notifier.info(format!("Attempting to connect {transport_label} to device {state_str}"))
    }
}

pub(crate) async fn connect_with_optional_timeout<C>(
    connector: C,
    timeout: Duration,
    transport_label: &'static str,
) -> Result<Connection, ConnectionError>
where
    C: TransportConnector + 'static,
{
    let connect_fut = Connection::new(connector);
    if timeout.is_zero() {
        connect_fut.await
    } else {
        connect_fut
            .on_timeout(timeout, || {
                Err(ConnectionError::ConnectionStartError(
                    transport_label.to_string(),
                    format!("connection timed out after {} seconds", format_timeout_secs(timeout)),
                ))
            })
            .await
    }
}

async fn check_product_device<N>(
    env_context: &EnvironmentContext,
    notifier: &mut N,
    device: TargetHandle,
    timeout: Duration,
) -> fho::Result<()>
where
    N: Notifier + std::marker::Unpin,
{
    let TargetState::Product { addrs, serial } = &device.state else {
        fho::return_bug!("Expected Product target state, got {:?}", device.state);
    };

    if addrs.is_empty() {
        fho::return_user_error!("Device has no connectable addresses.");
    }

    let transport = ffx_target::TransportConfig::from_context(env_context);
    let mut enabled_addrs = Vec::new();
    let mut disabled_keys: Vec<&'static str> = Vec::new();
    let mut disabled_addrs = Vec::new();

    for addr in addrs {
        if let Some(key) = transport.disabled_key_for(addr) {
            disabled_addrs.push(addr.clone());
            if !disabled_keys.contains(&key) {
                disabled_keys.push(key);
            }
        } else {
            enabled_addrs.push(addr.clone());
        }
    }

    if enabled_addrs.is_empty() {
        let addr_list = addrs
            .iter()
            .map(|a| TermSafe::from_str_escaped(&a.optional_port_str()).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let keys_list =
            disabled_keys.iter().map(|k| format!("{k}=false")).collect::<Vec<_>>().join(", ");
        fho::return_user_error!(
            "No enabled transport addresses for device ({addr_list}). All available transports are disabled in ffx config ({keys_list})."
        );
    }

    enabled_addrs.sort_by(TargetAddr::compare_by_priority);
    let selected_addr = enabled_addrs[0].clone();

    if !disabled_addrs.is_empty()
        && disabled_addrs
            .iter()
            .any(|addr| addr.compare_by_priority(&selected_addr) == Ordering::Less)
    {
        let keys_list =
            disabled_keys.iter().map(|k| format!("{k}=false")).collect::<Vec<_>>().join(", ");
        notifier.info(format!(
            "Skipping disabled higher-priority transport(s) ({keys_list}); using {}.",
            TermSafe::from_str_escaped(&selected_addr.optional_port_str())
        ))?;
    }

    let filtered_device = TargetHandle {
        node_name: device.node_name.clone(),
        state: TargetState::Product { addrs: enabled_addrs, serial: serial.clone() },
        manual: device.manual,
    };

    let direct_transport = match selected_addr {
        TargetAddr::UsbCtx(_) => Some(DirectTransport::UsbVsock),
        TargetAddr::VSockCtx(_) => Some(DirectTransport::Vsock),
        TargetAddr::Uart(_) => Some(DirectTransport::Uart),
        TargetAddr::Net(_) => None,
    };
    let transport_provider = direct_transport.map(DefaultTransportConnectorProvider::new);

    let (info, notifier) = match (direct_transport, &transport_provider) {
        (Some(direct), Some(provider)) => ConnectTransport::new(env_context, provider)
            .check_with_notifier(filtered_device, notifier)
            .and_then_check(ConnectRemoteControlProxy::with_transport(
                timeout,
                direct.rcs_transport(),
            ))
            .await
            .map_err(|e| fho::Error::User(e.into()))?,
        _ => VerifySshKeys::new(env_context, &DefaultKeyVerifier)
            .check_with_notifier(filtered_device, notifier)
            .and_then_check(ConnectSsh::new(env_context, &DefaultSshConnectorProvider))
            .and_then_check(ConnectRemoteControlProxy::with_transport(timeout, RcsTransport::Ssh))
            .await
            .map_err(|e| fho::Error::User(e.into()))?,
    };

    let info_bits = [
        info.name.as_ref().map(|n| format!("name: {}", TermSafe::from_str_escaped(n))),
        info.model.as_ref().map(|m| format!("model: {}", TermSafe::from_str_escaped(m))),
        info.manufacturer
            .as_ref()
            .map(|m| format!("manufacturer: {}", TermSafe::from_str_escaped(m))),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    let colors = colors_for_context(env_context);
    if info_bits.is_empty() {
        notifier
            .on_success("Connected to Remote Control Service (device product info unavailable).")?;
    } else {
        notifier.on_success(format!(
            "Got device info: {}{}{}",
            colors.green,
            info_bits.join(" "),
            colors.reset
        ))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_utils {
    use fdomain_client::fidl::{DiscoverableProtocolMarker, ServerEnd};
    use fdomain_fuchsia_developer_remotecontrol as fidl_rcs;
    use fdomain_fuchsia_hwinfo as fidl_hwinfo;
    use fdomain_fuchsia_io as fidl_io;
    use fuchsia_async::{Scope, ScopeHandle};
    use futures::{AsyncReadExt, StreamExt, TryStreamExt};
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncWriteExt, ReadBuf};
    use usb_driver_impl::HostDriver;
    use usb_vsock_host::TestConnection;

    const IDENTIFY_VSOCK_PORT: u32 = 201;
    const FDOMAIN_VSOCK_PORT: u32 = 203;

    pub(crate) struct FuturesUnixStream(pub(crate) tokio::net::UnixStream);

    impl futures::AsyncRead for FuturesUnixStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<std::io::Result<usize>> {
            let mut read_buf = ReadBuf::new(buf);
            match tokio::io::AsyncRead::poll_read(Pin::new(&mut self.0), cx, &mut read_buf) {
                Poll::Ready(Ok(())) => Poll::Ready(Ok(read_buf.filled().len())),
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    impl futures::AsyncWrite for FuturesUnixStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            tokio::io::AsyncWrite::poll_write(Pin::new(&mut self.0), cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            tokio::io::AsyncWrite::poll_flush(Pin::new(&mut self.0), cx)
        }

        fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            tokio::io::AsyncWrite::poll_shutdown(Pin::new(&mut self.0), cx)
        }
    }

    #[derive(Clone, Debug)]
    pub(crate) struct FakeUsbTargetOptions {
        pub nodename: Option<String>,
        pub hwinfo_product_name: Option<String>,
        pub hwinfo_model: Option<String>,
        pub identify_host_result:
            Result<(Option<String>, Option<String>), fidl_rcs::IdentifyHostError>,
    }

    impl Default for FakeUsbTargetOptions {
        fn default() -> Self {
            Self {
                nodename: Some("fuchsia-usb-test".to_string()),
                hwinfo_product_name: Some("usb-product".to_string()),
                hwinfo_model: Some("usb-model".to_string()),
                identify_host_result: Ok((None, None)),
            }
        }
    }

    pub(crate) struct FakeUsbTarget {
        pub cid: u32,
        pub serial: String,
        _scope: Scope,
    }

    fn encode_identify_response(
        resp: Result<fidl_rcs::IdentifyHostResponse, fidl_rcs::IdentifyHostError>,
    ) -> Vec<u8> {
        let header = fidl::encoding::TransactionHeader::new(
            0,
            0x6035e1ab368deee1,
            fidl::encoding::DynamicFlags::FLEXIBLE,
        );
        fidl_message::encode_response_result(header, resp).unwrap()
    }

    fn serve_fake_rcs_namespace(
        scope: &ScopeHandle,
        options: FakeUsbTargetOptions,
        channel: fdomain_client::Channel,
    ) {
        let rcs_scope = scope.clone();
        let hwinfo_scope = scope.clone();
        scope.spawn_local(async move {
            let mut dir_stream = ServerEnd::<fidl_io::DirectoryMarker>::new(channel).into_stream();
            while let Ok(Some(req)) = dir_stream.try_next().await {
                let fidl_io::DirectoryRequest::Open { path, object, .. } = req else {
                    continue;
                };
                if path != fidl_rcs::RemoteControlMarker::PROTOCOL_NAME {
                    continue;
                }
                let server = ServerEnd::<fidl_rcs::RemoteControlMarker>::new(object);
                let options = options.clone();
                let hwinfo_scope = hwinfo_scope.clone();
                rcs_scope.spawn_local(async move {
                    let mut stream = server.into_stream();
                    while let Ok(Some(req)) = stream.try_next().await {
                        match req {
                            fidl_rcs::RemoteControlRequest::ConnectCapability {
                                capability_name,
                                server_channel,
                                responder,
                                ..
                            } => {
                                if capability_name.contains("hwinfo")
                                    && let Some(product_name) = options.hwinfo_product_name.clone()
                                {
                                    let model = options.hwinfo_model.clone();
                                    let prod_server = ServerEnd::<fidl_hwinfo::ProductMarker>::new(
                                        server_channel,
                                    );
                                    hwinfo_scope.spawn_local(async move {
                                        let mut prod_stream = prod_server.into_stream();
                                        while let Ok(Some(req)) = prod_stream.try_next().await {
                                            let fidl_hwinfo::ProductRequest::GetInfo { responder } =
                                                req;
                                            let _ = responder.send(&fidl_hwinfo::ProductInfo {
                                                name: Some(product_name.clone()),
                                                model: model.clone(),
                                                ..Default::default()
                                            });
                                        }
                                    });
                                    let _ = responder.send(Ok(()));
                                } else {
                                    let _ = responder.send(Err(
                                        fidl_rcs::ConnectCapabilityError::NoMatchingComponent,
                                    ));
                                }
                            }
                            fidl_rcs::RemoteControlRequest::IdentifyHost { responder } => {
                                match &options.identify_host_result {
                                    Ok((product_config, board_config)) => {
                                        let _ =
                                            responder.send(Ok(&fidl_rcs::IdentifyHostResponse {
                                                nodename: options.nodename.clone(),
                                                product_config: product_config.clone(),
                                                board_config: board_config.clone(),
                                                ..Default::default()
                                            }));
                                    }
                                    Err(err) => {
                                        let _ = responder.send(Err(*err));
                                    }
                                }
                            }
                            fidl_rcs::RemoteControlRequest::EchoString { value, responder } => {
                                let _ = responder.send(&value);
                            }
                            _ => {}
                        }
                    }
                });
            }
        });
    }

    pub(crate) fn spawn_fake_usb_target(
        socket_path: PathBuf,
        options: FakeUsbTargetOptions,
    ) -> FakeUsbTarget {
        let TestConnection {
            cid,
            connection,
            serial,
            mut incoming_requests,
            abort_transfer: _,
            scope,
        } = HostDriver::new_for_test(socket_path);

        let conn_scope = scope.to_handle();
        let target_serial = serial.clone();
        scope.spawn_local(async move {
            while let Some(req) = incoming_requests.next().await {
                let port = req.address().device_port;
                let (mut dev_stream, other_end) = tokio::net::UnixStream::pair().unwrap();
                let Ok(state) = connection.accept(req, other_end.into()).await else {
                    continue;
                };
                match port {
                    IDENTIFY_VSOCK_PORT => {
                        let resp_bytes = match &options.identify_host_result {
                            Ok((product_config, board_config)) => {
                                let resp = fidl_rcs::IdentifyHostResponse {
                                    nodename: options.nodename.clone(),
                                    serial_number: Some(target_serial.clone()),
                                    product_config: product_config.clone(),
                                    board_config: board_config.clone(),
                                    ..Default::default()
                                };
                                encode_identify_response(Ok(resp))
                            }
                            Err(err) => encode_identify_response(Err(*err)),
                        };
                        conn_scope.spawn_local(async move {
                            let _state = state;
                            let _ = dev_stream.write_all(&resp_bytes).await;
                            let _ = dev_stream.shutdown().await;
                        });
                    }
                    FDOMAIN_VSOCK_PORT => {
                        let fdomain_scope = conn_scope.clone();
                        let ns_scope = conn_scope.clone();
                        let opts = options.clone();
                        fdomain_scope.spawn_local(async move {
                            let _state = state;
                            let (reader, writer) = FuturesUnixStream(dev_stream).split();
                            let _ = fdomain_local::serve_stream(
                                move |channel| {
                                    serve_fake_rcs_namespace(&ns_scope, opts.clone(), channel)
                                },
                                reader,
                                writer,
                            )
                            .await;
                        });
                    }
                    _ => {}
                }
            }
        });

        FakeUsbTarget { cid, serial, _scope: scope }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fdomain_fuchsia_developer_remotecontrol as fidl_rcs;
    use ffx_config::environment::ExecutableKind;
    use test_utils::{FakeUsbTargetOptions, spawn_fake_usb_target};

    #[fuchsia::test]
    async fn test_run_diagnostics_usb_discovery_and_rcs() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let _target = spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let env = ffx_config::test_env()
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "fuchsia-usb-test")
            .build()
            .unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&env.context, &mut notifier, Duration::from_secs(2))
            .await
            .expect("diagnostics should pass over USB");
        let output: String = notifier.into();
        assert!(output.contains("Got USB VSOCK event"), "Got: {output}");
        assert!(output.contains("through USB VSOCK"), "Got: {output}");
        assert!(output.contains("usb-product"), "Got: {output}");
        assert!(output.contains("All checks passed."), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_strict_usb_cid() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let target = spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let config_map = [
            ("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": socket_path })),
            (
                "target".to_owned(),
                serde_json::json!({ "default": format!("usb:cid:{}", target.cid) }),
            ),
        ]
        .into_iter()
        .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&strict_ctx, &mut notifier, Duration::from_secs(2))
            .await
            .expect("strict usb:cid diagnostics should succeed");
        let output: String = notifier.into();
        assert!(!output.contains('\x1b'), "strict output must not contain ANSI escapes");
        assert!(output.contains("Using explicit target address"), "Got: {output}");
        assert!(output.contains("usb-product"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_strict_id_from_registered_targets() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let target = spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let shared_dir = dir.path().join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::write(
            shared_dir.join("targets.json"),
            serde_json::to_string(&serde_json::json!([{
                "id": target.serial,
                "address": format!("usb:cid:{}", target.cid),
            }]))
            .unwrap(),
        )
        .unwrap();

        let config_map = [
            ("shared_data".to_owned(), serde_json::json!(shared_dir)),
            ("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": socket_path })),
            (
                "target".to_owned(),
                serde_json::json!({ "default": format!("id:{}", target.serial) }),
            ),
        ]
        .into_iter()
        .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&strict_ctx, &mut notifier, Duration::from_secs(2))
            .await
            .expect("strict id: resolution via targets.json should succeed");
        let output: String = notifier.into();
        assert!(output.contains("Checking registered targets"), "Got: {output}");
        assert!(output.contains("usb-product"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_strict_serial_without_targets_json_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let target = spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let config_map = [
            ("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": socket_path })),
            (
                "target".to_owned(),
                serde_json::json!({ "default": format!("serial:{}", target.serial) }),
            ),
        ]
        .into_iter()
        .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&strict_ctx, &mut notifier, Duration::from_secs(2))
            .await
            .expect("strict serial: fallback to USB discovery should succeed");
        let output: String = notifier.into();
        assert!(output.contains("Got USB VSOCK event"), "Got: {output}");
        assert!(output.contains("usb-product"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_disabled_host_network() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let _target = spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let usb_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::NETWORK_ENABLED, serde_json::json!(false))
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "fuchsia-usb-test")
            .build()
            .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&usb_env.context, &mut notifier, Duration::from_secs(2))
            .await
            .expect("USB should succeed when host network is disabled");

        let ip_handle = TargetHandle {
            node_name: Some("net-only".to_string()),
            state: TargetState::Product {
                addrs: vec!["127.0.0.1:8022".parse().unwrap()],
                serial: None,
            },
            manual: true,
        };
        let mut net_notifier = ffx_diagnostics::StringNotifier::new();
        let err = run_diagnostics_with_handle(
            &usb_env.context,
            ip_handle,
            &mut net_notifier,
            Duration::from_secs(2),
        )
        .await
        .expect_err("IP target must fail clearly when network is disabled")
        .to_string();
        assert!(err.contains(ffx_config::keys::NETWORK_ENABLED), "Got: {err}");
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_disabled_usb_on_usb_only_and_multi_transport_handle() {
        let no_usb_env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::USB_ENABLED, serde_json::json!(false))
            .build()
            .unwrap();

        let usb_only = TargetHandle {
            node_name: Some("usb-only".to_string()),
            state: TargetState::Product { addrs: vec![TargetAddr::UsbCtx(9)], serial: None },
            manual: false,
        };
        let mut usb_notifier = ffx_diagnostics::StringNotifier::new();
        let err = run_diagnostics_with_handle(
            &no_usb_env.context,
            usb_only,
            &mut usb_notifier,
            Duration::from_secs(2),
        )
        .await
        .expect_err("USB-only target must fail when enable_usb=false")
        .to_string();
        assert!(err.contains(ffx_config::keys::USB_ENABLED), "Got: {err}");

        // Multi-transport [UsbCtx, Net] with enable_usb=false should skip USB and fall back to SSH.
        let dual_handle = TargetHandle {
            node_name: Some("dual-target".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(9), "127.0.0.1:1".parse().unwrap()],
                serial: None,
            },
            manual: false,
        };
        let mut dual_notifier = ffx_diagnostics::StringNotifier::new();
        let _ = run_diagnostics_with_handle(
            &no_usb_env.context,
            dual_handle,
            &mut dual_notifier,
            Duration::from_secs(1),
        )
        .await;
        let output: String = dual_notifier.into();
        assert!(
            output.contains("Skipping disabled higher-priority transport(s)"),
            "Expected fallback notification, got: {output}"
        );
        assert!(
            output.contains("Attempting to connect ssh"),
            "Expected SSH fallback attempt, got: {output}"
        );
    }

    #[fuchsia::test]
    async fn test_run_diagnostics_target_without_networking_or_hwinfo() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let target = spawn_fake_usb_target(
            socket_path.clone(),
            FakeUsbTargetOptions {
                nodename: None,
                hwinfo_product_name: None,
                hwinfo_model: None,
                identify_host_result: Err(fidl_rcs::IdentifyHostError::ListInterfacesFailed),
            },
        );

        let env = ffx_config::test_env()
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, format!("id:{}", target.serial))
            .build()
            .unwrap();

        let mut notifier = ffx_diagnostics::StringNotifier::new();
        run_diagnostics(&env.context, &mut notifier, Duration::from_secs(2))
            .await
            .expect("USB target without target networking or hwinfo should succeed");
        let output: String = notifier.into();
        assert!(output.contains("falling back to RCS host identification"), "Got: {output}");
        assert!(output.contains("verifying RCS via echo"), "Got: {output}");
        assert!(
            output
                .contains("Connected to Remote Control Service (device product info unavailable)."),
            "Got: {output}"
        );
        assert!(output.contains("All checks passed."), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_format_error_with_diagnostics_escapes_control_characters() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::TARGET_DEFAULT_KEY, "target\x1b[31m_malicious\r\0")
            .build()
            .unwrap();
        let diag_str = format_error_with_diagnostics(
            &env.context,
            Duration::from_secs(1),
            fho::bug!("wait failed"),
        )
        .await;
        assert!(diag_str.contains("wait failed"));
        assert!(diag_str.contains("Diagnostics:"));
        assert!(!diag_str.contains('\x1b'));
        assert!(!diag_str.contains('\0'));
        assert!(!diag_str.contains('\r'));
        assert!(diag_str.contains("target\\u{1b}[31m_malicious\\r\\u{0}"));
    }
}
