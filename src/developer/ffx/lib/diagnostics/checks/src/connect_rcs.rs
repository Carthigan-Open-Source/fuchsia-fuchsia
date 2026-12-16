// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdomain_client::fidl::DiscoverableProtocolMarker as _;
use fdomain_fuchsia_developer_remotecontrol::{ConnectCapabilityError, IdentifyHostError};
use fdomain_fuchsia_hwinfo::{ProductInfo, ProductMarker};
use ffx_diagnostics::{Check, CheckFut, Notifier};
use ffx_diagnostics_analytics::{PointOfFailure, ResultExt};
use ffx_target::{Connection, ConnectionError};
use fuchsia_async::TimeoutExt;
use futures::TryFutureExt;
use std::time::Duration;

const HWINFO_MONIKER: &str = "/core/hwinfo";
const RCS_ECHO_PROBE: &str = "ffx_target_status";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum RcsTransport {
    Ssh,
    UsbVsock,
    Vsock,
    Uart,
}

impl RcsTransport {
    fn label(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::UsbVsock => "USB VSOCK",
            Self::Vsock => "VSOCK",
            Self::Uart => "UART",
        }
    }

    fn doc_path(self) -> &'static str {
        match self {
            Self::Ssh => {
                "development/tools/ffx/workflows/network-connectivity/ssh-daemon#remote-control-service"
            }
            Self::UsbVsock => {
                "development/tools/ffx/workflows/network-connectivity/device-discovery#usb-vsock-discovery"
            }
            Self::Vsock => {
                "development/tools/ffx/workflows/network-connectivity/device-discovery#emulator-discovery"
            }
            Self::Uart => {
                "development/tools/ffx/workflows/network-connectivity/device-discovery#uart-discovery"
            }
        }
    }
}

pub struct ConnectRemoteControlProxy<N> {
    pub timeout: Duration,
    transport: RcsTransport,
    _w: std::marker::PhantomData<N>,
}

impl<N> ConnectRemoteControlProxy<N> {
    pub(crate) fn with_transport(timeout: Duration, transport: RcsTransport) -> Self {
        Self { timeout, transport, _w: Default::default() }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum RcsDetailError {
    #[error("Failed to obtain RCS proxy over FDomain")]
    Proxy(#[from] ConnectionError),
    #[error(
        "Failed to connect to protocol '{protocol}' at moniker '{moniker}' within {timeout_secs} seconds"
    )]
    OpenHwInfo {
        moniker: &'static str,
        protocol: &'static str,
        timeout_secs: f64,
        #[source]
        source: rcs::RcsError,
    },
    #[error("Failed to query product info")]
    GetProductInfo(#[source] fidl::Error),
    #[error("Failed to emit status notification: {0}")]
    Notify(String),
    #[error("RCS IdentifyHost failed over FIDL")]
    IdentifyHostFidl(#[source] fidl::Error),
    #[error("RCS IdentifyHost returned error: {0:?}")]
    IdentifyHostProtocol(IdentifyHostError),
    #[error("Timed out identifying host over RCS after {0} seconds")]
    IdentifyHostTimeout(f64),
    #[error("RCS EchoString failed over FIDL")]
    EchoFidl(#[source] fidl::Error),
    #[error("Timed out echoing string over RCS after {0} seconds")]
    EchoTimeout(f64),
    #[error("RCS EchoString returned unexpected payload: expected '{expected}', got '{actual}'")]
    EchoMismatch { expected: &'static str, actual: String },
}

#[derive(thiserror::Error, Debug)]
#[error("\nUnable to query device info over Remote Control Service (RCS). Consult {doc_link}")]
pub struct RcsConnectionError {
    pub doc_link: String,
    #[source]
    pub underlying: RcsDetailError,
}

impl<N> Check for ConnectRemoteControlProxy<N>
where
    N: Notifier + Sized,
{
    type Input = Connection;
    type Output = ProductInfo;
    type Notifier = N;

    fn write_preamble(
        &self,
        _input: &Self::Input,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        notifier.info(format!(
            "Attempting to connect remote control through {}... ",
            self.transport.label()
        ))
    }

    fn on_success(
        &self,
        _output: &Self::Output,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        notifier.on_success("Success")
    }

    fn check<'a>(
        &'a mut self,
        input: Self::Input,
        notifier: &'a mut Self::Notifier,
    ) -> CheckFut<'a, Self::Output> {
        Box::pin(async move {
            let timeout = self.timeout;
            let timeout_secs = timeout.as_secs_f64();
            let rcs_fut = async {
                let proxy = input
                    .rcs_proxy_fdomain()
                    .await
                    .or_else_analytics(|e| {
                        ffx_target::analytics::PointOfFailure::FailedToConnectRCS { error: e }
                            .into()
                    })
                    .await?;
                match rcs::open_with_timeout::<ProductMarker>(
                    timeout,
                    HWINFO_MONIKER,
                    rcs::OpenDirType::ExposedDir,
                    &proxy,
                )
                .await
                {
                    Ok(product_proxy) => {
                        let info = product_proxy
                            .get_info()
                            .await
                            .or_else_analytics(|e| {
                                PointOfFailure::UnableToGetInfo { error: e }.into()
                            })
                            .await
                            .map_err(RcsDetailError::GetProductInfo)?;
                        Ok::<ProductInfo, RcsDetailError>(info)
                    }
                    Err(rcs::RcsError::ConnectionFailed {
                        error: ConnectCapabilityError::NoMatchingComponent,
                        ..
                    }) => {
                        notifier
                            .info(
                                "Component '/core/hwinfo' is not present on the target; falling back to RCS host identification.",
                            )
                            .map_err(|err| RcsDetailError::Notify(err.to_string()))?;
                        let ident_res = proxy
                            .identify_host()
                            .map_err(RcsDetailError::IdentifyHostFidl)
                            .on_timeout(timeout, || {
                                Err(RcsDetailError::IdentifyHostTimeout(timeout_secs))
                            })
                            .await?;
                        match ident_res {
                            Ok(ident) => Ok(ProductInfo {
                                name: ident.product_config,
                                model: ident.board_config,
                                ..Default::default()
                            }),
                            Err(IdentifyHostError::ListInterfacesFailed) => {
                                notifier
                                    .info(
                                        "Target network interfaces are unavailable during host identification; verifying RCS via echo.",
                                    )
                                    .map_err(|err| RcsDetailError::Notify(err.to_string()))?;
                                let echoed = proxy
                                    .echo_string(RCS_ECHO_PROBE)
                                    .map_err(RcsDetailError::EchoFidl)
                                    .on_timeout(timeout, || {
                                        Err(RcsDetailError::EchoTimeout(timeout_secs))
                                    })
                                    .await?;
                                if echoed != RCS_ECHO_PROBE {
                                    return Err(RcsDetailError::EchoMismatch {
                                        expected: RCS_ECHO_PROBE,
                                        actual: echoed,
                                    });
                                }
                                Ok(ProductInfo::default())
                            }
                            Err(err) => Err(RcsDetailError::IdentifyHostProtocol(err)),
                        }
                    }
                    Err(err) => {
                        ffx_diagnostics_analytics::mark_point_of_failure(
                            PointOfFailure::FailedToOpenHWInfoComponent {
                                moniker: HWINFO_MONIKER,
                                protocol: ProductMarker::PROTOCOL_NAME,
                            },
                        )
                        .await;
                        Err(RcsDetailError::OpenHwInfo {
                            moniker: HWINFO_MONIKER,
                            protocol: ProductMarker::PROTOCOL_NAME,
                            timeout_secs,
                            source: err,
                        })
                    }
                }
            };
            rcs_fut.await.map_err(|e| {
                let doc_link = ffx_diagnostics_formatting::doc_link(self.transport.doc_path());
                RcsConnectionError { doc_link, underlying: e }.into()
            })
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fdomain_client::fidl::DiscoverableProtocolMarker;
    use fdomain_fuchsia_developer_remotecontrol as rcs;
    use fdomain_fuchsia_developer_remotecontrol::RemoteControlMarker;
    use fdomain_fuchsia_hwinfo::{ProductInfo, ProductMarker, ProductRequest};
    use fuchsia_async::{Scope, Task};
    use futures_lite::stream::StreamExt;
    use std::sync::Arc;
    use std::time::Duration;

    fn handle_hwinfo(req: rcs::RemoteControlRequest) {
        let rcs::RemoteControlRequest::ConnectCapability {
            server_channel,
            responder,
            capability_name,
            ..
        } = req
        else {
            panic!("unexpected request: {req:?}");
        };
        let res = if capability_name.contains("hwinfo") {
            let server = fdomain_client::fidl::ServerEnd::<ProductMarker>::new(server_channel);
            Task::spawn(async move {
                let mut stream = server.into_stream();
                while let Ok(Some(req)) = stream.try_next().await {
                    match req {
                        ProductRequest::GetInfo { responder } => {
                            let res = ProductInfo {
                                name: Some("wubwubwub".to_owned()),
                                ..Default::default()
                            };
                            responder.send(&res).unwrap();
                        }
                    }
                }
            })
            .detach();
            Ok(())
        } else {
            Err(rcs::ConnectCapabilityError::NoMatchingCapabilities)
        };
        responder.send(res).unwrap();
    }

    // Creates a local FDomain client with a namespace that only supports the remote control.
    // This remote control also only supports opening the `hwinfo`
    fn fdomain_remote_control_server(
        handler: impl FnOnce(rcs::RemoteControlRequest) + Send + Copy + 'static,
    ) -> Arc<fdomain_client::Client> {
        fdomain_local::local_client(move |channel| {
            Task::spawn(async move {
                let mut stream = fdomain_client::fidl::ServerEnd::<
                    fdomain_fuchsia_io::DirectoryMarker,
                >::new(channel)
                .into_stream();
                while let Ok(Some(req)) = stream.try_next().await {
                    if let fdomain_fuchsia_io::DirectoryRequest::Open { path, object, .. } = req {
                        assert_eq!(path, RemoteControlMarker::PROTOCOL_NAME);
                        let server =
                            fdomain_client::fidl::ServerEnd::<RemoteControlMarker>::new(object);
                        Task::spawn(async move {
                            let mut stream = server.into_stream();
                            while let Ok(Some(req)) = stream.try_next().await {
                                (handler)(req);
                            }
                        })
                        .detach();
                    } else {
                        panic!("Unexpected request: {req:?}");
                    }
                }
            })
            .detach();
        })
    }

    fn scoped_remote_control_server(
        scope: &Scope,
        handler: impl Fn(rcs::RemoteControlRequest) + Send + Sync + Clone + 'static,
    ) -> Arc<fdomain_client::Client> {
        let dir_scope = scope.to_handle();
        fdomain_local::local_client(move |channel| {
            let req_scope = dir_scope.clone();
            let handler = handler.clone();
            dir_scope.spawn(async move {
                let mut stream = fdomain_client::fidl::ServerEnd::<
                    fdomain_fuchsia_io::DirectoryMarker,
                >::new(channel)
                .into_stream();
                while let Ok(Some(req)) = stream.try_next().await {
                    if let fdomain_fuchsia_io::DirectoryRequest::Open { path, object, .. } = req {
                        assert_eq!(path, RemoteControlMarker::PROTOCOL_NAME);
                        let server =
                            fdomain_client::fidl::ServerEnd::<rcs::RemoteControlMarker>::new(
                                object,
                            );
                        let handler = handler.clone();
                        req_scope.spawn(async move {
                            let mut stream = server.into_stream();
                            while let Ok(Some(req)) = stream.try_next().await {
                                (handler)(req);
                            }
                        });
                    } else {
                        panic!("Unexpected request: {req:?}");
                    }
                }
            });
        })
    }

    #[fuchsia::test]
    async fn test_connect_remote_control_proxy_success() {
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let conn = Connection::from_fdomain_client(fdomain_remote_control_server(handle_hwinfo));
        let res =
            ConnectRemoteControlProxy::with_transport(Duration::from_secs(1), RcsTransport::Ssh)
                .check_with_notifier(conn, &mut notifier)
                .await;
        assert!(res.is_ok(), "Got '{:?}'", res.unwrap_err());
        let (product_info, _) = res.unwrap();
        let output: String = notifier.into();
        assert!(output.contains("SUCCESS"), "Got '{output}'");
        assert_eq!(product_info.name, Some("wubwubwub".to_owned()));
    }

    #[fuchsia::test]
    async fn test_connect_remote_control_proxy_failure_includes_doc_link() {
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let conn = Connection::from_fdomain_client(fdomain_remote_control_server(|req| {
            let rcs::RemoteControlRequest::ConnectCapability { responder, .. } = req else {
                panic!("unexpected request: {req:?}");
            };
            responder.send(Err(rcs::ConnectCapabilityError::NoMatchingCapabilities)).unwrap();
        }));
        let res =
            ConnectRemoteControlProxy::with_transport(Duration::from_secs(1), RcsTransport::Ssh)
                .check_with_notifier(conn, &mut notifier)
                .await;
        let err = res.expect_err("expected RCS connection failure").to_string();
        assert!(err.contains("Unable to query device info over Remote Control Service (RCS)."));
        assert!(err.contains("#remote-control-service"));
    }

    #[fuchsia::test]
    async fn test_connect_remote_control_proxy_usb_transport_doc_link() {
        let scope = Scope::new();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let conn = Connection::from_fdomain_client(scoped_remote_control_server(&scope, |req| {
            let rcs::RemoteControlRequest::ConnectCapability { responder, .. } = req else {
                panic!("unexpected request: {req:?}");
            };
            responder.send(Err(rcs::ConnectCapabilityError::NoMatchingCapabilities)).unwrap();
        }));
        let res = ConnectRemoteControlProxy::with_transport(
            Duration::from_secs(1),
            RcsTransport::UsbVsock,
        )
        .check_with_notifier(conn, &mut notifier)
        .await;
        let err = res.expect_err("expected RCS connection failure").to_string();
        assert!(err.contains("#usb-vsock-discovery"), "Got: {err}");
        let output: String = notifier.into();
        assert!(output.contains("through USB VSOCK"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_connect_remote_control_proxy_hwinfo_missing_uses_identify_host() {
        let scope = Scope::new();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let conn =
            Connection::from_fdomain_client(scoped_remote_control_server(
                &scope,
                |req| match req {
                    rcs::RemoteControlRequest::ConnectCapability { responder, .. } => {
                        responder
                            .send(Err(rcs::ConnectCapabilityError::NoMatchingComponent))
                            .unwrap();
                    }
                    rcs::RemoteControlRequest::IdentifyHost { responder } => {
                        responder
                            .send(Ok(&rcs::IdentifyHostResponse {
                                product_config: Some("core".to_string()),
                                board_config: Some("test-board".to_string()),
                                ..Default::default()
                            }))
                            .unwrap();
                    }
                    other => panic!("unexpected request: {other:?}"),
                },
            ));
        let (product_info, _) = ConnectRemoteControlProxy::with_transport(
            Duration::from_secs(1),
            RcsTransport::UsbVsock,
        )
        .check_with_notifier(conn, &mut notifier)
        .await
        .expect("expected IdentifyHost fallback to succeed");
        assert_eq!(product_info.name.as_deref(), Some("core"));
        assert_eq!(product_info.model.as_deref(), Some("test-board"));
        let output: String = notifier.into();
        assert!(output.contains("/core/hwinfo"), "Got: {output}");
        assert!(output.contains("SUCCESS"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_connect_remote_control_proxy_hwinfo_missing_and_net_missing_uses_echo() {
        let scope = Scope::new();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let conn =
            Connection::from_fdomain_client(scoped_remote_control_server(
                &scope,
                |req| match req {
                    rcs::RemoteControlRequest::ConnectCapability { responder, .. } => {
                        responder
                            .send(Err(rcs::ConnectCapabilityError::NoMatchingComponent))
                            .unwrap();
                    }
                    rcs::RemoteControlRequest::IdentifyHost { responder } => {
                        responder.send(Err(rcs::IdentifyHostError::ListInterfacesFailed)).unwrap();
                    }
                    rcs::RemoteControlRequest::EchoString { value, responder } => {
                        responder.send(&value).unwrap();
                    }
                    other => panic!("unexpected request: {other:?}"),
                },
            ));
        let (product_info, _) = ConnectRemoteControlProxy::with_transport(
            Duration::from_secs(1),
            RcsTransport::UsbVsock,
        )
        .check_with_notifier(conn, &mut notifier)
        .await
        .expect("expected EchoString fallback to succeed");
        assert_eq!(product_info, ProductInfo::default());
        let output: String = notifier.into();
        assert!(output.contains("EchoString") || output.contains("echo"), "Got: {output}");
        assert!(output.contains("SUCCESS"), "Got: {output}");
    }

    #[fuchsia::test]
    fn test_rcs_connection_error_does_not_duplicate_source_text() {
        let inner = fidl::Error::InvalidHeader.to_string();
        let detail_msg = "Failed to query product info";
        let detail = RcsDetailError::GetProductInfo(fidl::Error::InvalidHeader);
        let anyhow_detail = format!("{:#}", anyhow::Error::new(detail));
        assert_eq!(anyhow_detail.matches(&inner).count(), 1, "Got: {anyhow_detail}");

        let err = RcsConnectionError {
            doc_link: "https://example.invalid".to_string(),
            underlying: RcsDetailError::GetProductInfo(fidl::Error::InvalidHeader),
        };
        let anyhow_err = format!("{:#}", anyhow::Error::new(err));
        assert_eq!(anyhow_err.matches(&inner).count(), 1, "Got: {anyhow_err}");
        assert_eq!(anyhow_err.matches(detail_msg).count(), 1, "Got: {anyhow_err}");

        let err2 = RcsConnectionError {
            doc_link: "https://example.invalid".to_string(),
            underlying: RcsDetailError::GetProductInfo(fidl::Error::InvalidHeader),
        };
        let fho_err = fho::Error::User(anyhow::Error::new(err2)).to_string();
        assert_eq!(fho_err.matches(&inner).count(), 1, "Got: {fho_err}");
        assert_eq!(fho_err.matches(detail_msg).count(), 1, "Got: {fho_err}");
    }
}
