// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::connect_rcs::RcsTransport;
use crate::{
    NotifyError, connect_with_optional_timeout, read_proxy_connect_timeout,
    write_transport_preamble,
};
use discovery::TargetHandle;
use ffx_config::EnvironmentContext;
use ffx_diagnostics::{Check, CheckFut, Notifier};
use ffx_diagnostics_analytics::{PointOfFailure, ResultExt};
use ffx_target::Connection;
use ffx_target::connection::ConnectionError;
use ffx_target::uart_connector::UartConnector;
use ffx_target::usb_connector::UsbConnector;
use ffx_target::vsock_connector::VSockConnector;
use safe_string::TermSafe;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum DirectTransport {
    UsbVsock,
    Vsock,
    Uart,
}

impl DirectTransport {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::UsbVsock => "USB VSOCK",
            Self::Vsock => "VSOCK",
            Self::Uart => "UART",
        }
    }

    pub(crate) fn doc_path(self) -> &'static str {
        match self {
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

    pub(crate) fn rcs_transport(self) -> RcsTransport {
        match self {
            Self::UsbVsock => RcsTransport::UsbVsock,
            Self::Vsock => RcsTransport::Vsock,
            Self::Uart => RcsTransport::Uart,
        }
    }

    fn endpoint_kind(self) -> &'static str {
        match self {
            Self::UsbVsock => "USB VSOCK CID",
            Self::Vsock => "VSOCK CID",
            Self::Uart => "UART endpoint",
        }
    }
}

#[derive(thiserror::Error, Debug)]
pub enum TransportConnectorProviderError {
    #[error("Failed to resolve {transport_label} target handle")]
    Resolution {
        transport_label: &'static str,
        #[source]
        source: ffx_target::FfxTargetCrateError,
    },
    #[error("Target handle does not have a {endpoint_kind}: {state}")]
    MissingEndpoint { endpoint_kind: &'static str, state: discovery::TargetState },
    #[error(
        "USB driver socket path ('{key}') is not configured in strict mode. Pass '-c {key}=<path>'."
    )]
    SocketPathRequiredInStrictMode { key: &'static str },
    #[error("Failed to read '{key}' from config", key = usb_driver_api::CONFIG_USB_SOCKET_PATH)]
    UsbSocketPathConfig(#[source] ffx_config::api::ConfigError),
    #[error("Failed to create USB connector")]
    CreateUsbConnector(#[source] ffx_target::FfxTargetCrateError),
    #[error("Failed to create UART connector")]
    CreateUartConnector(#[source] ffx_target::FfxTargetCrateError),
    #[error(transparent)]
    Notify(#[from] NotifyError),
}

#[derive(thiserror::Error, Debug)]
pub enum TransportConnectDetail {
    #[error(transparent)]
    Provider(#[from] TransportConnectorProviderError),
    #[error(transparent)]
    Connection(#[from] ConnectionError),
}

#[derive(thiserror::Error, Debug)]
#[error("\nUnable to connect to {transport_label} target.\nIn addition, consult {doc_link}")]
pub struct TransportConnectionError {
    pub transport_label: &'static str,
    pub doc_link: String,
    #[source]
    pub underlying: TransportConnectDetail,
}

pub(crate) trait TransportConnectorProvider {
    fn transport(&self) -> DirectTransport;

    async fn connect_target<N>(
        &self,
        ctx: EnvironmentContext,
        handle: TargetHandle,
        timeout: Duration,
        notifier: &mut N,
    ) -> Result<Connection, TransportConnectDetail>
    where
        N: Notifier + Sized;
}

#[derive(Debug)]
pub(crate) struct DefaultTransportConnectorProvider {
    transport: DirectTransport,
}

impl DefaultTransportConnectorProvider {
    pub(crate) fn new(transport: DirectTransport) -> Self {
        Self { transport }
    }
}

impl TransportConnectorProvider for DefaultTransportConnectorProvider {
    fn transport(&self) -> DirectTransport {
        self.transport
    }

    async fn connect_target<N>(
        &self,
        ctx: EnvironmentContext,
        handle: TargetHandle,
        timeout: Duration,
        notifier: &mut N,
    ) -> Result<Connection, TransportConnectDetail>
    where
        N: Notifier + Sized,
    {
        let label = self.transport.label();
        let resolution = ffx_target::Resolution::from_target_handle(handle.clone())
            .or_analytics(PointOfFailure::TargetHandleInBadState { state: handle.state.clone() })
            .await
            .map_err(|source| TransportConnectorProviderError::Resolution {
                transport_label: label,
                source,
            })?;

        match self.transport {
            DirectTransport::UsbVsock => {
                let Some(cid) = resolution.usb_cid() else {
                    return Err(TransportConnectorProviderError::MissingEndpoint {
                        endpoint_kind: self.transport.endpoint_kind(),
                        state: handle.state,
                    }
                    .into());
                };
                let socket_path: PathBuf =
                    match ctx.get::<PathBuf, _>(usb_driver_api::CONFIG_USB_SOCKET_PATH) {
                        Ok(path) if !ctx.is_strict() || !path.as_os_str().is_empty() => path,
                        Ok(_) => {
                            return Err(
                                TransportConnectorProviderError::SocketPathRequiredInStrictMode {
                                    key: usb_driver_api::CONFIG_USB_SOCKET_PATH,
                                }
                                .into(),
                            );
                        }
                        Err(err)
                            if ctx.is_strict()
                                && crate::is_missing_or_strict_ignored_config_err(&err) =>
                        {
                            return Err(
                                TransportConnectorProviderError::SocketPathRequiredInStrictMode {
                                    key: usb_driver_api::CONFIG_USB_SOCKET_PATH,
                                }
                                .into(),
                            );
                        }
                        Err(err) => {
                            return Err(
                                TransportConnectorProviderError::UsbSocketPathConfig(err).into()
                            );
                        }
                    };
                notifier
                    .info(format!(
                        "Connecting to USB VSOCK CID {cid} via driver socket {}...",
                        socket_path.display()
                    ))
                    .map_err(|err| NotifyError(err.to_string()))
                    .map_err(TransportConnectorProviderError::from)?;
                let connector = UsbConnector::new(cid, &ctx)
                    .await
                    .map_err(TransportConnectorProviderError::CreateUsbConnector)?;
                connect_with_optional_timeout(connector, timeout, label)
                    .await
                    .map_err(TransportConnectDetail::from)
            }
            DirectTransport::Vsock => {
                let Some(cid) = resolution.vsock_cid() else {
                    return Err(TransportConnectorProviderError::MissingEndpoint {
                        endpoint_kind: self.transport.endpoint_kind(),
                        state: handle.state,
                    }
                    .into());
                };
                notifier
                    .info(format!("Connecting to host VSOCK CID {cid}..."))
                    .map_err(|err| NotifyError(err.to_string()))
                    .map_err(TransportConnectorProviderError::from)?;
                let connector = VSockConnector::new(cid);
                connect_with_optional_timeout(connector, timeout, label)
                    .await
                    .map_err(TransportConnectDetail::from)
            }
            DirectTransport::Uart => {
                let Some(endpoint) = resolution.uart_endpoint() else {
                    return Err(TransportConnectorProviderError::MissingEndpoint {
                        endpoint_kind: self.transport.endpoint_kind(),
                        state: handle.state,
                    }
                    .into());
                };
                let safe_endpoint = TermSafe::from_str_escaped(&endpoint);
                notifier
                    .info(format!("Connecting to UART endpoint \"{safe_endpoint}\"..."))
                    .map_err(|err| NotifyError(err.to_string()))
                    .map_err(TransportConnectorProviderError::from)?;
                let connector = UartConnector::new(endpoint, &ctx).map_err(|err| {
                    TransportConnectorProviderError::CreateUartConnector(err.into())
                })?;
                connect_with_optional_timeout(connector, timeout, label)
                    .await
                    .map_err(TransportConnectDetail::from)
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct ConnectTransport<'a, N, P> {
    ctx: &'a EnvironmentContext,
    conn_provider: &'a P,
    _notifier: PhantomData<N>,
}

impl<'a, N, P> ConnectTransport<'a, N, P> {
    pub(crate) fn new(ctx: &'a EnvironmentContext, conn_provider: &'a P) -> Self {
        Self { ctx, conn_provider, _notifier: PhantomData }
    }
}

impl<N, P> Check for ConnectTransport<'_, N, P>
where
    N: Notifier + Sized,
    P: TransportConnectorProvider + Sized,
{
    type Input = TargetHandle;
    type Output = Connection;
    type Notifier = N;

    fn write_preamble(
        &self,
        input: &Self::Input,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        write_transport_preamble(self.ctx, self.conn_provider.transport().label(), input, notifier)
    }

    fn on_success(
        &self,
        _output: &Self::Output,
        notifier: &mut Self::Notifier,
    ) -> anyhow::Result<()> {
        notifier.on_success("Connected")
    }

    fn check<'a>(
        &'a mut self,
        input: Self::Input,
        notifier: &'a mut Self::Notifier,
    ) -> CheckFut<'a, Self::Output> {
        Box::pin(async move {
            let transport = self.conn_provider.transport();
            let connect_res = async {
                let timeout = read_proxy_connect_timeout(self.ctx, transport.label(), notifier)
                    .map_err(TransportConnectorProviderError::from)?;
                self.conn_provider.connect_target(self.ctx.clone(), input, timeout, notifier).await
            }
            .await;

            match connect_res {
                Ok(conn) => Ok(conn),
                Err(underlying) => {
                    let doc_link = ffx_diagnostics_formatting::doc_link(transport.doc_path());
                    Err(TransportConnectionError {
                        transport_label: transport.label(),
                        doc_link,
                        underlying,
                    }
                    .into())
                }
            }
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test_utils::{FakeUsbTargetOptions, spawn_fake_usb_target};
    use addr::TargetAddr;
    use discovery::{TargetHandle, TargetState};
    use ffx_target::{
        FDomainConnection, TargetConnection, TargetConnectionError, TransportConnector,
    };
    use std::cell::RefCell;
    use std::collections::VecDeque;

    #[derive(Debug)]
    struct MockTransportConnectorProvider<C> {
        transport: DirectTransport,
        connector: RefCell<Option<Result<C, TransportConnectorProviderError>>>,
    }

    impl<C> MockTransportConnectorProvider<C> {
        fn with_res(
            transport: DirectTransport,
            connector: Result<C, TransportConnectorProviderError>,
        ) -> Self {
            Self { transport, connector: RefCell::new(Some(connector)) }
        }
    }

    impl<C> TransportConnectorProvider for MockTransportConnectorProvider<C>
    where
        C: TransportConnector + 'static,
    {
        fn transport(&self) -> DirectTransport {
            self.transport
        }

        async fn connect_target<N>(
            &self,
            _ctx: EnvironmentContext,
            _handle: TargetHandle,
            timeout: Duration,
            _notifier: &mut N,
        ) -> Result<Connection, TransportConnectDetail>
        where
            N: Notifier + Sized,
        {
            let connector =
                self.connector.borrow_mut().take().expect("called `connect_target` once")?;
            connect_with_optional_timeout(connector, timeout, self.transport.label())
                .await
                .map_err(TransportConnectDetail::from)
        }
    }

    #[derive(Debug)]
    struct MockConnector {
        results: RefCell<VecDeque<Result<TargetConnection, TargetConnectionError>>>,
    }

    impl MockConnector {
        fn with_results(
            results: impl IntoIterator<Item = Result<TargetConnection, TargetConnectionError>>,
        ) -> Self {
            Self { results: RefCell::new(results.into_iter().collect()) }
        }
    }

    impl TransportConnector for MockConnector {
        const CONNECTION_TYPE: &'static str = "mock";

        async fn connect(&mut self) -> Result<TargetConnection, TargetConnectionError> {
            self.results.borrow_mut().pop_front().expect("called `connect` too many times")
        }
    }

    #[derive(Debug)]
    struct HangingConnector;

    impl TransportConnector for HangingConnector {
        const CONNECTION_TYPE: &'static str = "hanging";

        async fn connect(&mut self) -> Result<TargetConnection, TargetConnectionError> {
            std::future::pending().await
        }
    }

    #[fuchsia::test]
    async fn test_connect_transports_success_with_mock_connector() {
        let env = ffx_config::test_env().build().unwrap();
        for (transport, handle) in [
            (
                DirectTransport::UsbVsock,
                TargetHandle {
                    node_name: Some("usb-node".to_string()),
                    state: TargetState::Product {
                        addrs: vec![TargetAddr::UsbCtx(4)],
                        serial: None,
                    },
                    manual: false,
                },
            ),
            (
                DirectTransport::Vsock,
                TargetHandle {
                    node_name: Some("vsock-node".to_string()),
                    state: TargetState::Product {
                        addrs: vec![TargetAddr::VSockCtx(7)],
                        serial: None,
                    },
                    manual: false,
                },
            ),
            (
                DirectTransport::Uart,
                TargetHandle {
                    node_name: Some("uart-node".to_string()),
                    state: TargetState::Product {
                        addrs: vec![TargetAddr::Uart("/dev/ttyUSB0".to_string())],
                        serial: None,
                    },
                    manual: false,
                },
            ),
        ] {
            let provider = MockTransportConnectorProvider::with_res(
                transport,
                Ok(MockConnector::with_results([Ok(TargetConnection::FDomain(
                    FDomainConnection::invalid(),
                ))])),
            );
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            let (_conn, _) = ConnectTransport::new(&env.context, &provider)
                .check_with_notifier(handle, &mut notifier)
                .await
                .unwrap();
            let output: String = notifier.into();
            assert!(output.contains("SUCCESS"), "Got: {output}");
            assert!(output.contains(transport.label()), "Got: {output}");
        }
    }

    #[fuchsia::test]
    async fn test_connect_transports_timeout() {
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::keys::PROXY_TIMEOUT, serde_json::json!(0.05))
            .build()
            .unwrap();
        for transport in [DirectTransport::UsbVsock, DirectTransport::Vsock, DirectTransport::Uart]
        {
            let provider =
                MockTransportConnectorProvider::with_res(transport, Ok(HangingConnector));
            let handle = TargetHandle {
                node_name: Some("node".to_string()),
                state: TargetState::Unknown,
                manual: false,
            };
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            let err = format!(
                "{:#}",
                ConnectTransport::new(&env.context, &provider)
                    .check_with_notifier(handle, &mut notifier)
                    .await
                    .unwrap_err()
            );
            assert!(err.contains("connection timed out"), "Got: {err}");
            assert!(err.contains(transport.doc_path()), "Got: {err}");
        }
    }

    #[fuchsia::test]
    async fn test_connect_transports_missing_endpoint_errors() {
        let env = ffx_config::test_env().build().unwrap();
        let net_handle = TargetHandle {
            node_name: Some("net-only".to_string()),
            state: TargetState::Product {
                addrs: vec!["192.168.1.50:22".parse().unwrap()],
                serial: None,
            },
            manual: false,
        };
        for (transport, expected_msg) in [
            (DirectTransport::UsbVsock, "does not have a USB VSOCK CID"),
            (DirectTransport::Vsock, "does not have a VSOCK CID"),
            (DirectTransport::Uart, "does not have a UART endpoint"),
        ] {
            let provider = DefaultTransportConnectorProvider::new(transport);
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            let err = format!(
                "{:#}",
                ConnectTransport::new(&env.context, &provider)
                    .check_with_notifier(net_handle.clone(), &mut notifier)
                    .await
                    .unwrap_err()
            );
            assert!(err.contains(expected_msg), "Got: {err}");
        }
    }

    #[fuchsia::test]
    async fn test_connect_usb_live_fake_target() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("ffx_usb.sock");
        let fake_target =
            spawn_fake_usb_target(socket_path.clone(), FakeUsbTargetOptions::default());

        let env = ffx_config::test_env()
            .runtime_config(usb_driver_api::CONFIG_USB_SOCKET_PATH, socket_path.to_str().unwrap())
            .build()
            .unwrap();
        let provider = DefaultTransportConnectorProvider::new(DirectTransport::UsbVsock);
        let handle = TargetHandle {
            node_name: Some("fuchsia-usb-test".to_string()),
            state: TargetState::Product {
                addrs: vec![TargetAddr::UsbCtx(fake_target.cid)],
                serial: Some(fake_target.serial.clone()),
            },
            manual: false,
        };
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let (conn, _) = ConnectTransport::new(&env.context, &provider)
            .check_with_notifier(handle, &mut notifier)
            .await
            .expect("live USB connection should succeed");
        assert!(!conn.is_terminated());
        let output: String = notifier.into();
        assert!(output.contains("Connecting to USB VSOCK CID"), "Got: {output}");
        assert!(output.contains("SUCCESS"), "Got: {output}");
    }

    #[fuchsia::test]
    async fn test_connect_usb_strict_requires_socket_path() {
        let provider = DefaultTransportConnectorProvider::new(DirectTransport::UsbVsock);
        let handle = TargetHandle {
            node_name: Some("usb-strict".to_string()),
            state: TargetState::Product { addrs: vec![TargetAddr::UsbCtx(7)], serial: None },
            manual: false,
        };

        for config_map in [
            ffx_config::ConfigMap::new(),
            [("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": "" }))]
                .into_iter()
                .collect(),
        ] {
            let strict_ctx = EnvironmentContext::strict(
                ffx_config::environment::ExecutableKind::Test,
                config_map,
            )
            .unwrap();
            let mut notifier = ffx_diagnostics::StringNotifier::new();
            let err = format!(
                "{:#}",
                ConnectTransport::new(&strict_ctx, &provider)
                    .check_with_notifier(handle.clone(), &mut notifier)
                    .await
                    .unwrap_err()
            );
            assert!(err.contains(usb_driver_api::CONFIG_USB_SOCKET_PATH), "Got: {err}");
            assert!(err.contains("strict mode"), "Got: {err}");
        }

        let invalid_config_map =
            [("connectivity".to_owned(), serde_json::json!({ "usb_socket_path": 123 }))]
                .into_iter()
                .collect();
        let invalid_strict_ctx = EnvironmentContext::strict(
            ffx_config::environment::ExecutableKind::Test,
            invalid_config_map,
        )
        .unwrap();
        let mut notifier = ffx_diagnostics::StringNotifier::new();
        let err = format!(
            "{:#}",
            ConnectTransport::new(&invalid_strict_ctx, &provider)
                .check_with_notifier(handle, &mut notifier)
                .await
                .unwrap_err()
        );
        assert!(
            err.contains(&format!(
                "Failed to read '{}' from config",
                usb_driver_api::CONFIG_USB_SOCKET_PATH
            )),
            "Got: {err}"
        );
        assert!(err.contains("Conversion"), "Got: {err}");
        assert!(!err.contains("not configured in strict mode"), "Got: {err}");
    }
}
