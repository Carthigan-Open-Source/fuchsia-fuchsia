// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::fmt::Display;

use fidl::endpoints::ProtocolMarker as _;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_netemul as fnetemul;
use fidl_fuchsia_netemul_network as fnetemul_network;
use futures::FutureExt as _;
use net_declare::fidl_subnet;
use net_types::ip::Ipv4;
use netstack_testing_common::realms::{
    KnownServiceProvider, Netstack, ProdNetstack3, TestSandboxExt as _, constants,
};
use netstack_testing_common::{
    get_component_stopped_event_stream, wait_for_component_stopped_with_stream,
};

const IPERF_URL: &str = "#meta/iperf.cm";
const NAME_PROVIDER_URL: &str = "#meta/device-name-provider.cm";
const NAME_PROVIDER_MONIKER: &str = "device-name-provider";
const PRIMARY_INTERFACE_CONFIGURATION: &str = "fuchsia.network.PrimaryInterface";
const NAMEGEN_CONFIGURATION: &str = "fuchsia.zircon.namegen";
const NODENAME_CONFIGURATION: &str = "fuchsia.zircon.nodename";
const BOOT_ITEM_INTERFACE_FOR_NODE_NAME_CONFIGURATION: &str =
    "fuchsia.device.BootItemInterfaceForNodeName";
const BOOT_ITEM_INTERFACE_FLIP_LOW_MAC_BIT_CONFIGURATION: &str =
    "fuchsia.device.BootItemInterfaceFlipLowMacBit";
const CUSTOM_ARTIFACTS_PATH: &str = "/custom_artifacts";

fn iperf_component<'a>(
    name: &str,
    program_args: impl IntoIterator<Item = &'a str>,
    eager_startup: bool,
) -> fnetemul::ChildDef {
    fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(IPERF_URL.to_string())),
        name: Some(name.to_string()),
        program_args: Some(program_args.into_iter().map(Into::into).collect::<Vec<_>>()),
        eager: Some(eager_startup),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![
            fnetemul::Capability::LogSink(fnetemul::Empty),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(constants::netstack::COMPONENT_NAME.to_string()),
                capability: Some(fnetemul::ExposedCapability::Protocol(
                    fidl_fuchsia_posix_socket::ProviderMarker::DEBUG_NAME.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(NAME_PROVIDER_MONIKER.to_string()),
                capability: Some(fnetemul::ExposedCapability::Protocol(
                    fidl_fuchsia_device::NameProviderMarker::DEBUG_NAME.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::StorageDep(fnetemul::StorageDep {
                variant: Some(fnetemul::StorageVariant::Tmp),
                path: Some("/tmp".to_string()),
                ..Default::default()
            }),
            fnetemul::Capability::StorageDep(fnetemul::StorageDep {
                variant: Some(fnetemul::StorageVariant::CustomArtifacts),
                path: Some(CUSTOM_ARTIFACTS_PATH.to_string()),
                ..Default::default()
            }),
        ])),
        ..Default::default()
    }
}

fn device_name_provider_component() -> fnetemul::ChildDef {
    fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(NAME_PROVIDER_URL.to_string())),
        name: Some(NAME_PROVIDER_MONIKER.to_string()),
        exposes: Some(vec![fidl_fuchsia_device::NameProviderMarker::DEBUG_NAME.to_string()]),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![
            fnetemul::Capability::LogSink(fnetemul::Empty),
            fidl_fuchsia_netemul::Capability::ChildDep(fidl_fuchsia_netemul::ChildDep {
                capability: Some(fidl_fuchsia_netemul::ExposedCapability::Configuration(
                    PRIMARY_INTERFACE_CONFIGURATION.to_string(),
                )),
                ..Default::default()
            }),
            fidl_fuchsia_netemul::Capability::ChildDep(fidl_fuchsia_netemul::ChildDep {
                capability: Some(fidl_fuchsia_netemul::ExposedCapability::Configuration(
                    NAMEGEN_CONFIGURATION.to_string(),
                )),
                ..Default::default()
            }),
            fidl_fuchsia_netemul::Capability::ChildDep(fidl_fuchsia_netemul::ChildDep {
                capability: Some(fidl_fuchsia_netemul::ExposedCapability::Configuration(
                    NODENAME_CONFIGURATION.to_string(),
                )),
                ..Default::default()
            }),
            fidl_fuchsia_netemul::Capability::ChildDep(fidl_fuchsia_netemul::ChildDep {
                capability: Some(fidl_fuchsia_netemul::ExposedCapability::Configuration(
                    BOOT_ITEM_INTERFACE_FOR_NODE_NAME_CONFIGURATION.to_string(),
                )),
                ..Default::default()
            }),
            fidl_fuchsia_netemul::Capability::ChildDep(fidl_fuchsia_netemul::ChildDep {
                capability: Some(fidl_fuchsia_netemul::ExposedCapability::Configuration(
                    BOOT_ITEM_INTERFACE_FLIP_LOW_MAC_BIT_CONFIGURATION.to_string(),
                )),
                ..Default::default()
            }),
        ])),
        program_args: Some(vec!["--nodename".to_string(), "fuchsia-test-device".to_string()]),
        ..Default::default()
    }
}

async fn watch_for_exit(
    event_stream: &mut component_events::events::EventStream,
    realm: &netemul::TestRealm<'_>,
    component_moniker: &str,
) -> component_events::events::ExitStatus {
    let event =
        wait_for_component_stopped_with_stream(event_stream, &realm, component_moniker, None)
            .await
            .expect("observe stopped event");
    let component_events::events::StoppedPayload { status, .. } =
        event.result().expect("extract event payload");
    *status
}

#[derive(PartialEq)]
enum Protocol {
    Tcp,
    Udp,
}

impl std::str::FromStr for Protocol {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "tcp" => Ok(Self::Tcp),
            "udp" => Ok(Self::Udp),
            s => Err(anyhow::anyhow!("unknown protocol {s}")),
        }
    }
}

impl Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp => write!(f, "tcp"),
            Self::Udp => write!(f, "udp"),
        }
    }
}

trait TestIpExt {
    const SERVER_FLAG: &'static str;
    const LOOPBACK_ADDR: &'static str;
    const NETEMUL_SERVER_ADDR: &'static str;
    const NETEMUL_SERVER_SUBNET: fnet::Subnet;
    const NETEMUL_CLIENT_SUBNET: fnet::Subnet;
}

impl TestIpExt for net_types::ip::Ipv4 {
    const SERVER_FLAG: &'static str = "-4";
    const LOOPBACK_ADDR: &'static str = "127.0.0.1";
    const NETEMUL_SERVER_ADDR: &'static str = "192.0.2.1";
    const NETEMUL_SERVER_SUBNET: fnet::Subnet = fidl_subnet!("192.0.2.1/24");
    const NETEMUL_CLIENT_SUBNET: fnet::Subnet = fidl_subnet!("192.0.2.2/24");
}

impl TestIpExt for net_types::ip::Ipv6 {
    const SERVER_FLAG: &'static str = "-6";
    const LOOPBACK_ADDR: &'static str = "::1";
    const NETEMUL_SERVER_ADDR: &'static str = "2001:db8::1";
    const NETEMUL_SERVER_SUBNET: fnet::Subnet = fidl_subnet!("2001:db8::1/64");
    const NETEMUL_CLIENT_SUBNET: fnet::Subnet = fidl_subnet!("2001:db8::2/64");
}

#[derive(argh::FromArgs)]
/// Iperf3 hermetic benchmarks.
struct Args {
    /// transport layer protocol (UDP or TCP)
    #[argh(option)]
    protocol: Protocol,

    /// message size
    #[argh(option)]
    message_size: u16,

    /// number of flows
    #[argh(option)]
    flows: u8,

    /// optional one-way emulated link latency in milliseconds; when set, runs
    /// client and server in separate netstack realms connected over a delayed
    /// netemul network instead of loopback
    #[argh(option)]
    latency_ms: Option<u64>,
}

#[fuchsia::main]
async fn main() {
    let Args { protocol, message_size, flows, latency_ms } = argh::from_env();
    // TODO(https://fxbug.dev/359670074): Consider adding IPv6 versions of
    // these benchmarks.
    bench::<ProdNetstack3, Ipv4>(
        "bench",
        protocol,
        message_size,
        flows,
        latency_ms,
        true, /* bench */
    )
    .await;
}

/// UDP socket buffer size to request from iperf3.
///
/// The netstack charges each queued datagram its in-memory overhead in
/// addition to its payload, so with the default buffer the receiver can drop
/// small datagrams under an unthrottled sender. Use a larger buffer to leave
/// more headroom.
const UDP_WINDOW: &str = "1M";

fn client_moniker(i: u8) -> String {
    format!("iperf-client-{i}")
}

fn server_moniker(i: u8) -> String {
    format!("iperf-server-{i}")
}

fn make_iperf_components<I: TestIpExt>(
    protocol: Protocol,
    message_size: u16,
    flows: u8,
    server_addr: &str,
    bench: bool,
) -> (Vec<fnetemul::ChildDef>, Vec<fnetemul::ChildDef>) {
    let message_size = message_size.to_string();
    let mut servers = Vec::with_capacity(usize::from(flows));
    let mut clients = Vec::with_capacity(usize::from(flows));
    for i in 0..flows {
        // NB: The port numbers are arbitrarily chosen.
        let port = (9001 + u16::from(i)).to_string();
        let server_output_file = format!("{CUSTOM_ARTIFACTS_PATH}/iperf_server_{i}.json");
        let client_output_file = format!("{CUSTOM_ARTIFACTS_PATH}/iperf_client_{i}.json");

        let mut server_args = vec!["-s", I::SERVER_FLAG, "--port", &port, "--json"];
        let mut client_args: Vec<_> = [
            "-c",
            server_addr,
            "--port",
            &port,
            "--length",
            &message_size,
            "--json",
            "--bitrate",
            "0",
            "--get-server-output",
            if bench { "-t5" } else { "-n1" },
        ]
        .into_iter()
        .collect();
        if protocol == Protocol::Udp {
            // iperf3 forwards the window to the server, which applies it to its
            // receiving socket.
            client_args.extend(["-u", "--window", UDP_WINDOW]);
        }

        if bench {
            server_args.extend(&["--logfile", &server_output_file]);
            client_args.extend(&["--logfile", &client_output_file]);
        }

        servers.push(iperf_component(&server_moniker(i), server_args, /* eager */ false));
        clients.push(iperf_component(&client_moniker(i), client_args, /* eager */ false));
    }
    (servers, clients)
}

async fn run_iperf_flows(
    server_realm: &netemul::TestRealm<'_>,
    client_realm: &netemul::TestRealm<'_>,
    flows: u8,
) {
    // Subscribe to stopped events before starting the servers so any premature
    // server exit is guaranteed to be observed.
    let mut server_streams = Vec::with_capacity(usize::from(flows));
    for i in 0..flows {
        let stream = get_component_stopped_event_stream().await.expect("get event stream");
        server_realm.start_child_component(&server_moniker(i)).await.expect("start server");
        server_streams.push((i, stream));
    }

    // Start the iPerf clients until a successful run is observed while ensuring
    // no servers exit prematurely.
    let mut servers =
        futures::future::select_all(server_streams.into_iter().map(|(i, mut stream)| {
            Box::pin(
                async move { watch_for_exit(&mut stream, server_realm, &server_moniker(i)).await },
            )
        }))
        .fuse();
    let mut clients = futures::future::join_all((0..flows).map(|i| async move {
        loop {
            // Create an event stream watcher before starting the client so
            // we're sure to observe its stopped event.
            let mut stream = get_component_stopped_event_stream().await.expect("get event stream");

            client_realm.start_child_component(&client_moniker(i)).await.expect("start client");

            let status = watch_for_exit(&mut stream, client_realm, &client_moniker(i)).await;
            if status == component_events::events::ExitStatus::Clean {
                return;
            }
        }
    }))
    .fuse();

    futures::select! {
        _ = clients => {},
        (status, index, _remaining_futs) = servers => {
            panic!(
                "servers should not stop but server with index {} exited with status {:?}",
                index, status,
            );
        },
    }
}

async fn bench_loopback<N: Netstack, I: TestIpExt>(
    name: &str,
    protocol: Protocol,
    message_size: u16,
    flows: u8,
    bench: bool,
) {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (server_components, client_components) =
        make_iperf_components::<I>(protocol, message_size, flows, I::LOOPBACK_ADDR, bench);
    let realm = sandbox
        .create_netstack_realm_with::<N, _, _>(
            name,
            std::iter::once(device_name_provider_component())
                .chain(bench.then_some(KnownServiceProvider::SecureStash.into()))
                .chain(server_components)
                .chain(client_components),
        )
        .expect("create realm");

    // Ignore 'crashes' from iperf, since it reports things in its exit
    // code that can be seen as crashes in CF world and netemul.
    realm.ignore_checked_shutdown_monikers(
        (0..flows).flat_map(|i| [client_moniker(i), server_moniker(i)]),
    );

    run_iperf_flows(&realm, &realm, flows).await;
}

async fn bench_high_bdp<N: Netstack, I: TestIpExt>(
    name: &str,
    protocol: Protocol,
    message_size: u16,
    flows: u8,
    bench: bool,
    one_way_latency_ms: u64,
) {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let (server_components, client_components) =
        make_iperf_components::<I>(protocol, message_size, flows, I::NETEMUL_SERVER_ADDR, bench);
    let server_realm = sandbox
        .create_netstack_realm_with::<N, _, _>(
            format!("{name}-server"),
            std::iter::once(device_name_provider_component())
                .chain(bench.then_some(KnownServiceProvider::SecureStash.into()))
                .chain(server_components),
        )
        .expect("create server realm");
    let client_realm = sandbox
        .create_netstack_realm_with::<N, _, _>(
            format!("{name}-client"),
            std::iter::once(device_name_provider_component())
                .chain(bench.then_some(KnownServiceProvider::SecureStash.into()))
                .chain(client_components),
        )
        .expect("create client realm");

    // Ignore 'crashes' from iperf, since it reports things in its exit
    // code that can be seen as crashes in CF world and netemul.
    server_realm.ignore_checked_shutdown_monikers((0..flows).map(server_moniker));
    client_realm.ignore_checked_shutdown_monikers((0..flows).map(client_moniker));

    let network = sandbox.create_network(format!("{name}-net")).await.expect("create network");
    let server_iface = server_realm
        .join_network(&network, format!("{name}-server-ep"))
        .await
        .expect("join server network");
    let client_iface = client_realm
        .join_network(&network, format!("{name}-client-ep"))
        .await
        .expect("join client network");

    server_iface
        .add_address_and_subnet_route(I::NETEMUL_SERVER_SUBNET)
        .await
        .expect("add server address");
    client_iface
        .add_address_and_subnet_route(I::NETEMUL_CLIENT_SUBNET)
        .await
        .expect("add client address");

    // Populate static neighbor entries so ARP/NDP does not stall or
    // add variability over the high-latency link.
    server_realm
        .add_neighbor_entry(
            server_iface.id(),
            I::NETEMUL_CLIENT_SUBNET.addr,
            client_iface.mac().await,
        )
        .await
        .expect("add server neighbor entry");
    client_realm
        .add_neighbor_entry(
            client_iface.id(),
            I::NETEMUL_SERVER_SUBNET.addr,
            server_iface.mac().await,
        )
        .await
        .expect("add client neighbor entry");

    if one_way_latency_ms > 0 {
        network
            .set_config(fnetemul_network::NetworkConfig {
                latency: Some(fnetemul_network::LatencyConfig {
                    average: one_way_latency_ms,
                    std_dev: 0,
                }),
                ..Default::default()
            })
            .await
            .expect("configure network latency");
    }

    run_iperf_flows(&server_realm, &client_realm, flows).await;
}

async fn bench<N: Netstack, I: TestIpExt>(
    name: &str,
    protocol: Protocol,
    message_size: u16,
    flows: u8,
    latency_ms: Option<u64>,
    bench: bool,
) {
    match latency_ms {
        None => bench_loopback::<N, I>(name, protocol, message_size, flows, bench).await,
        Some(latency) => {
            bench_high_bdp::<N, I>(name, protocol, message_size, flows, bench, latency).await
        }
    }
}

#[cfg(test)]
mod test {
    use futures::StreamExt as _;
    use netstack_testing_common::get_component_moniker;
    use netstack_testing_common::realms::Netstack3;
    use netstack_testing_macros::netstack_test;
    use test_case::test_case;

    use super::*;

    async fn wait_for_log(stream: diagnostics_reader::Subscription, log: &str) {
        stream
            .filter_map(|data| {
                futures::future::ready(
                    data.expect("stream error")
                        .msg()
                        .map(|msg| msg.contains(log))
                        .unwrap_or(false)
                        .then_some(()),
                )
            })
            .next()
            .await
            .expect("observe expected log");
    }

    #[netstack_test]
    async fn version(name: &str) {
        let sandbox = netemul::TestSandbox::new().expect("create sandbox");

        // Create an event stream watcher before starting iPerf so we're sure to observe
        // its stopped event.
        let mut component_stopped_event_stream =
            get_component_stopped_event_stream().await.expect("get event stream");

        const IPERF_MONIKER: &str = "iperf";
        let realm = sandbox
            .create_netstack_realm_with::<Netstack3, _, _>(
                name,
                [
                    device_name_provider_component(),
                    iperf_component(IPERF_MONIKER, ["-v"], /* eager */ true),
                ],
            )
            .expect("create realm");

        let iperf_moniker =
            get_component_moniker(&realm, IPERF_MONIKER).await.expect("get iperf moniker");
        let stream = diagnostics_reader::ArchiveReader::logs()
            .select_all_for_component(iperf_moniker.as_str())
            .snapshot_then_subscribe()
            .expect("subscribe to logs");

        let watch_exit_fut = async move {
            let status =
                watch_for_exit(&mut component_stopped_event_stream, &realm, IPERF_MONIKER).await;
            assert_eq!(status, component_events::events::ExitStatus::Clean);
        };

        let watch_log_fut = async move {
            const WAIT_FOR_LOG: &str = "iperf 3.7-FUCHSIA";
            wait_for_log(stream, WAIT_FOR_LOG).await;
        };

        let ((), ()) = futures::future::join(watch_exit_fut, watch_log_fut).await;
    }

    #[netstack_test]
    #[variant(I, Ip)]
    #[test_case(Protocol::Tcp; "tcp")]
    #[test_case(Protocol::Udp; "udp")]
    async fn loopback<I: TestIpExt>(name: &str, protocol: Protocol) {
        let name = &format!("{name}-{protocol}");
        bench::<Netstack3, I>(
            name, protocol, 1400,  /* message_size */
            1,     /* flows */
            None,  /* latency_ms */
            false, /* bench */
        )
        .await;
    }

    #[netstack_test]
    #[variant(I, Ip)]
    async fn high_bdp<I: TestIpExt>(name: &str) {
        bench::<Netstack3, I>(
            name,
            Protocol::Tcp,
            1400,     /* message_size */
            1,        /* flows */
            Some(50), /* latency_ms */
            false,    /* bench */
        )
        .await;
    }
}
