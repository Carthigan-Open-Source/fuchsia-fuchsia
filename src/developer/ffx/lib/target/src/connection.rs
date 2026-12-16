// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fidl_pipe::FidlPipe;
use crate::transport_connector::{
    ConnectionStreamError, TargetConnectionError, TransportConnector,
};
use anyhow::Result;
use async_lock::Mutex;
use fdomain_client::fidl::{DiscoverableProtocolMarker, Proxy as _};
use fdomain_fuchsia_developer_remotecontrol::{
    ConnectCapabilityError, RemoteControlMarker as FDRemoteControlMarker,
    RemoteControlProxy as FDRemoteControlProxy,
};
use fdomain_fuchsia_io as fio;
use fdomain_fuchsia_sys2 as fsys;
use ffx_ssh::parse::HostAddr;
use std::net::SocketAddr;
use std::sync::Arc;

/// Represents a direct connection to a Fuchsia target.
#[derive(Debug)]
pub struct Connection {
    overnet: Option<OvernetClient>,
    fdomain: Mutex<Option<Arc<fdomain_client::Client>>>,
    fidl_pipe: FidlPipe,
    // Pre-opened FDomain RCS proxy (for example, from identity verification during connect)
    // handed off once to the next `rcs_proxy_fdomain()` caller so `into_channel()` callers
    // keep exclusive ownership and retries after channel closure open a fresh proxy.
    preopened_rcs_proxy_fdomain: Mutex<Option<FDRemoteControlProxy>>,
    overnet_passthrough_task: Mutex<Option<fuchsia_async::Task<()>>>,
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
        primary_err: ConnectCapabilityError,
        fallback: &'static str,
        fallback_err: ConnectCapabilityError,
    },
    #[error("failed to open '{moniker}' namespace directory: {error:?}")]
    OpenNamespaceDir { moniker: &'static str, error: fsys::OpenError },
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
            preopened_rcs_proxy_fdomain: Default::default(),
            overnet_passthrough_task: Default::default(),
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
        let overnet = self.overnet.as_ref().ok_or(ConnectionError::OvernetUnsupported)?;
        let rcs_chan = overnet.connect_remote_control_channel().await.map_err(|e| {
            crate::KnockError::NonCritical(crate::KnockNonCriticalError::Custom(format!(
                "getting RCS proxy: {}",
                self.wrap_connection_errors(e)
            )))
        })?;
        emit_rcs_proxy_event("overnet", None).await;
        log::debug!("Overnet RCS channel established");

        let (ns_tx, mut ns_rx) = futures::channel::mpsc::unbounded();
        let (client, rcs_fd_chan) =
            fdomain_local::local_client_with_channel(rcs_chan, move |ns_chan| {
                let _ = ns_tx.unbounded_send(ns_chan);
            });
        let rcs =
            fdomain_client::fidl::ClientEnd::<FDRemoteControlMarker>::new(rcs_fd_chan).into_proxy();
        let toolbox = open_overnet_toolbox_svc(&rcs).await?;

        *self.overnet_passthrough_task.lock().await =
            Some(fuchsia_async::Task::spawn(async move {
                // Keep the main RCS proxy alive to prevent the underlying overnet loop from closing.
                let _rcs = rcs;
                while let Some(ns_chan) = futures::StreamExt::next(&mut ns_rx).await {
                    if let Err(error) = toolbox.open(
                        ".",
                        fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                        &fio::Options::default(),
                        ns_chan,
                    ) {
                        log::debug!("Could not open svc folder in toolbox namespace: {}", error);
                    }
                }
            }));

        Ok(client)
    }

    pub fn fake(fidl_pipe: FidlPipe) -> Self {
        Self {
            overnet: None,
            fdomain: Mutex::new(None),
            fidl_pipe,
            preopened_rcs_proxy_fdomain: Mutex::new(None),
            overnet_passthrough_task: Mutex::new(None),
        }
    }

    /// Testing function for constructing from an already built FDomain client.
    ///
    /// No other action should be necessary, but note that all other error-handling functions will
    /// return nothing of use. All connection-related errors will have to surface from the
    /// [fdomain_client::Client].
    ///
    /// Other non-fdomain methods won't return anything useful, or may panic.
    pub fn from_fdomain_client(client: Arc<fdomain_client::Client>) -> Self {
        Self {
            overnet: None,
            fdomain: Mutex::new(Some(client)),
            fidl_pipe: FidlPipe::fake(None),
            preopened_rcs_proxy_fdomain: Mutex::new(None),
            overnet_passthrough_task: Mutex::new(None),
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
    rcs: &FDRemoteControlProxy,
    moniker: &'static str,
) -> Result<Result<fsys::RealmQueryProxy, ConnectCapabilityError>, OvernetToolboxError> {
    let (query, server) = rcs.domain().create_proxy::<fsys::RealmQueryMarker>();
    let capability_name = format!("svc/{}.root", fsys::RealmQueryMarker::PROTOCOL_NAME);
    let res = rcs
        .connect_capability(
            moniker,
            fsys::OpenDirType::NamespaceDir,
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
    rcs: &FDRemoteControlProxy,
) -> Result<fio::DirectoryProxy, OvernetToolboxError> {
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
    let (ns_dir, ns_server) = query.domain().create_proxy::<fio::DirectoryMarker>();
    query
        .open_directory(moniker, fsys::OpenDirType::NamespaceDir, ns_server)
        .await
        .map_err(|source| OvernetToolboxError::Fidl {
            context: "opening namespace directory",
            moniker,
            source,
        })?
        .map_err(|error| OvernetToolboxError::OpenNamespaceDir { moniker, error })?;
    let (svc_dir, svc_server) = ns_dir.domain().create_proxy::<fio::DirectoryMarker>();
    ns_dir
        .open(
            "svc",
            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
            &fio::Options::default(),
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
    /// Attempts to locate a node exposing `FDRemoteControlMarker::PROTOCOL_NAME` as a service. Will
    /// wait indefinitely until this is found.
    async fn locate_remote_control_node(&self) -> Result<overnet_core::NodeId> {
        let lpc = self.node.new_list_peers_context().await;
        loop {
            let new_peers = lpc.list_peers().await?;
            if let Some(id) = new_peers
                .iter()
                .find(|p| p.services.iter().any(|s| s == FDRemoteControlMarker::PROTOCOL_NAME))
                .map(|p| p.node_id)
            {
                return Ok(id);
            }
        }
    }

    /// Connect to the remote control service on the target over Overnet and return the raw channel.
    ///
    /// This function will not return if the remote control marker cannot be found on overnet, so
    /// the caller should ensure a proper timeout is handled for potentially indefinite waiting.
    pub(crate) async fn connect_remote_control_channel(&self) -> Result<fdomain_local::RawChannel> {
        let (server, client) = fdomain_local::RawChannel::create();
        let node_id = self.locate_remote_control_node().await?;
        let _ = self
            .node
            .connect_to_service(node_id, FDRemoteControlMarker::PROTOCOL_NAME, server)
            .await?;
        Ok(client)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::transport_connector::{OvernetConnection, TargetConnection, TargetConnectionError};
    use async_channel::Receiver;
    use fdomain_fuchsia_developer_remotecontrol::RemoteControlRequest as FDRemoteControlRequest;
    use fuchsia_async::{Task, Timer};
    use futures::{FutureExt, StreamExt, TryStreamExt};
    use std::time::Duration;

    fn create_overnet_circuit(
        router: Arc<overnet_core::Router>,
    ) -> overnet_core::handle::AsyncSocket {
        let (local_socket, remote_socket) = overnet_core::handle::Socket::create_stream();
        let local_socket = overnet_core::handle::AsyncSocket::from_socket(local_socket);

        let socket = overnet_core::handle::AsyncSocket::from_socket(remote_socket);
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
    enum FakeOvernetBehavior {
        CloseRcsImmediately,
        KeepRcsOpen,
        FailNonFatalOnce,
        LegacyToolboxOnly,
    }

    #[derive(Debug)]
    struct FakeOvernet {
        circuit_node: Arc<overnet_core::Router>,
        error_receiver: Receiver<ConnectionStreamError>,
        behavior: FakeOvernetBehavior,
        already_failed: bool,
    }

    impl FakeOvernet {
        fn new(
            circuit_node: Arc<overnet_core::Router>,
            error_receiver: Receiver<ConnectionStreamError>,
            behavior: FakeOvernetBehavior,
        ) -> Self {
            Self { circuit_node, error_receiver, behavior, already_failed: false }
        }

        fn serve_toolbox_svc_dir(
            scope: &fuchsia_async::ScopeHandle,
            client: Arc<fdomain_client::Client>,
            server_end: fdomain_client::fidl::ServerEnd<fio::DirectoryMarker>,
        ) {
            let child_scope = scope.clone();
            scope.spawn_local(async move {
                let mut stream = server_end.into_stream();
                while let Ok(Some(req)) = stream.try_next().await {
                    if let fio::DirectoryRequest::Open { path, flags, object, .. } = req {
                        if path == "." {
                            assert!(
                                flags.contains(fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE),
                                "expected directory flags opening '.', got {flags:?}"
                            );
                            Self::serve_toolbox_svc_dir(
                                &child_scope,
                                client.clone(),
                                fdomain_client::fidl::ServerEnd::new(object),
                            );
                        } else if path == FDRemoteControlMarker::PROTOCOL_NAME {
                            let server_end =
                                fdomain_client::fidl::ServerEnd::<FDRemoteControlMarker>::new(
                                    object,
                                );
                            let rcs_scope = child_scope.clone();
                            let rcs_client = client.clone();
                            child_scope.spawn_local(async move {
                                let mut rcs_stream = server_end.into_stream();
                                while let Ok(Some(req)) = rcs_stream.try_next().await {
                                    Self::handle_transaction(
                                        &rcs_scope,
                                        &FakeOvernetBehavior::KeepRcsOpen,
                                        &rcs_client,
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
            client: &Arc<fdomain_client::Client>,
            req: FDRemoteControlRequest,
        ) {
            match req {
                FDRemoteControlRequest::EchoString { value, responder } => {
                    responder.send(&value).unwrap()
                }
                FDRemoteControlRequest::ConnectCapability {
                    moniker,
                    capability_set,
                    capability_name,
                    server_channel,
                    responder,
                } => match capability_name.as_str() {
                    FDRemoteControlMarker::PROTOCOL_NAME => {
                        let client = client.clone();
                        scope.spawn_local(async move {
                            let _client = client;
                            let mut stream =
                                fdomain_client::fidl::ServerEnd::<FDRemoteControlMarker>::new(
                                    server_channel,
                                )
                                .into_stream();
                            while let Ok(Some(request)) = stream.try_next().await {
                                match request {
                                    FDRemoteControlRequest::EchoString { value, responder } => {
                                        responder.send(&value).unwrap()
                                    }
                                    _ => unreachable!(),
                                }
                            }
                        });
                        responder.send(Ok(())).unwrap();
                    }
                    "svc/fuchsia.sys2.RealmQuery.root" => {
                        assert_eq!(capability_set, fsys::OpenDirType::NamespaceDir);
                        if matches!(behavior, FakeOvernetBehavior::LegacyToolboxOnly)
                            && moniker == rcs::toolbox::MONIKER
                        {
                            responder
                                .send(Err(ConnectCapabilityError::NoMatchingComponent))
                                .unwrap();
                            return;
                        }
                        let expected_moniker = moniker;
                        let rq_scope = scope.clone();
                        let rq_client = client.clone();
                        scope.spawn_local(async move {
                            let mut stream =
                                fdomain_client::fidl::ServerEnd::<fsys::RealmQueryMarker>::new(
                                    server_channel,
                                )
                                .into_stream();
                            while let Ok(Some(req)) = stream.try_next().await {
                                if let fsys::RealmQueryRequest::OpenDirectory {
                                    moniker,
                                    dir_type,
                                    object,
                                    responder,
                                } = req
                                {
                                    assert_eq!(moniker, expected_moniker);
                                    assert_eq!(dir_type, fsys::OpenDirType::NamespaceDir);
                                    let dir_scope = rq_scope.clone();
                                    let dir_client = rq_client.clone();
                                    rq_scope.spawn_local(async move {
                                        let mut dir_stream = object.into_stream();
                                        while let Ok(Some(dir_request)) =
                                            dir_stream.try_next().await
                                        {
                                            if let fio::DirectoryRequest::Open {
                                                path,
                                                flags,
                                                object,
                                                ..
                                            } = dir_request
                                            {
                                                assert_eq!(path, "svc");
                                                assert!(
                                                    flags.contains(
                                                        fio::Flags::PROTOCOL_DIRECTORY
                                                            | fio::PERM_READABLE
                                                    ),
                                                    "expected directory flags opening 'svc', got {flags:?}"
                                                );
                                                Self::serve_toolbox_svc_dir(
                                                    &dir_scope,
                                                    dir_client.clone(),
                                                    fdomain_client::fidl::ServerEnd::new(object),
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
                .register_service(FDRemoteControlMarker::PROTOCOL_NAME.to_owned(), move |channel| {
                    if matches!(reg_behavior, FakeOvernetBehavior::CloseRcsImmediately) {
                        drop(channel);
                        return Ok(());
                    }
                    let _ = rcs_sender.try_send(channel).unwrap();
                    Ok(())
                })
                .await
                .unwrap();
            let rcs_task = Task::local(async move {
                let scope = fuchsia_async::Scope::new_with_name("fake_overnet_rcs");
                while let Ok(channel) = rcs_receiver.recv().await {
                    let (client, fd_channel) = fdomain_local::local_client_from_channel(channel);
                    let mut stream =
                        fdomain_client::fidl::ServerEnd::<FDRemoteControlMarker>::new(fd_channel)
                            .into_stream();
                    let conn_scope = scope.to_handle();
                    let conn_behavior = behavior.clone();
                    scope.spawn_local(async move {
                        while let Ok(Some(req)) = stream.try_next().await {
                            Self::handle_transaction(&conn_scope, &conn_behavior, &client, req);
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
        assert!(conn.rcs_proxy_fdomain().await.is_ok());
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
        let err = match conn.rcs_proxy_fdomain().await {
            Ok(rcs) => rcs.echo_string("").await.unwrap_err().into(),
            Err(e) => anyhow::Error::from(e),
        };
        let err_string = conn.wrap_connection_errors(err).to_string();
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
        let rcs = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(rcs.echo_string("foobart").await.unwrap(), "foobart".to_owned());
        let rcs2 = conn.rcs_proxy_fdomain().await.unwrap();
        assert_eq!(rcs2.echo_string("foobarr").await.unwrap(), "foobarr".to_owned());
        drop(rcs);
        drop(rcs2);
        let rcs3 = conn.rcs_proxy_fdomain().await.unwrap();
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
        let client = fdomain_local::local_client_empty();
        let (rcs, mut stream) = client.create_proxy_and_stream::<FDRemoteControlMarker>();
        let server = fuchsia_async::Task::local(async move {
            let mut seen = Vec::new();
            if let Ok(Some(FDRemoteControlRequest::ConnectCapability { moniker, .. })) =
                stream.try_next().await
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
        let client = fdomain_local::local_client_empty();
        let (rcs, mut stream) = client.create_proxy_and_stream::<FDRemoteControlMarker>();
        let server = fuchsia_async::Task::local(async move {
            while let Ok(Some(req)) = stream.try_next().await {
                let FDRemoteControlRequest::ConnectCapability { moniker, responder, .. } = req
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
