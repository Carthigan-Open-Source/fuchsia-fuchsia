// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implements `fuchsia.net.policy.socketproxy.SocketProviderConnector`.

use anyhow::{Context as _, Error};
use fidl::endpoints::ServerEnd;
use fidl_fuchsia_net_policy_socketproxy as fnp_socketproxy;
use fidl_fuchsia_posix_socket as fposix_socket;
use futures::{StreamExt as _, TryStreamExt as _};

use crate::socket_provider::{NamespaceConnector, ProtocolConnector, SocketProvider};

/// Serves `fuchsia.net.policy.socketproxy.SocketProviderConnector`, vending
/// configured `fuchsia.posix.socket.Provider` connections.
#[derive(Clone)]
pub(crate) struct SocketProviderConnector<C = NamespaceConnector> {
    default_provider: SocketProvider<C>,
}

impl<C> SocketProviderConnector<C> {
    pub(crate) fn new(default_provider: SocketProvider<C>) -> Self {
        Self { default_provider }
    }
}

impl<C: ProtocolConnector<fposix_socket::ProviderMarker>> SocketProviderConnector<C> {
    /// Run an instance of `fuchsia.net.policy.socketproxy.SocketProviderConnector`.
    pub(crate) async fn run(
        &self,
        stream: fnp_socketproxy::SocketProviderConnectorRequestStream,
    ) -> Result<(), Error> {
        stream
            .map(|result| result.context("failed request"))
            .try_for_each_concurrent(None, |request| async move {
                match request {
                    fnp_socketproxy::SocketProviderConnectorRequest::Connect {
                        options,
                        provider,
                        ..
                    } => {
                        if let Err(e) = self.handle_connect(options, provider).await {
                            log::warn!("Error serving configured socket Provider: {e:?}");
                        }
                    }
                    fnp_socketproxy::SocketProviderConnectorRequest::_UnknownMethod {
                        ordinal,
                        ..
                    } => {
                        log::warn!(
                            "Received unknown method with ordinal {ordinal} on \
                            SocketProviderConnector"
                        );
                    }
                }
                Ok(())
            })
            .await
    }

    /// Serves `provider` with the default network's marks when no token is
    /// given; network tokens are not yet supported.
    async fn handle_connect(
        &self,
        options: fnp_socketproxy::SocketProviderOptions,
        provider: ServerEnd<fposix_socket::ProviderMarker>,
    ) -> Result<(), Error> {
        let fnp_socketproxy::SocketProviderOptions { network_token, __source_breaking } = options;
        let Some(_token) = network_token else {
            return self.default_provider.run(provider.into_stream()).await;
        };

        if let Err(e) = provider.close_with_epitaph(fidl::Status::NOT_SUPPORTED) {
            log::debug!("Failed to close provider with NOT_SUPPORTED epitaph: {e:?}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use fidl_fuchsia_net::MarkDomain;
    use fidl_fuchsia_net_policy_properties as fnp_properties;
    use fidl_fuchsia_posix_socket::OptionalUint32;
    use fuchsia_async as fasync;
    use fuchsia_inspect_derive::IValue;
    use futures::lock::Mutex;
    use std::sync::Arc;

    const DEFAULT_MARK_1: u32 = 7;
    const UPDATED_DEFAULT_MARK_1: u32 = 9;

    fn spawn_mock_inner_provider(scope: &fasync::ScopeHandle) -> fposix_socket::ProviderProxy {
        let (proxy, mut stream) =
            fidl::endpoints::create_proxy_and_stream::<fposix_socket::ProviderMarker>();
        let child_scope = scope.clone();
        let _: fasync::JoinHandle<()> = scope.spawn(async move {
            while let Some(req) = stream.try_next().await.expect("inner provider request") {
                match req {
                    fposix_socket::ProviderRequest::StreamSocketWithOptions {
                        opts,
                        responder,
                        ..
                    } => {
                        let marks = crate::SocketMarks::from(opts.marks.unwrap_or_default());
                        let (socket_client, mut socket_stream) =
                            fidl::endpoints::create_request_stream::<
                                fposix_socket::StreamSocketMarker,
                            >();
                        responder.send(Ok(socket_client)).expect("send stream socket");
                        let _: fasync::JoinHandle<()> = child_scope.spawn(async move {
                            while let Some(sock_req) =
                                socket_stream.try_next().await.expect("stream socket request")
                            {
                                match sock_req {
                                    fposix_socket::StreamSocketRequest::GetMark {
                                        domain,
                                        responder,
                                    } => {
                                        let mark = match domain {
                                            MarkDomain::Mark1 => marks.mark_1,
                                            MarkDomain::Mark2 => marks.mark_2,
                                        };
                                        responder.send(Ok(&mark)).expect("send mark");
                                    }
                                    other => panic!("unexpected StreamSocketRequest: {other:?}"),
                                }
                            }
                        });
                    }
                    other => panic!("unexpected ProviderRequest: {other:?}"),
                }
            }
        });
        proxy
    }

    async fn create_socket_marks(provider: &fposix_socket::ProviderProxy) -> crate::SocketMarks {
        let socket = provider
            .stream_socket(fposix_socket::Domain::Ipv4, fposix_socket::StreamSocketProtocol::Tcp)
            .await
            .expect("stream_socket fidl")
            .expect("stream_socket ok")
            .into_proxy();
        let mark_1 =
            socket.get_mark(MarkDomain::Mark1).await.expect("get_mark fidl").expect("get_mark ok");
        let mark_2 =
            socket.get_mark(MarkDomain::Mark2).await.expect("get_mark fidl").expect("get_mark ok");
        crate::SocketMarks { mark_1, mark_2 }
    }

    async fn assert_provider_closed_with(
        provider: fposix_socket::ProviderProxy,
        expected: fidl::Status,
    ) {
        let mut events = provider.take_event_stream();
        assert_matches!(
            events.next().await,
            Some(Err(fidl::Error::ClientChannelClosed {
                epitaph: fidl::Epitaph::Explicit(Err(status)),
                ..
            })) if status == expected
        );
    }

    fn make_token() -> (fnp_properties::NetworkToken, zx::EventPair) {
        let (handle, peer) = zx::EventPair::create();
        (fnp_properties::NetworkToken { value: handle }, peer)
    }

    #[derive(Clone)]
    struct MockProviderConnector {
        scope: fasync::ScopeHandle,
    }

    impl ProtocolConnector<fposix_socket::ProviderMarker> for MockProviderConnector {
        fn connect(&self) -> Result<fposix_socket::ProviderProxy, Error> {
            Ok(spawn_mock_inner_provider(&self.scope))
        }
    }

    struct ConnectorHarness {
        default_marks: Arc<Mutex<IValue<crate::SocketMarks>>>,
        connector: fnp_socketproxy::SocketProviderConnectorProxy,
        _scope: fasync::Scope,
    }

    impl ConnectorHarness {
        fn new() -> Self {
            let scope = fasync::Scope::new();
            let default_marks = Arc::new(Mutex::new(IValue::new(crate::SocketMarks {
                mark_1: OptionalUint32::Value(DEFAULT_MARK_1),
                mark_2: OptionalUint32::Unset(fposix_socket::Empty),
            })));
            let mock_connector = MockProviderConnector { scope: scope.to_handle() };
            let socket_provider =
                SocketProvider::new_with_connector(Arc::clone(&default_marks), mock_connector);
            let connector_server = SocketProviderConnector::new(socket_provider);
            let (connector, connector_stream) = fidl::endpoints::create_proxy_and_stream::<
                fnp_socketproxy::SocketProviderConnectorMarker,
            >();
            let _: fasync::JoinHandle<()> = scope.spawn(async move {
                connector_server.run(connector_stream).await.expect("run connector");
            });
            Self { default_marks, connector, _scope: scope }
        }

        fn connect_provider(
            &self,
            network_token: Option<fnp_properties::NetworkToken>,
        ) -> fposix_socket::ProviderProxy {
            let (provider, server_end) =
                fidl::endpoints::create_proxy::<fposix_socket::ProviderMarker>();
            self.connector
                .connect(
                    fnp_socketproxy::SocketProviderOptions { network_token, ..Default::default() },
                    server_end,
                )
                .expect("connect provider");
            provider
        }
    }

    #[fuchsia::test]
    async fn connect_without_token_follows_default_network() {
        let harness = ConnectorHarness::new();
        let provider = harness.connect_provider(None);
        assert_eq!(
            create_socket_marks(&provider).await,
            crate::SocketMarks {
                mark_1: OptionalUint32::Value(DEFAULT_MARK_1),
                mark_2: OptionalUint32::Unset(fposix_socket::Empty),
            }
        );

        harness.default_marks.lock().await.iset(crate::SocketMarks {
            mark_1: OptionalUint32::Value(UPDATED_DEFAULT_MARK_1),
            mark_2: OptionalUint32::Unset(fposix_socket::Empty),
        });
        assert_eq!(
            create_socket_marks(&provider).await,
            crate::SocketMarks {
                mark_1: OptionalUint32::Value(UPDATED_DEFAULT_MARK_1),
                mark_2: OptionalUint32::Unset(fposix_socket::Empty),
            }
        );
    }

    #[fuchsia::test]
    async fn connect_with_token_returns_not_supported() {
        let harness = ConnectorHarness::new();
        let (token, _peer) = make_token();
        let provider = harness.connect_provider(Some(token));
        assert_provider_closed_with(provider, fidl::Status::NOT_SUPPORTED).await;

        // Connector stays usable after rejecting an unsupported option.
        let default_provider = harness.connect_provider(None);
        assert_eq!(
            create_socket_marks(&default_provider).await.mark_1,
            OptionalUint32::Value(DEFAULT_MARK_1)
        );
    }
}
