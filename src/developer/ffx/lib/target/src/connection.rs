// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fidl_pipe::FidlPipe;
use crate::transport_connector::{
    ConnectionStreamError, TargetConnectionError, TransportConnector,
};
use anyhow::Result;
use async_lock::Mutex;
use fdomain_client::fidl::DiscoverableProtocolMarker;
use fdomain_fuchsia_developer_remotecontrol::{
    RemoteControlMarker as FDRemoteControlMarker, RemoteControlProxy as FDRemoteControlProxy,
};
use fdomain_fuchsia_io as fio;
use ffx_ssh::parse::HostAddr;
use fidl::prelude::*;
use fidl_fuchsia_developer_remotecontrol::{RemoteControlMarker, RemoteControlProxy};
use fidl_fuchsia_io as fio_f;
use std::net::SocketAddr;
use std::sync::Arc;

#[derive(Debug)]
struct RcsInfo {
    node_id: overnet_core::NodeId,
    // Need access to the main RCS to prevent the underlying overnet loop from closing on itself.
    _rcs_proxy: RemoteControlProxy,
}

/// Represents a direct connection to a Fuchsia target.
#[derive(Debug)]
pub struct Connection {
    overnet: Option<OvernetClient>,
    fdomain: Mutex<Option<Arc<fdomain_client::Client>>>,
    fidl_pipe: FidlPipe,
    rcs_info: Mutex<Option<RcsInfo>>,
    // Pre-opened FDomain RCS proxy (for example, from identity verification during connect)
    // handed off once to the next `rcs_proxy_fdomain()` caller so `into_channel()` callers
    // keep exclusive ownership and retries after channel closure open a fresh proxy.
    preopened_rcs_proxy_fdomain: Mutex<Option<FDRemoteControlProxy>>,
}

#[derive(thiserror::Error, Debug)]
pub enum ConnectionError {
    #[error("starting connection with connector {0}: {1}")]
    ConnectionStartError(String, String),
    #[error("internal error: {0}")]
    InternalError(#[from] anyhow::Error),
    #[error("knock error: {0}")]
    KnockError(#[from] crate::KnockError),
    #[error("opening Overnet toolbox: {0}")]
    OvernetToolbox(#[from] OvernetToolboxError),
    #[error("Overnet isn't supported for this target")]
    OvernetUnsupported,
}

/// Errors encountered when opening the `toolbox` `svc` directory over an Overnet connection.
#[derive(thiserror::Error, Debug)]
pub enum OvernetToolboxError {
    #[error("FIDL error {context} for '{moniker}': {source}")]
    Fidl {
        context: &'static str,
        moniker: &'static str,
        #[source]
        source: fidl::Error,
    },
    #[error(
        "failed to open RealmQuery capability at '{primary}' ({primary_err:?}) or '{fallback}' ({fallback_err:?})"
    )]
    ConnectRealmQuery {
        primary: &'static str,
        primary_err: fidl_fuchsia_developer_remotecontrol::ConnectCapabilityError,
        fallback: &'static str,
        fallback_err: fidl_fuchsia_developer_remotecontrol::ConnectCapabilityError,
    },
    #[error("failed to open '{moniker}' namespace directory: {error:?}")]
    OpenNamespaceDir { moniker: &'static str, error: fidl_fuchsia_sys2::OpenError },
}

#[derive(thiserror::Error, Debug)]
pub enum WrappedConnectionError {
    #[error("{original:?}\n{pipe_errors:?}")]
    WithPipeErrors { original: anyhow::Error, pipe_errors: Vec<ConnectionStreamError> },
    #[error("{0:?}")]
    NoPipeErrors(anyhow::Error),
}

impl Connection {
    /// Attempts to create a direct connection to a Fuchsia device using the passed connector. This
    /// constructor will not attempt to wait for a timeout, so it is best to use one against this
    /// function if you don't intend to wait an inordinate amount of time for the connection to
    /// complete.
    ///
    /// When the `Connection` object is returned, this means that a successful direct connection to
    /// a Fuchsia device has occurred.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionError::ConnectionStartError` for fatal connector errors, or
    /// `ConnectionError::KnockError(KnockError::NonCritical(_))` for transient/non-fatal
    /// connector errors.
    pub async fn new(
        connector: impl TransportConnector + 'static,
    ) -> Result<Self, ConnectionError> {
        let connector_debug_string = format!("{connector:?}");
        let (fidl_pipe, node, client) =
            FidlPipe::start_internal(connector).await.map_err(|e| match e {
                TargetConnectionError::Fatal(err) => ConnectionError::ConnectionStartError(
                    connector_debug_string,
                    format!("{err:#}"),
                ),
                TargetConnectionError::NonFatal(err) => ConnectionError::KnockError(
                    crate::KnockError::NonCritical(crate::KnockNonCriticalError::RcsKnockFailed {
                        detail: format!(
                            "starting connection with connector {connector_debug_string}: {err:#}"
                        ),
                    }),
                ),
            })?;
        let overnet = node.map(|node| OvernetClient { node });
        Ok(Self {
            overnet,
            fdomain: Mutex::new(client),
            fidl_pipe,
            rcs_info: Default::default(),
            preopened_rcs_proxy_fdomain: Default::default(),
        })
    }

    /// Attempts to connect to an FDomain client. Will start a pass-through client if necessary,
    /// returning `true` for the second item in the tuple if this is indeed a pass-through client.
    pub async fn fdomain_client(
        &self,
    ) -> Result<(Arc<fdomain_client::Client>, bool), ConnectionError> {
        let mut fdomain = self.fdomain.lock().await;
        if let Some(fdomain) = fdomain.clone() {
            Ok((fdomain, self.overnet.is_some()))
        } else {
            let client = self.pass_thru_client().await?;
            *fdomain = Some(client);
            Ok((fdomain.clone().unwrap(), true))
        }
    }

    /// Attempts to retrieve an instance of the remote control proxy. When invoked for the first
    /// time, this function will run indefinitely until it finds a remote control proxy, so it is
    /// the caller's responsibility to time out.
    pub async fn rcs_proxy(&self) -> Result<RemoteControlProxy, ConnectionError> {
        let mut rcs_info = self.rcs_info.lock().await;
        let overnet = self.overnet.as_ref().ok_or(ConnectionError::OvernetUnsupported)?;
        if rcs_info.is_none() {
            let (proxy, node_id) = overnet.connect_remote_control().await.map_err(|e| {
                crate::KnockError::NonCritical(crate::KnockNonCriticalError::Custom(format!(
                    "getting RCS proxy: {}",
                    self.wrap_connection_errors(e)
                )))
            })?;
            *rcs_info = Some(RcsInfo { _rcs_proxy: proxy, node_id });
        }
        let (remote_proxy, remote_server_end) =
            fidl::endpoints::create_proxy::<RemoteControlMarker>();
        let node_id = rcs_info.as_ref().unwrap().node_id;
        overnet
            .node
            .connect_to_service(
                node_id,
                RemoteControlMarker::PROTOCOL_NAME,
                remote_server_end.into_channel(),
            )
            .await
            .map_err(|e| {
                crate::KnockError::NonCritical(crate::KnockNonCriticalError::Custom(format!(
                    "connecting to new RCS proxy: {}",
                    self.wrap_connection_errors(e)
                )))
            })?;
        emit_rcs_proxy_event("overnet", None).await;
        log::debug!("Overnet RCS Proxy established");
        Ok(remote_proxy)
    }

    /// Attempts to retrieve an instance of the remote control proxy. When invoked for the first
    /// time, this function will run indefinitely until it finds a remote control proxy, so it is
    /// the caller's responsibility to time out.
    pub async fn rcs_proxy_fdomain(&self) -> Result<FDRemoteControlProxy, ConnectionError> {
        if let Some(proxy) = self.preopened_rcs_proxy_fdomain.lock().await.take() {
            return Ok(proxy);
        }
        let (fdomain, pass_thru) = self.fdomain_client().await?;
        let (proxy, server_end) = fdomain.create_proxy::<FDRemoteControlMarker>();
        let ns = fdomain.namespace().await.map_err(|e| ConnectionError::InternalError(e.into()))?;
        let ns = fio::DirectoryProxy::new(ns);
        ns.open(
            FDRemoteControlMarker::PROTOCOL_NAME,
            fio::Flags::PROTOCOL_SERVICE,
            &fio::Options::default(),
            server_end.into_channel(),
        )
        .map_err(|e| ConnectionError::InternalError(e.into()))?;

        emit_rcs_proxy_event("fdomain", Some(pass_thru)).await;
        log::debug!("FDomain RCS Proxy established (pass-thru: {pass_thru})");
        Ok(proxy)
    }

    pub(crate) async fn stash_rcs_proxy_fdomain(&self, proxy: FDRemoteControlProxy) {
        *self.preopened_rcs_proxy_fdomain.lock().await = Some(proxy);
    }

    /// Takes a given connection error and, if there have been underlying connection errors, adds
    /// additional context to the passed error, else leaves the error the same.
    ///
    /// This function is used to overcome some of the shortcomings around FIDL errors, as on the
    /// host they are being used to simulate what is essentially a networked connection, and not an
    /// OS-backed operation (like when using FIDL on a Fuchsia device).
    pub fn wrap_connection_errors(&self, e: anyhow::Error) -> WrappedConnectionError {
        if let Some(pipe_errors) = self.fidl_pipe.try_drain_errors() {
            return WrappedConnectionError::WithPipeErrors { original: e, pipe_errors };
        }
        WrappedConnectionError::NoPipeErrors(e)
    }

    /// The device to which we are connected.
    pub fn device_address(&self) -> Option<SocketAddr> {
        self.fidl_pipe.device_address()
    }

    /// The ssh host address from the perspective of the device.
    pub fn host_ssh_address(&self) -> Option<HostAddr> {
        self.fidl_pipe.host_ssh_address()
    }

    /// Get an FDomain client that just forwards to Overnet.
    async fn pass_thru_client(&self) -> Result<Arc<fdomain_client::Client>, ConnectionError> {
        let rcs = self.rcs_proxy().await?;
        let toolbox = open_overnet_toolbox_svc(&rcs).await?;

        Ok(fdomain_local::local_client(move || {
            let (client, server) = fidl::endpoints::create_endpoints();
            if let Err(error) = toolbox.open(
                ".",
                fio_f::Flags::PROTOCOL_DIRECTORY | fio_f::PERM_READABLE,
                &fio_f::Options::default(),
                server.into(),
            ) {
                log::debug!("Could not open svc folder in toolbox namespace: {}", error);
            };
            Ok(client)
        }))
    }

    pub fn fake(fidl_pipe: FidlPipe) -> Self {
        Self {
            overnet: None,
            fdomain: Mutex::new(None),
            fidl_pipe,
            rcs_info: Mutex::new(None),
            preopened_rcs_proxy_fdomain: Mutex::new(None),
        }
    }

    /// Testing function for constructing from an already built FDomain client.
    ///
    /// No other action should be necessary, but note that all other error-handling functions will
    /// return nothing of use. All connection-related errors will have to surface from the
    /// [fdomain_client::Client].
    ///
    /// Methods like [Self::rcs_proxy] and other non-fdomain methods won't return anything useful,
    /// or may panic.
    pub fn from_fdomain_client(client: Arc<fdomain_client::Client>) -> Self {
        Self {
            overnet: None,
            fdomain: Mutex::new(Some(client)),
            fidl_pipe: FidlPipe::fake(None),
            rcs_info: Mutex::new(None),
            preopened_rcs_proxy_fdomain: Mutex::new(None),
        }
    }

    pub fn is_terminated(&self) -> bool {
        self.fidl_pipe.is_terminated()
    }
}

pub(crate) async fn emit_rcs_proxy_event(ty: &str, pass_thru: Option<bool>) {
    let fields = if let Some(pass_thru) = pass_thru {
        [("pass-thru", pass_thru.into())].into_iter().collect()
    } else {
        std::collections::BTreeMap::new()
    };

    let _ = analytics::add_custom_event(Some("ffx_rcs_proxy"), Some(ty), None, fields).await;
}

const LEGACY_TOOLBOX_MONIKER: &str = "core/toolbox";

/// Connects to `fuchsia.sys2.RealmQuery.root` inside the given toolbox moniker.
async fn connect_overnet_realm_query(
    rcs: &RemoteControlProxy,
    moniker: &'static str,
) -> Result<
    Result<
        fidl_fuchsia_sys2::RealmQueryProxy,
        fidl_fuchsia_developer_remotecontrol::ConnectCapabilityError,
    >,
    OvernetToolboxError,
> {
    let (query, server) = fidl::endpoints::create_proxy::<fidl_fuchsia_sys2::RealmQueryMarker>();
    let capability_name =
        format!("svc/{}.root", fidl_fuchsia_sys2::RealmQueryMarker::PROTOCOL_NAME);
    let res = rcs
        .connect_capability(
            moniker,
            fidl_fuchsia_sys2::OpenDirType::NamespaceDir,
            &capability_name,
            server.into_channel(),
        )
        .await
        .map_err(|source| OvernetToolboxError::Fidl {
            context: "communicating with RCS",
            moniker,
            source,
        })?;
    Ok(res.map(|()| query))
}

/// Opens the `svc` directory of the `toolbox` component over an Overnet RCS connection.
///
/// `RemoteControl.ConnectCapability` opens entries with `Flags::PROTOCOL_SERVICE`, which rejects
/// directories (`svc`). Instead, obtain `RealmQuery.root` and open the component's namespace
/// directory with `RealmQuery.OpenDirectory`, then open `svc` as a directory.
async fn open_overnet_toolbox_svc(
    rcs: &RemoteControlProxy,
) -> Result<fio_f::DirectoryProxy, OvernetToolboxError> {
    let (query, moniker) = match connect_overnet_realm_query(rcs, rcs::toolbox::MONIKER).await? {
        Ok(query) => (query, rcs::toolbox::MONIKER),
        Err(primary_err) => {
            log::debug!(
                "Failed to open RealmQuery at '{}' ({primary_err:?}); falling back to '{LEGACY_TOOLBOX_MONIKER}'",
                rcs::toolbox::MONIKER
            );
            let query = connect_overnet_realm_query(rcs, LEGACY_TOOLBOX_MONIKER).await?.map_err(
                |fallback_err| OvernetToolboxError::ConnectRealmQuery {
                    primary: rcs::toolbox::MONIKER,
                    primary_err,
                    fallback: LEGACY_TOOLBOX_MONIKER,
                    fallback_err,
                },
            )?;
            (query, LEGACY_TOOLBOX_MONIKER)
        }
    };
    let (ns_dir, ns_server) = fidl::endpoints::create_proxy::<fio_f::DirectoryMarker>();
    query
        .open_directory(moniker, fidl_fuchsia_sys2::OpenDirType::NamespaceDir, ns_server)
        .await
        .map_err(|source| OvernetToolboxError::Fidl {
            context: "opening namespace directory",
            moniker,
            source,
        })?
        .map_err(|error| OvernetToolboxError::OpenNamespaceDir { moniker, error })?;
    let (svc_dir, svc_server) = fidl::endpoints::create_proxy::<fio_f::DirectoryMarker>();
    ns_dir
        .open(
            "svc",
            fio_f::Flags::PROTOCOL_DIRECTORY | fio_f::PERM_READABLE,
            &fio_f::Options::default(),
            svc_server.into_channel(),
        )
        .map_err(|source| OvernetToolboxError::Fidl {
            context: "opening svc directory",
            moniker,
            source,
        })?;
    Ok(svc_dir)
}

#[derive(Debug)]
struct OvernetClient {
    node: Arc<overnet_core::Router>,
}

impl OvernetClient {
    /// Attempts to locate a node exposing `RemoteControlMarker::PROTOCOL_NAME` as a service. Will
    /// wait indefinitely until this is found.
    async fn locate_remote_control_node(&self) -> Result<overnet_core::NodeId> {
        let lpc = self.node.new_list_peers_context().await;
        loop {
            let new_peers = lpc.list_peers().await?;
            if let Some(id) = new_peers
                .iter()
                .find(|p| p.services.iter().any(|s| s == RemoteControlMarker::PROTOCOL_NAME))
                .map(|p| p.node_id)
            {
                return Ok(id);
            }
        }
    }

    /// This is the remote control proxy that should be used for everything.
    ///
    /// If this is dropped, it will close the FidlPipe connection.
    ///
    /// This function will not return if the remote control marker cannot be found on overnet, so
    /// the caller should ensure a proper timeout is handled for potentially indefinite waiting.
    pub(crate) async fn connect_remote_control(
        &self,
    ) -> Result<(RemoteControlProxy, overnet_core::NodeId)> {
        let (server, client) = fidl::Channel::create();
        let node_id = self.locate_remote_control_node().await?;
        let _ = self
            .node
            .connect_to_service(node_id, RemoteControlMarker::PROTOCOL_NAME, server)
            .await?;
        let proxy = RemoteControlProxy::new(fidl::AsyncChannel::from_channel(client));
        Ok((proxy, node_id))
    }
}

#[cfg(test)]
mod testing {
    use super::*;
    use crate::transport_connector::{OvernetConnection, TargetConnection, TargetConnectionError};
    use async_channel::Receiver;
    use fidl_fuchsia_developer_remotecontrol as rcs_fidl;
    use fuchsia_async::{Task, Timer};
    use futures::{FutureExt, StreamExt, TryStreamExt};
    use std::time::Duration;

    fn create_overnet_circuit(router: Arc<overnet_core::Router>) -> fidl::AsyncSocket {
        let (local_socket, remote_socket) = fidl::Socket::create_stream();
        let local_socket = fidl::AsyncSocket::from_socket(local_socket);

        let socket = fidl::AsyncSocket::from_socket(remote_socket);
        let (mut rx, mut tx) = futures::AsyncReadExt::split(socket);
        Task::spawn(async move {
            let (errors_sender, errors) = futures::channel::mpsc::unbounded();
            if let Err(e) = futures::future::join(
                circuit::multi_stream::multi_stream_node_connection_to_async(
                    router.circuit_node(),
                    &mut rx,
                    &mut tx,
                    true,
                    circuit::Quality::NETWORK,
                    errors_sender,
                    "client".to_owned(),
                ),
                errors
                    .map(|e| {
                        eprintln!("A client circuit stream failed: {e:?}");
                    })
                    .collect::<()>(),
            )
            .map(|(result, ())| result)
            .await
            {
                if let circuit::Error::ConnectionClosed(msg) = e {
                    eprintln!("testing overnet link closed: {:?}", msg);
                } else {
                    eprintln!("error handling Overnet link: {:?}", e);
                }
            }
        })
        .detach();

        local_socket
    }

    #[derive(Debug, Clone, Eq, PartialEq)]
    pub enum FakeOvernetBehavior {
        CloseRcsImmediately,
        KeepRcsOpen,
        FailNonFatalOnce,
        LegacyToolboxOnly,
    }

    #[derive(Debug)]
    pub struct FakeOvernet {
        circuit_node: Arc<overnet_core::Router>,
        error_receiver: Receiver<ConnectionStreamError>,
        behavior: FakeOvernetBehavior,
        already_failed: bool,
    }

    impl FakeOvernet {
        pub fn new(
            circuit_node: Arc<overnet_core::Router>,
            error_receiver: Receiver<ConnectionStreamError>,
            behavior: FakeOvernetBehavior,
        ) -> Self {
            Self { circuit_node, error_receiver, behavior, already_failed: false }
        }

        fn serve_toolbox_svc_dir(
            scope: &fuchsia_async::ScopeHandle,
            server_end: fidl::endpoints::ServerEnd<fio_f::DirectoryMarker>,
        ) {
            let child_scope = scope.clone();
            scope.spawn_local(async move {
                let mut stream = server_end.into_stream();
                while let Ok(Some(req)) = stream.try_next().await {
                    if let fio_f::DirectoryRequest::Open { path, flags, object, .. } = req {
                        if path == "." {
                            assert!(
                                flags.contains(
                                    fio_f::Flags::PROTOCOL_DIRECTORY | fio_f::PERM_READABLE
                                ),
                                "expected directory flags opening '.', got {flags:?}"
                            );
                            Self::serve_toolbox_svc_dir(
                                &child_scope,
                                fidl::endpoints::ServerEnd::new(object),
                            );
                        } else if path == rcs_fidl::RemoteControlMarker::PROTOCOL_NAME {
                            let server_end = fidl::endpoints::ServerEnd::<
                                rcs_fidl::RemoteControlMarker,
                            >::new(object);
                            let rcs_scope = child_scope.clone();
                            child_scope.spawn_local(async move {
                                let mut rcs_stream = server_end.into_stream();
                                while let Ok(Some(req)) = rcs_stream.try_next().await {
                                    Self::handle_transaction(
                                        &rcs_scope,
                                        &FakeOvernetBehavior::KeepRcsOpen,
                                        req,
                                    );
                                }
                            });
                        }
                    }
                }
            });
        }

        fn handle_transaction(
            scope: &fuchsia_async::ScopeHandle,
            behavior: &FakeOvernetBehavior,
            req: rcs_fidl::RemoteControlRequest,
        ) {
            match req {
                rcs_fidl::RemoteControlRequest::EchoString { value, responder } => {
                    responder.send(&value).unwrap()
                }
                rcs_fidl::RemoteControlRequest::ConnectCapability {
                    moniker,
                    capability_set,
                    capability_name,
                    server_channel,
                    responder,
                } => match capability_name.as_str() {
                    rcs_fidl::RemoteControlMarker::PROTOCOL_NAME => {
                        scope.spawn_local(async {
                            let mut stream = fidl::endpoints::ServerEnd::<
                                rcs_fidl::RemoteControlMarker,
                            >::new(server_channel)
                            .into_stream();
                            while let Ok(Some(request)) = stream.try_next().await {
                                match request {
                                    rcs_fidl::RemoteControlRequest::EchoString {
                                        value,
                                        responder,
                                    } => responder.send(&value).unwrap(),
                                    _ => unreachable!(),
                                }
                            }
                        });
                        responder.send(Ok(())).unwrap();
                    }
                    "svc/fuchsia.sys2.RealmQuery.root" => {
                        assert_eq!(capability_set, fidl_fuchsia_sys2::OpenDirType::NamespaceDir);
                        if matches!(behavior, FakeOvernetBehavior::LegacyToolboxOnly)
                            && moniker == rcs::toolbox::MONIKER
                        {
                            responder
                                .send(Err(rcs_fidl::ConnectCapabilityError::NoMatchingComponent))
                                .unwrap();
                            return;
                        }
                        let expected_moniker = moniker;
                        let rq_scope = scope.clone();
                        scope.spawn_local(async move {
                            let mut stream = fidl::endpoints::ServerEnd::<
                                fidl_fuchsia_sys2::RealmQueryMarker,
                            >::new(server_channel)
                            .into_stream();
                            while let Ok(Some(req)) = stream.try_next().await {
                                if let fidl_fuchsia_sys2::RealmQueryRequest::OpenDirectory {
                                    moniker,
                                    dir_type,
                                    object,
                                    responder,
                                } = req
                                {
                                    assert_eq!(moniker, expected_moniker);
                                    assert_eq!(
                                        dir_type,
                                        fidl_fuchsia_sys2::OpenDirType::NamespaceDir
                                    );
                                    let dir_scope = rq_scope.clone();
                                    rq_scope.spawn_local(async move {
                                        let mut dir_stream = object.into_stream();
                                        while let Ok(Some(dir_request)) = dir_stream.try_next().await
                                        {
                                            if let fio_f::DirectoryRequest::Open {
                                                path,
                                                flags,
                                                object,
                                                ..
                                            } = dir_request
                                            {
                                                assert_eq!(path, "svc");
                                                assert!(
                                                    flags.contains(
                                                        fio_f::Flags::PROTOCOL_DIRECTORY
                                                            | fio_f::PERM_READABLE
                                                    ),
                                                    "expected directory flags opening 'svc', got {flags:?}"
                                                );
                                                Self::serve_toolbox_svc_dir(
                                                    &dir_scope,
                                                    fidl::endpoints::ServerEnd::new(object),
                                                );
                                            }
                                        }
                                    });
                                    let _ = responder.send(Ok(()));
                                }
                            }
                        });
                        responder.send(Ok(())).unwrap();
                    }
                    c => panic!("Received an unexpected capability name: {c}"),
                },
                _ => panic!("Received an unexpected request: {req:?}"),
            }
        }
    }

    impl TransportConnector for FakeOvernet {
        const CONNECTION_TYPE: &'static str = "fake";
        async fn connect(&mut self) -> Result<TargetConnection, TargetConnectionError> {
            if let FakeOvernetBehavior::FailNonFatalOnce = self.behavior {
                if !self.already_failed {
                    self.already_failed = true;
                    Timer::new(Duration::from_secs(5)).await;
                    return Err(TargetConnectionError::NonFatal(anyhow::anyhow!(
                        "awww, we have to try again (for testing, of course)!"
                    )));
                }
            }
            let circuit_socket = create_overnet_circuit(self.circuit_node.clone());
            let (rcs_sender, rcs_receiver) = async_channel::unbounded();
            let behavior = self.behavior.clone();
            let reg_behavior = behavior.clone();
            self.circuit_node
                .register_service(
                    rcs_fidl::RemoteControlMarker::PROTOCOL_NAME.to_owned(),
                    move |channel| {
                        if matches!(reg_behavior, FakeOvernetBehavior::CloseRcsImmediately) {
                            drop(channel);
                            return Ok(());
                        }
                        let _ = rcs_sender.try_send(channel).unwrap();
                        Ok(())
                    },
                )
                .await
                .unwrap();
            let rcs_task = Task::local(async move {
                let scope = fuchsia_async::Scope::new_with_name("fake_overnet_rcs");
                while let Ok(channel) = rcs_receiver.recv().await {
                    let mut stream = rcs_fidl::RemoteControlRequestStream::from_channel(
                        fidl::AsyncChannel::from_channel(channel),
                    );
                    let conn_scope = scope.to_handle();
                    let conn_behavior = behavior.clone();
                    scope.spawn_local(async move {
                        while let Ok(Some(req)) = stream.try_next().await {
                            Self::handle_transaction(&conn_scope, &conn_behavior, req);
                        }
                    });
                }
                scope.join().await;
            });
            let (circuit_reader, circuit_writer) = tokio::io::split(circuit_socket);
            Ok(TargetConnection::Overnet(OvernetConnection {
                output: Box::new(tokio::io::BufReader::new(circuit_reader)),
                input: Box::new(circuit_writer),
                errors: self.error_receiver.clone(),
                main_task: Some(rcs_task),
            }))
        }
    }
}

#[cfg(test)]
mod test {
    use super::testing::*;
    use super::*;
    use fdomain_client::fidl::Proxy as _;

    #[fuchsia::test]
    async fn test_overnet_rcs_knock() {
        let circuit_node = overnet_core::Router::new(None).unwrap();
        let (_sender, error_receiver) = async_channel::unbounded();
        let circuit = FakeOvernet::new(
            circuit_node.clone(),
            error_receiver,
            FakeOvernetBehavior::KeepRcsOpen,
        );
        let conn = Connection::new(circuit).await.expect("making connection");
        assert!(conn.rcs_proxy().await.is_ok());
    }

    #[fuchsia::test]
    async fn test_overnet_rcs_knock_non_fatal_propagated() {
        let circuit_node = overnet_core::Router::new(None).unwrap();
        let (_sender, error_receiver) = async_channel::unbounded();
        let circuit = FakeOvernet::new(
            circuit_node.clone(),
            error_receiver,
            FakeOvernetBehavior::FailNonFatalOnce,
        );
        let res = Connection::new(circuit).await;
        assert!(matches!(res, Err(ConnectionError::KnockError(crate::KnockError::NonCritical(_)))));
    }

    #[fuchsia::test]
    async fn test_overnet_rcs_knock_failure_disconnect() {
        let circuit_node = overnet_core::Router::new(None).unwrap();
        let (error_sender, error_receiver) = async_channel::unbounded();
        let circuit = FakeOvernet::new(
            circuit_node.clone(),
            error_receiver,
            FakeOvernetBehavior::CloseRcsImmediately,
        );
        let conn = Connection::new(circuit).await.expect("making connection");
        error_sender.send(anyhow::anyhow!("kaboom").into()).await.unwrap();
        let err = conn.rcs_proxy().await.unwrap().echo_string("").await;
        assert!(err.is_err());
        let err_string = conn.wrap_connection_errors(err.unwrap_err().into()).to_string();
        assert!(err_string.contains("kaboom"), "'kaboom' should be in '{}'", err_string);
    }

    #[fuchsia::test]
    async fn test_overnet_rcs_echo_multiple_times() {
        let circuit_node = overnet_core::Router::new(None).unwrap();
        let (_sender, error_receiver) = async_channel::unbounded();
        let circuit = FakeOvernet::new(
            circuit_node.clone(),
            error_receiver,
            FakeOvernetBehavior::KeepRcsOpen,
        );
        let conn = Connection::new(circuit).await.expect("making connection");
        let rcs = conn.rcs_proxy().await.unwrap();
        assert_eq!(rcs.echo_string("foobart").await.unwrap(), "foobart".to_owned());
        let rcs2 = conn.rcs_proxy().await.unwrap();
        assert_eq!(rcs2.echo_string("foobarr").await.unwrap(), "foobarr".to_owned());
        drop(rcs);
        drop(rcs2);
        let rcs3 = conn.rcs_proxy().await.unwrap();
        assert_eq!(rcs3.echo_string("foobarz").await.unwrap(), "foobarz".to_owned());
    }

    async fn fake_overnet_connection(behavior: FakeOvernetBehavior) -> Connection {
        let circuit_node = overnet_core::Router::new(None).unwrap();
        let (_sender, error_receiver) = async_channel::unbounded();
        let circuit = FakeOvernet::new(circuit_node, error_receiver, behavior);
        Connection::new(circuit).await.expect("making connection")
    }

    #[fuchsia::test]
    async fn test_overnet_fdomain_pass_thru_client() {
        let conn = fake_overnet_connection(FakeOvernetBehavior::KeepRcsOpen).await;

        let (_, is_pass_thru_first) = conn.fdomain_client().await.unwrap();
        assert!(is_pass_thru_first);
        // Subsequent cached lookups must still report `pass_thru == true`.
        let (_, is_pass_thru_cached) = conn.fdomain_client().await.unwrap();
        assert!(is_pass_thru_cached);

        let rcs = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(rcs.echo_string("overnet-ok").await.unwrap(), "overnet-ok");
    }

    #[fuchsia::test]
    async fn test_overnet_fdomain_pass_thru_legacy_toolbox_fallback() {
        let conn = fake_overnet_connection(FakeOvernetBehavior::LegacyToolboxOnly).await;

        let (_, is_pass_thru) = conn.fdomain_client().await.unwrap();
        assert!(is_pass_thru);

        let rcs = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(rcs.echo_string("legacy-ok").await.unwrap(), "legacy-ok");
    }

    #[fuchsia::test]
    async fn test_open_overnet_toolbox_svc_fails_fast_on_fidl_error() {
        use futures::TryStreamExt as _;
        let (rcs, mut stream) = fidl::endpoints::create_proxy_and_stream::<RemoteControlMarker>();
        let server = fuchsia_async::Task::local(async move {
            let mut seen = Vec::new();
            if let Ok(Some(
                fidl_fuchsia_developer_remotecontrol::RemoteControlRequest::ConnectCapability {
                    moniker,
                    ..
                },
            )) = stream.try_next().await
            {
                seen.push(moniker);
            }
            // Drop responder and stream immediately to simulate a closed RCS channel.
            seen
        });

        let err = open_overnet_toolbox_svc(&rcs).await.unwrap_err();
        assert!(
            matches!(err, OvernetToolboxError::Fidl { moniker: "toolbox", .. }),
            "expected Fidl error on primary moniker, got: {err:?}"
        );
        assert_eq!(server.await, vec!["toolbox"]);
    }

    #[fuchsia::test]
    async fn test_open_overnet_toolbox_svc_reports_both_capability_errors() {
        use fidl_fuchsia_developer_remotecontrol::ConnectCapabilityError;
        use futures::TryStreamExt as _;
        let (rcs, mut stream) = fidl::endpoints::create_proxy_and_stream::<RemoteControlMarker>();
        let server = fuchsia_async::Task::local(async move {
            while let Ok(Some(req)) = stream.try_next().await {
                let fidl_fuchsia_developer_remotecontrol::RemoteControlRequest::ConnectCapability {
                    moniker,
                    responder,
                    ..
                } = req
                else {
                    panic!("unexpected request: {req:?}");
                };
                match moniker.as_str() {
                    "toolbox" => responder
                        .send(Err(ConnectCapabilityError::CapabilityConnectFailed))
                        .unwrap(),
                    "core/toolbox" => {
                        responder.send(Err(ConnectCapabilityError::NoMatchingComponent)).unwrap()
                    }
                    other => panic!("unexpected moniker: {other}"),
                }
            }
        });

        let err = open_overnet_toolbox_svc(&rcs).await.unwrap_err();
        drop(rcs);
        server.await;
        assert!(
            matches!(
                err,
                OvernetToolboxError::ConnectRealmQuery {
                    primary: "toolbox",
                    primary_err: ConnectCapabilityError::CapabilityConnectFailed,
                    fallback: "core/toolbox",
                    fallback_err: ConnectCapabilityError::NoMatchingComponent,
                }
            ),
            "expected ConnectRealmQuery containing both errors, got: {err:?}"
        );
    }

    #[fuchsia::test]
    async fn test_native_fdomain_client_reports_not_pass_thru() {
        let client = fdomain_local::local_client_empty();
        let conn = Connection::from_fdomain_client(client);
        let (_, is_pass_thru) = conn.fdomain_client().await.unwrap();
        assert!(!is_pass_thru);
    }

    #[fuchsia::test]
    async fn test_rcs_proxy_fdomain_handoff_preserves_exclusive_ownership_and_reopens() {
        let (conn, counts) = crate::resolve::test::fake_rcs_connection(
            crate::resolve::test::fake_identity("a-node", "SER123"),
        );
        let rcs1 = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(
            rcs1.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
        assert_eq!(counts.opens(), 1);

        // Stashing hands the proxy off to the next caller without opening a second one,
        // while preserving exclusive ownership so `into_channel()` succeeds.
        conn.stash_rcs_proxy_fdomain(rcs1).await;
        let rcs2 = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(
            rcs2.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
        assert_eq!(counts.opens(), 1);
        assert!(rcs2.into_channel().is_ok());

        // Subsequent calls after the handoff open a fresh proxy rather than reusing a closed one.
        let rcs3 = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(
            rcs3.identify_host().await.unwrap().unwrap().serial_number.as_deref(),
            Some("SER123")
        );
        assert_eq!(counts.opens(), 2);
    }
}
