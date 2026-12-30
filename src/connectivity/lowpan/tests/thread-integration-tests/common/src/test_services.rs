// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! The `test-services` mock child of every node realm: capabilities the test process serves into
//! the realm, since a netemul realm can only reach the test through a mock child.
//!
//! * `test.lowpan.rfsim.Medium`: forwarded as is to the test's `rf-medium-dispatcher`.
//! * `fuchsia.net.masquerade.Factory`, `fuchsia.net.dhcpv6.PrefixProvider`: fakes standing in for
//!   netcfg. Like netcfg, the masquerade fake installs a masquerade rule in the node's netstack
//!   while an instance is enabled.
//! * `fuchsia.device.NameProvider`: the node's host name, which mdns needs before it starts.

use crate::medium::MediumConnector;
use async_utils::event::Event;
use fidl::endpoints::{ClientEnd, DiscoverableProtocolMarker as _, Responder as _, ServerEnd};
use fidl_fuchsia_device as fdevice;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_dhcpv6 as fnet_dhcpv6;
use fidl_fuchsia_net_filter as fnet_filter;
use fidl_fuchsia_net_filter_ext as fnet_filter_ext;
use fidl_fuchsia_net_masquerade as fnet_masquerade;
use fidl_fuchsia_net_matchers_ext as fnet_matchers_ext;
use fidl_test_lowpan_rfsim as rfsim;
use fuchsia_async as fasync;
use fuchsia_component::server::{ServiceFs, ServiceFsDir};
use futures::{FutureExt as _, StreamExt as _, future};
use log::{error, warn};
use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::num::NonZeroU64;
use std::rc::Rc;

/// Name of the mock child in every node realm.
pub(crate) const COMPONENT_NAME: &str = "test-services";

/// Name used for the filter controller, namespace and routine holding a masquerade rule.
const MASQUERADE_FILTER_NAME: &str = "masquerade";

/// The protocols `test-services` serves.
pub(crate) const PROTOCOLS: &[&str] = &[
    rfsim::MediumMarker::PROTOCOL_NAME,
    fnet_masquerade::FactoryMarker::PROTOCOL_NAME,
    fnet_dhcpv6::PrefixProviderMarker::PROTOCOL_NAME,
    fdevice::NameProviderMarker::PROTOCOL_NAME,
];

enum IncomingService {
    Medium(ServerEnd<rfsim::MediumMarker>),
    Masquerade(fnet_masquerade::FactoryRequestStream),
    PrefixProvider(fnet_dhcpv6::PrefixProviderRequestStream),
    NameProvider(fdevice::NameProviderRequestStream),
}

/// One active `fuchsia.net.masquerade.Control` instance held on a node's fake masquerade service.
#[derive(Clone, Debug, PartialEq)]
pub struct MasqueradeInstance {
    /// Configuration passed to `fuchsia.net.masquerade/Factory.Create`.
    pub config: fnet_masquerade::ControlConfig,
    /// Current state set via `fuchsia.net.masquerade/Control.SetEnabled` (`false` until enabled).
    pub enabled: bool,
}

/// The shortest IPv4 source subnet prefix netcfg masquerades: it rejects broader subnets.
const MIN_V4_MASQUERADE_PREFIX_LEN: u8 = 8;

/// A `fuchsia.net.masquerade/ControlConfig` with an IPv4 source subnet, validated as netcfg
/// validates it. Like netcfg, the fake rejects a config equal to an active instance's, so it keys
/// the instances by it (the FIDL type is not `Eq`/`Hash`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ConfigKey {
    src_subnet: fnet_matchers_ext::Subnet,
    output_interface: NonZeroU64,
}

impl TryFrom<fnet_masquerade::ControlConfig> for ConfigKey {
    type Error = fnet_masquerade::Error;

    fn try_from(
        fnet_masquerade::ControlConfig {
            src_subnet,
            output_interface,
        }: fnet_masquerade::ControlConfig,
    ) -> Result<Self, Self::Error> {
        // `lowpan-ot-driver`, the fake's only client, only masquerades its IPv4 NAT64 pool.
        let fnet::IpAddress::Ipv4(_) = src_subnet.addr else {
            panic!("unexpected request to masquerade IPv6 subnet {src_subnet:?}");
        };
        if src_subnet.prefix_len < MIN_V4_MASQUERADE_PREFIX_LEN {
            return Err(fnet_masquerade::Error::Unsupported);
        }
        let src_subnet = fnet_matchers_ext::Subnet::try_from(src_subnet)
            .map_err(|_| fnet_masquerade::Error::InvalidArguments)?;
        let output_interface =
            NonZeroU64::new(output_interface).ok_or(fnet_masquerade::Error::InvalidArguments)?;
        Ok(Self { src_subnet, output_interface })
    }
}

struct MasqueradeState {
    instances: HashMap<ConfigKey, MasqueradeInstance>,
    /// Signaled and replaced whenever `instances` changes.
    changed: Event,
}

impl Default for MasqueradeState {
    fn default() -> Self {
        Self { instances: HashMap::new(), changed: Event::new() }
    }
}

impl MasqueradeState {
    fn notify(&mut self) {
        let _: bool = std::mem::replace(&mut self.changed, Event::new()).signal();
    }

    fn snapshot(&self) -> Vec<MasqueradeInstance> {
        self.instances.values().cloned().collect()
    }
}

type SharedMasqueradeState = Rc<RefCell<MasqueradeState>>;

/// The capabilities the test serves into one node's realm. Tests reach it through
/// [`crate::Node::test_services`] to observe what the node asked of the fake services.
pub struct TestServices {
    masquerade: SharedMasqueradeState,
    // Owns the ServiceFs loop and all child control tasks; dropping cancels them.
    _scope: fasync::Scope,
}

impl TestServices {
    /// Starts serving on the local executor. Returns the server and the directory to hand to
    /// netemul as the mock child's outgoing directory.
    ///
    /// `filter_control` is the node's netstack's `fuchsia.net.filter.Control`, through which the
    /// masquerade fake installs its rules. Netstack is only reached out to once the masquerade
    /// service is requested.
    pub(crate) fn serve(
        host_name: String,
        medium: MediumConnector,
        filter_control: fnet_filter::ControlProxy,
    ) -> Result<(Self, ClientEnd<fio::DirectoryMarker>), anyhow::Error> {
        let (dir, server_end) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
        let mut fs = ServiceFs::new_local();
        let _: &mut ServiceFsDir<'_, _> = fs
            .dir("svc")
            .add_service_connector(IncomingService::Medium)
            .add_fidl_service(IncomingService::Masquerade)
            .add_fidl_service(IncomingService::PrefixProvider)
            .add_fidl_service(IncomingService::NameProvider);
        let _: &mut ServiceFs<_> = fs.serve_connection(server_end)?;
        let masquerade = SharedMasqueradeState::default();
        let masquerade_for_task = Rc::clone(&masquerade);
        let scope = fasync::Scope::new_with_name(format!("test-services-{host_name}"));
        let scope_handle = scope.to_handle();
        let _: fasync::JoinHandle<()> =
            scope.spawn_local(fs.for_each_concurrent(None, move |service| {
                match service {
                    // Without the medium the RCP cannot start, and the test would only time out.
                    IncomingService::Medium(server_end) => {
                        medium
                            .connect_medium(server_end)
                            .expect("forwarding test.lowpan.rfsim.Medium");
                        future::ready(()).boxed_local()
                    }
                    IncomingService::Masquerade(stream) => serve_masquerade(
                        stream,
                        Rc::clone(&masquerade_for_task),
                        filter_control.clone(),
                        host_name.clone(),
                        scope_handle.clone(),
                    )
                    .boxed_local(),
                    IncomingService::PrefixProvider(stream) => {
                        serve_prefix_provider(stream, scope_handle.clone()).boxed_local()
                    }
                    IncomingService::NameProvider(stream) => {
                        serve_name_provider(stream, host_name.clone()).boxed_local()
                    }
                }
            }));
        Ok((Self { masquerade, _scope: scope }, dir))
    }

    /// Waits until the active masquerade instances satisfy `matches`, and returns the matching
    /// snapshot (in no particular order).
    pub async fn wait_for_masquerade_instances(
        &self,
        mut matches: impl FnMut(&[MasqueradeInstance]) -> bool,
    ) -> Vec<MasqueradeInstance> {
        loop {
            let wait = {
                let state = self.masquerade.borrow();
                let snapshot = state.snapshot();
                if matches(&snapshot) {
                    return snapshot;
                }
                state.changed.wait()
            };
            wait.await;
        }
    }
}

/// Logs a failed reply or event: a closed peer is expected at teardown, anything else is a bug.
/// The log record carries the caller's location.
#[track_caller]
fn log_send_error(what: &str, e: fidl::Error) {
    if e.is_closed() {
        warn!("Failed to send {what}: {e:?}");
    } else {
        error!("Failed to send {what}: {e:?}");
    }
}

async fn serve_masquerade(
    mut stream: fnet_masquerade::FactoryRequestStream,
    masquerade: SharedMasqueradeState,
    filter_control: fnet_filter::ControlProxy,
    host_name: String,
    scope: fasync::ScopeHandle,
) {
    while let Some(request) = stream.next().await {
        match request {
            Ok(fnet_masquerade::FactoryRequest::Create { config, control, responder }) => {
                let response = match ConfigKey::try_from(config.clone()) {
                    Err(e) => Err(e),
                    Ok(key) => {
                        let mut state = masquerade.borrow_mut();
                        match state.instances.entry(key) {
                            // Matches netcfg: duplicate active ControlConfig is rejected and
                            // `control` is dropped closed.
                            Entry::Occupied(_) => Err(fnet_masquerade::Error::AlreadyExists),
                            Entry::Vacant(entry) => {
                                let _: &mut MasqueradeInstance =
                                    entry.insert(MasqueradeInstance { config, enabled: false });
                                state.notify();
                                let _: fasync::JoinHandle<()> =
                                    scope.spawn_local(serve_masquerade_control(
                                        control.into_stream(),
                                        key,
                                        Rc::clone(&masquerade),
                                        filter_control.clone(),
                                        host_name.clone(),
                                    ));
                                Ok(())
                            }
                        }
                    }
                };
                if let Err(e) = responder.send(response) {
                    log_send_error("masquerade.Factory.Create reply", e);
                }
            }
            Err(e) => {
                error!("masquerade.Factory request error: {e:?}");
                break;
            }
        }
    }
}

/// Serves one `fuchsia.net.masquerade.Control` instance until either end closes or the client calls
/// `Close`, updating its entry in `masquerade` and removing it on teardown (matching `netcfg`). The
/// instance's masquerade rule is installed while it is enabled.
async fn serve_masquerade_control(
    mut stream: fnet_masquerade::ControlRequestStream,
    key: ConfigKey,
    masquerade: SharedMasqueradeState,
    filter_control: fnet_filter::ControlProxy,
    host_name: String,
) {
    // Held while the instance is enabled, so it also tells whether the instance is enabled.
    let mut rule: Option<fnet_filter_ext::Controller> = None;
    let close_responder = loop {
        let Some(request) = stream.next().await else {
            break None;
        };
        match request {
            Ok(fnet_masquerade::ControlRequest::SetEnabled { enabled, responder }) => {
                let was_enabled = rule.is_some();
                // Like netcfg, do nothing when the state doesn't change.
                if enabled != was_enabled {
                    rule = match rule.take() {
                        None => {
                            Some(install_masquerade_rule(&filter_control, key, &host_name).await)
                        }
                        Some(controller) => {
                            remove_masquerade_rule(controller, key, &host_name).await;
                            None
                        }
                    };
                    let mut state = masquerade.borrow_mut();
                    state
                        .instances
                        .get_mut(&key)
                        .expect("masquerade instance registered while Control is served")
                        .enabled = enabled;
                    state.notify();
                }
                if let Err(e) = responder.send(Ok(was_enabled)) {
                    log_send_error("masquerade.Control.SetEnabled reply", e);
                }
            }
            Ok(fnet_masquerade::ControlRequest::Close { responder }) => {
                // Matching `netcfg`, the rule and the instance are gone before the reply below,
                // so the client can immediately create the instance again.
                if let Some(controller) = rule.take() {
                    remove_masquerade_rule(controller, key, &host_name).await;
                }
                break Some(responder);
            }
            Err(e) => {
                error!("masquerade.Control request error: {e:?}");
                break None;
            }
        }
    };
    // Without `Close`, nobody waits for the rule's removal: dropping its controller closes the
    // controller's channel, on which netstack removes the rule.
    drop(rule);
    {
        let mut state = masquerade.borrow_mut();
        let _: MasqueradeInstance = state
            .instances
            .remove(&key)
            .expect("masquerade instance registered while Control is served");
        state.notify();
    }
    if let Some(responder) = close_responder {
        if let Err(e) = responder.send() {
            log_send_error("masquerade.Control.Close reply", e);
        }
    }
}

/// Installs, through `control`, a rule masquerading what `key`'s source subnet sends out of its
/// output interface, like netcfg does. Returns the controller holding the rule.
async fn install_masquerade_rule(
    control: &fnet_filter::ControlProxy,
    key: ConfigKey,
    host_name: &str,
) -> fnet_filter_ext::Controller {
    let ConfigKey { src_subnet, output_interface } = key;
    // Netstack scopes namespaces to their controller and makes controller IDs unique, so
    // instances can share these names.
    let mut controller = fnet_filter_ext::Controller::new(
        control,
        &fnet_filter_ext::ControllerId(MASQUERADE_FILTER_NAME.to_string()),
    )
    .await
    .unwrap_or_else(|e| {
        panic!("creating the filter controller for {key:?} on {host_name:?}: {e:?}")
    });
    let namespace = fnet_filter_ext::NamespaceId(MASQUERADE_FILTER_NAME.to_string());
    let routine = fnet_filter_ext::RoutineId {
        namespace: namespace.clone(),
        name: MASQUERADE_FILTER_NAME.to_string(),
    };
    let changes = [
        fnet_filter_ext::Resource::Namespace(fnet_filter_ext::Namespace {
            id: namespace,
            domain: fnet_filter_ext::Domain::AllIp,
        }),
        fnet_filter_ext::Resource::Routine(fnet_filter_ext::Routine {
            id: routine.clone(),
            routine_type: fnet_filter_ext::RoutineType::Nat(Some(
                fnet_filter_ext::InstalledNatRoutine {
                    hook: fnet_filter_ext::NatHook::Egress,
                    priority: fnet_filter::DEFAULT_ROUTINE_PRIORITY,
                },
            )),
        }),
        fnet_filter_ext::Resource::Rule(fnet_filter_ext::Rule {
            id: fnet_filter_ext::RuleId { routine, index: 0 },
            matchers: fnet_filter_ext::Matchers {
                out_interface: Some(fnet_matchers_ext::Interface::Id(output_interface)),
                src_addr: Some(fnet_matchers_ext::Address {
                    matcher: fnet_matchers_ext::AddressMatcherType::Subnet(src_subnet),
                    invert: false,
                }),
                ..Default::default()
            },
            action: fnet_filter_ext::Action::Masquerade { src_port: None },
        }),
    ]
    .map(fnet_filter_ext::Change::Create);
    controller.push_changes(changes.into()).await.unwrap_or_else(|e| {
        panic!("pushing the masquerade rule for {key:?} on {host_name:?}: {e:?}")
    });
    controller.commit().await.unwrap_or_else(|e| {
        panic!("committing the masquerade rule for {key:?} on {host_name:?}: {e:?}")
    });
    controller
}

/// Removes the masquerade rule `controller` holds for `key`, and commits the removal.
async fn remove_masquerade_rule(
    mut controller: fnet_filter_ext::Controller,
    key: ConfigKey,
    host_name: &str,
) {
    let change = fnet_filter_ext::Change::Remove(fnet_filter_ext::ResourceId::Namespace(
        fnet_filter_ext::NamespaceId(MASQUERADE_FILTER_NAME.to_string()),
    ));
    controller.push_changes(vec![change]).await.unwrap_or_else(|e| {
        panic!("pushing the masquerade rule removal for {key:?} on {host_name:?}: {e:?}")
    });
    controller.commit().await.unwrap_or_else(|e| {
        panic!("committing the masquerade rule removal for {key:?} on {host_name:?}: {e:?}")
    });
}

async fn serve_prefix_provider(
    mut stream: fnet_dhcpv6::PrefixProviderRequestStream,
    scope: fasync::ScopeHandle,
) {
    while let Some(request) = stream.next().await {
        match request {
            Ok(fnet_dhcpv6::PrefixProviderRequest::AcquirePrefix { config: _, prefix, .. }) => {
                let _: fasync::JoinHandle<()> =
                    scope.spawn_local(serve_prefix_control(prefix.into_stream()));
            }
            Err(e) => {
                error!("dhcpv6.PrefixProvider request error: {e:?}");
                break;
            }
        }
    }
}

/// Never assigns a prefix, but keeps the control open: `PrefixControl.WatchPrefix` guarantees its
/// first reply is `Assigned`, and `lowpan-ot-driver` treats the end of the prefix stream while a
/// watch is pending as a failure and files a crash report.
async fn serve_prefix_control(mut stream: fnet_dhcpv6::PrefixControlRequestStream) {
    // Held unanswered: dropping a responder would close the channel.
    let mut pending_watch: Option<fnet_dhcpv6::PrefixControlWatchPrefixResponder> = None;
    while let Some(request) = stream.next().await {
        match request {
            Ok(fnet_dhcpv6::PrefixControlRequest::WatchPrefix { responder }) => {
                if pending_watch.is_some() {
                    error!(
                        "dhcpv6.PrefixControl.WatchPrefix called while a call is already pending"
                    );
                    if let Err(e) = responder
                        .control_handle()
                        .send_on_exit(fnet_dhcpv6::PrefixControlExitReason::DoubleWatch)
                    {
                        log_send_error("dhcpv6.PrefixControl.OnExit(DoubleWatch)", e);
                    }
                    break;
                }
                pending_watch = Some(responder);
            }
            Ok(fnet_dhcpv6::PrefixControlRequest::Stop { control_handle }) => {
                if let Err(e) =
                    control_handle.send_on_exit(fnet_dhcpv6::PrefixControlExitReason::Stopped)
                {
                    log_send_error("dhcpv6.PrefixControl.OnExit(Stopped)", e);
                }
                break;
            }
            Err(e) => {
                error!("dhcpv6.PrefixControl request error: {e:?}");
                break;
            }
        }
    }
}

/// Serves only `fuchsia.device.NameProvider` into a realm (e.g. a Wi-Fi node running `mdns`).
pub(crate) struct NameProviderService {
    _scope: fasync::Scope,
}

impl NameProviderService {
    pub(crate) fn serve(
        host_name: String,
    ) -> Result<(Self, ClientEnd<fio::DirectoryMarker>), anyhow::Error> {
        let (dir, server_end) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
        let mut fs = ServiceFs::new();
        let _: &mut ServiceFsDir<'_, _> =
            fs.dir("svc").add_fidl_service(|stream: fdevice::NameProviderRequestStream| stream);
        let _: &mut ServiceFs<_> = fs.serve_connection(server_end)?;
        let scope = fasync::Scope::new_with_name(format!("name-provider-{host_name}"));
        let _: fasync::JoinHandle<()> = scope.spawn(fs.for_each_concurrent(None, move |stream| {
            serve_name_provider(stream, host_name.clone())
        }));
        Ok((Self { _scope: scope }, dir))
    }
}

async fn serve_name_provider(mut stream: fdevice::NameProviderRequestStream, host_name: String) {
    while let Some(request) = stream.next().await {
        match request {
            Ok(fdevice::NameProviderRequest::GetDeviceName { responder }) => {
                if let Err(e) = responder.send(Ok(&host_name)) {
                    log_send_error("NameProvider.GetDeviceName reply", e);
                }
            }
            Err(e) => {
                error!("NameProvider request error: {e:?}");
                break;
            }
        }
    }
}
