// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![cfg(test)]

//! Netstack power framework integration tests.

use std::marker::PhantomData;
use std::num::NonZeroU16;
use std::pin::pin;
use std::time::Duration;

use assert_matches::assert_matches;
use fidl::endpoints::{DiscoverableProtocolMarker as _, ServiceMarker as _};
use fidl_fuchsia_hardware_network as fhardware_network;
use fidl_fuchsia_hardware_power_suspend as fhsuspend;
use fidl_fuchsia_net as fnet;
use fidl_fuchsia_net_interfaces as fnet_interfaces;
use fidl_fuchsia_net_interfaces_admin as fnet_interfaces_admin;
use fidl_fuchsia_net_interfaces_ext as finterfaces_ext;
use fidl_fuchsia_net_power as fnet_power;
use fidl_fuchsia_net_resources as fnet_resources;
use fidl_fuchsia_net_tun as fnet_tun;
use fidl_fuchsia_netemul as fnetemul;
use fidl_fuchsia_posix_socket as fposix_socket;
use fidl_fuchsia_posix_socket_packet as fposix_socket_packet;
use fidl_fuchsia_posix_socket_raw as fposix_socket_raw;
use fidl_fuchsia_power_broker as fpower_broker;
use fidl_fuchsia_power_system as fpower_system;
use fidl_fuchsia_time_alarms as falarms;
use fidl_test_sagcontrol as fsagcontrol;
use fidl_test_suspendcontrol as ftest_suspendcontrol;
use fuchsia_async::{self as fasync, TimeoutExt as _};
use fuchsia_component::server::{ServiceFs, ServiceFsDir, ServiceObj};
use futures::channel::mpsc;
use futures::future::OptionFuture;
use futures::stream::FusedStream;
use futures::{AsyncReadExt as _, AsyncWriteExt as _, FutureExt as _, Stream, StreamExt as _};
use log::info;
use net_declare::{fidl_subnet, net_ip_v4, std_socket_addr_v6};
use net_types::Witness as _;
use net_types::ethernet::Mac;
use net_types::ip::{Ip, IpAddress as _, IpVersion, Ipv4, Ipv4Addr, Ipv6, Ipv6Addr};
use netemul::{RealmTcpStream as _, RealmUdpSocket as _};
use netstack_testing_common::ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT;
use netstack_testing_common::constants::{eth as eth_consts, ipv6 as ipv6_consts};
use netstack_testing_common::realms::{
    KnownServiceProvider, Netstack3, NetstackVersion, TestRealmExt as _, TestSandboxExt as _,
};
use netstack_testing_macros::netstack_test;
use packet::{
    InnerPacketBuilder as _, NestableSerializer as _, NoOpSerializationContext,
    ParsablePacket as _, Serializer as _,
};
use packet_formats::ethernet::EthernetFrameLengthCheck;
use packet_formats::icmp::ndp::options::{NdpOptionBuilder, PrefixInformation};
use packet_formats::icmp::ndp::{NeighborSolicitation, RouterAdvertisement, RouterSolicitation};
use packet_formats::ip::{IpPacket, IpProto};
use packet_formats::ipv4::{Ipv4Packet, Ipv4PacketBuilder};
use packet_formats::testutil::parse_icmp_packet_in_ip_packet_in_ethernet_frame;
use packet_formats::udp::{UdpPacket, UdpPacketBuilder, UdpParseArgs};
use sockaddr::IntoSockAddr as _;
use test_case::test_case;
use zx::Peered as _;

// TODO(https://fxbug.dev/372010366): Revisit this test as we consider better integrating
// fake-suspend with fake SAG.
async fn set_up_default_suspender(device: &ftest_suspendcontrol::DeviceProxy) {
    device
        .set_suspend_states(&ftest_suspendcontrol::DeviceSetSuspendStatesRequest {
            suspend_states: Some(vec![fhsuspend::SuspendState {
                resume_latency: Some(0),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .await
        .expect("fake-suspend set_suspend_states")
        .expect("fake-suspend set_suspend_states")
}

async fn create_power_realm<'a>(
    sandbox: &'a netemul::TestSandbox,
    name: &'a str,
    netstack_suspend_enabled: bool,
) -> netemul::TestRealm<'a> {
    create_power_realm_inner(sandbox, name, netstack_suspend_enabled, [], []).await
}

async fn create_power_realm_with_wake_alarms<'a>(
    sandbox: &'a netemul::TestSandbox,
    name: &'a str,
    netstack_suspend_enabled: bool,
) -> (netemul::TestRealm<'a>, ServiceFs<ServiceObj<'a, falarms::WakeAlarmsRequestStream>>) {
    const WAKE_ALARMS_NAME: &str = "mock-wake-alarms";

    let (mock_dir, server_end) = fidl::endpoints::create_endpoints();
    let mut fs = ServiceFs::new();
    let _: &mut ServiceFsDir<'_, _> = fs.dir("svc").add_fidl_service_at(
        falarms::WakeAlarmsMarker::PROTOCOL_NAME,
        |rs: falarms::WakeAlarmsRequestStream| rs,
    );
    let _: &mut ServiceFs<_> = fs.serve_connection(server_end).expect("serve connection");

    let wake_alarms_child = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Mock(mock_dir)),
        name: Some(WAKE_ALARMS_NAME.to_string()),
        ..Default::default()
    };
    let wake_alarms_dep = fnetemul::Capability::ChildDep(fnetemul::ChildDep {
        name: Some(WAKE_ALARMS_NAME.to_string()),
        capability: Some(fnetemul::ExposedCapability::Protocol(
            falarms::WakeAlarmsMarker::PROTOCOL_NAME.to_string(),
        )),
        ..Default::default()
    });

    let realm = create_power_realm_inner(
        sandbox,
        name,
        netstack_suspend_enabled,
        [wake_alarms_child],
        [wake_alarms_dep],
    )
    .await;
    (realm, fs)
}

async fn create_power_realm_inner<'a>(
    sandbox: &'a netemul::TestSandbox,
    name: &'a str,
    netstack_suspend_enabled: bool,
    extra_children: impl IntoIterator<Item = fnetemul::ChildDef>,
    extra_netstack_uses: impl IntoIterator<Item = fnetemul::Capability>,
) -> netemul::TestRealm<'a> {
    const SUSPENDER_URL: &str = "#meta/fake-suspend.cm";
    const SUSPENDER_NAME: &str = "fake-suspend";

    const SAG_URL: &str = "#meta/fake-system-activity-governor.cm";
    const SAG_NAME: &str = "system-activity-governor";

    const PB_URL: &str = "#meta/power-broker.cm";
    const PB_NAME: &str = "power-broker";

    const CONFIG_USE_SUSPENDER_URL: &str = "config-use-suspender#meta/config-use-suspender.cm";
    const CONFIG_USE_SUSPENDER_NAME: &str = "config-use-suspender";
    const CONFIG_USE_SUSPENDER_CONFIG: &str = "fuchsia.power.UseSuspender";

    const SHUTDOWN_SHIM_URL: &str = "#meta/fake-shutdown-shim.cm";
    const SHUTDOWN_SHIM_NAME: &str = "fake-shutdown-shim";

    const CONFIG_NO_SUSPENDING_TOKEN_CONFIG: &str = "fuchsia.power.WaitForSuspendingToken";
    const CONFIG_SUSPEND_RESUME_STUCK_WARNING_TIMEOUT_CONFIG: &str =
        "fuchsia.power.SuspendResumeStuckWarningTimeout";
    const CONFIG_REBOOT_ON_SUSPEND_STUCK_CONFIG: &str =
        "fuchsia.power.RebootOnStalledSuspendBlocker";
    const CONFIG_LONG_WAKE_LEASE_TIMEOUT_CONFIG: &str = "fuchsia.power.LongWakeLeaseTimeout";

    fn suspender_dep() -> fnetemul::Capability {
        fnetemul::Capability::ChildDep(fnetemul::ChildDep {
            name: Some(SUSPENDER_NAME.to_string()),
            capability: Some(fnetemul::ExposedCapability::Service(
                fhsuspend::SuspendServiceMarker::SERVICE_NAME.to_string(),
            )),
            ..Default::default()
        })
    }

    fn power_broker_dep() -> fnetemul::Capability {
        fnetemul::Capability::ChildDep(fnetemul::ChildDep {
            name: Some(PB_NAME.to_string()),
            capability: Some(fnetemul::ExposedCapability::Protocol(
                fpower_broker::TopologyMarker::PROTOCOL_NAME.to_string(),
            )),
            ..Default::default()
        })
    }

    fn shutdown_shim_dep() -> fnetemul::Capability {
        fnetemul::Capability::ChildDep(fnetemul::ChildDep {
            name: Some(SHUTDOWN_SHIM_NAME.to_string()),
            capability: Some(fnetemul::ExposedCapability::Protocol(
                "fuchsia.hardware.power.statecontrol.ShutdownWatcherRegister".to_string(),
            )),
            ..Default::default()
        })
    }

    let mut netstack_def: fnetemul::ChildDef =
        KnownServiceProvider::Netstack(NetstackVersion::Netstack3).into();
    // Add the dependencies on SAG and PB on top of what netemul is aware of.
    let fnetemul::ChildUses::Capabilities(netstack_uses) =
        netstack_def.uses.get_or_insert_with(|| fnetemul::ChildUses::Capabilities(vec![]));
    netstack_uses.push(power_broker_dep());
    netstack_uses.push(fnetemul::Capability::ChildDep(fnetemul::ChildDep {
        name: Some(SAG_NAME.to_string()),
        capability: Some(fnetemul::ExposedCapability::Protocol(
            fpower_system::ActivityGovernorMarker::PROTOCOL_NAME.to_string(),
        )),
        ..Default::default()
    }));
    netstack_uses.extend(extra_netstack_uses);
    netstack_testing_common::realms::set_netstack3_suspend_enabled(
        &mut netstack_def,
        netstack_suspend_enabled,
    );

    let sag_def = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(SAG_URL.to_string())),
        name: Some(SAG_NAME.to_string()),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![
            fnetemul::Capability::LogSink(fnetemul::Empty {}),
            power_broker_dep(),
            shutdown_shim_dep(),
            suspender_dep(),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(CONFIG_USE_SUSPENDER_NAME.to_string()),
                capability: Some(fnetemul::ExposedCapability::Configuration(
                    CONFIG_USE_SUSPENDER_CONFIG.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(CONFIG_USE_SUSPENDER_NAME.to_string()),
                capability: Some(fnetemul::ExposedCapability::Configuration(
                    CONFIG_SUSPEND_RESUME_STUCK_WARNING_TIMEOUT_CONFIG.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(CONFIG_USE_SUSPENDER_NAME.to_string()),
                capability: Some(fnetemul::ExposedCapability::Configuration(
                    CONFIG_REBOOT_ON_SUSPEND_STUCK_CONFIG.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: Some(CONFIG_USE_SUSPENDER_NAME.to_string()),
                capability: Some(fnetemul::ExposedCapability::Configuration(
                    CONFIG_LONG_WAKE_LEASE_TIMEOUT_CONFIG.to_string(),
                )),
                ..Default::default()
            }),
            fnetemul::Capability::ChildDep(fnetemul::ChildDep {
                name: None,
                capability: Some(fnetemul::ExposedCapability::Configuration(
                    CONFIG_NO_SUSPENDING_TOKEN_CONFIG.to_string(),
                )),
                ..Default::default()
            }),
        ])),
        exposes: Some(vec![
            fpower_system::ActivityGovernorMarker::PROTOCOL_NAME.to_string(),
            fsagcontrol::StateMarker::PROTOCOL_NAME.to_string(),
        ]),
        ..Default::default()
    };

    let suspender_def = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(SUSPENDER_URL.to_string())),
        name: Some(SUSPENDER_NAME.to_string()),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![fnetemul::Capability::LogSink(
            fnetemul::Empty {},
        )])),
        exposes: Some(vec![ftest_suspendcontrol::DeviceMarker::PROTOCOL_NAME.to_string()]),
        ..Default::default()
    };

    let pb_def = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(PB_URL.to_string())),
        name: Some(PB_NAME.to_string()),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![fnetemul::Capability::LogSink(
            fnetemul::Empty {},
        )])),
        exposes: Some(vec![fpower_broker::TopologyMarker::PROTOCOL_NAME.to_string()]),
        ..Default::default()
    };

    let sag_config_suspender_def = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(CONFIG_USE_SUSPENDER_URL.to_string())),
        name: Some(CONFIG_USE_SUSPENDER_NAME.to_string()),
        ..Default::default()
    };

    let shutdown_shim_def = fnetemul::ChildDef {
        source: Some(fnetemul::ChildSource::Component(SHUTDOWN_SHIM_URL.to_string())),
        name: Some(SHUTDOWN_SHIM_NAME.to_string()),
        uses: Some(fnetemul::ChildUses::Capabilities(vec![fnetemul::Capability::LogSink(
            fnetemul::Empty {},
        )])),
        exposes: Some(vec![
            "fuchsia.hardware.power.statecontrol.ShutdownWatcherRegister".to_string(),
        ]),
        ..Default::default()
    };

    let realm = sandbox
        .create_realm(
            name,
            [
                netstack_def,
                sag_def,
                suspender_def,
                pb_def,
                sag_config_suspender_def,
                shutdown_shim_def,
            ]
            .into_iter()
            .chain(extra_children),
        )
        .expect("failed to create realm");

    // Start SAG and put it in a good state for all tests before we go starting
    // netstack.
    let sagctl =
        realm.connect_to_protocol::<fsagcontrol::StateMarker>().expect("connect to SAG ctl");
    let mut sag_state = pin!(execution_state_level_stream(&sagctl));
    sagctl
        .set(&fsagcontrol::SystemActivityGovernorState {
            application_activity_level: Some(fpower_system::ApplicationActivityLevel::Active),
            ..Default::default()
        })
        .await
        .expect("SAG set")
        .expect("SAG set");
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    // Kick SAG out of boot mode.
    sagctl.set_boot_complete().await.expect("SetBootComplete");

    realm
}

struct TunInterface {
    tun_device: fnet_tun::DeviceProxy,
    interface_control: finterfaces_ext::admin::Control,
    _tun_port: fnet_tun::PortProxy,
    _device_control: fnet_interfaces_admin::DeviceControlProxy,
}

async fn set_up_tun_interface(realm: &netemul::TestRealm<'_>) -> TunInterface {
    let (tun_device, device) =
        netstack_testing_common::devices::create_tun_device_with(fnet_tun::DeviceConfig {
            blocking: Some(true),
            ..Default::default()
        });
    let (tun_port, port) = netstack_testing_common::devices::create_ip_tun_port(
        &tun_device,
        netstack_testing_common::devices::TUN_DEFAULT_PORT_ID,
    )
    .await;
    tun_port.set_online(true).await.expect("set online");
    let device_control = netstack_testing_common::devices::install_device(realm, device);
    let interface_control = finterfaces_ext::admin::Control::new(
        netstack_testing_common::devices::add_pure_ip_interface(&port, &device_control, "tun")
            .await,
    );
    let if_id = interface_control.get_id().await.expect("get id");
    assert_matches!(interface_control.enable().await, Ok(Ok(true)));

    let interfaces_state =
        realm.connect_to_protocol::<fnet_interfaces::StateMarker>().expect("connect to protocol");
    netstack_testing_common::interfaces::wait_for_online(&interfaces_state, if_id, true)
        .await
        .expect("wait online");

    TunInterface {
        tun_device,
        interface_control,
        _tun_port: tun_port,
        _device_control: device_control,
    }
}

fn extract_udp_payload<I: packet_formats::ip::IpExt>(ip_frame: &[u8]) -> Option<&[u8]> {
    let mut buffer = ip_frame;
    let ip = I::Packet::parse(&mut buffer, ()).expect("failed to parse IP packet");
    if ip.proto() != IpProto::Udp.into() {
        return None;
    }
    let udp = UdpPacket::parse(&mut buffer, UdpParseArgs::new(ip.src_ip(), ip.dst_ip()))
        .expect("failed to parse UDP");
    Some(udp.into_body())
}

fn udp_frame_stream(
    tun_device: &fnet_tun::DeviceProxy,
) -> impl Stream<Item = Vec<u8>> + FusedStream + '_ {
    futures::stream::unfold((), move |()| async move {
        loop {
            let fnet_tun::Frame { data, frame_type, .. } =
                tun_device.read_frame().await.expect("FIDL error").expect("read frame error");
            let data = data.unwrap();
            let udp_frame = match frame_type.unwrap() {
                fhardware_network::FrameType::Ipv4 => extract_udp_payload::<Ipv4>(&data),
                fhardware_network::FrameType::Ipv6 => extract_udp_payload::<Ipv6>(&data),
                _ => None,
            };
            if let Some(udp_frame) = udp_frame {
                break Some((udp_frame.to_vec(), ()));
            }
        }
    })
    .fuse()
}

fn execution_state_level_stream(
    sagctl: &fsagcontrol::StateProxy,
) -> impl Stream<Item = fpower_system::ExecutionStateLevel> + FusedStream + '_ {
    futures::stream::unfold(None, move |prev| async move {
        loop {
            let execution_level = sagctl
                .watch()
                .await
                .expect("sagctl watch")
                .execution_state_level
                .expect("missing execution state level");
            if prev.as_ref().map(|l| l != &execution_level).unwrap_or(true) {
                break Some((execution_level, Some(execution_level)));
            }
        }
    })
    .fuse()
}

#[netstack_test]
#[test_case(true; "suspend enabled")]
#[test_case(false; "suspend disabled")]
async fn tx_suspension(name: &str, netstack_suspend_enabled: bool) {
    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let realm = create_power_realm(&sandbox, name, netstack_suspend_enabled).await;

    let suspend_device = realm
        .connect_to_protocol::<ftest_suspendcontrol::DeviceMarker>()
        .expect("Couldn't connect to suspend device");
    set_up_default_suspender(&suspend_device).await;

    let sagctl =
        realm.connect_to_protocol::<fsagcontrol::StateMarker>().expect("connect to SAG ctl");
    let mut sag_state = pin!(execution_state_level_stream(&sagctl));
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let (tun_device, device) =
        netstack_testing_common::devices::create_tun_device_with(fnet_tun::DeviceConfig {
            blocking: Some(true),
            ..Default::default()
        });
    let (tun_port, port) = netstack_testing_common::devices::create_ip_tun_port(
        &tun_device,
        netstack_testing_common::devices::TUN_DEFAULT_PORT_ID,
    )
    .await;
    tun_port.set_online(true).await.expect("set online");

    let mut udp_frame_stream = pin!(udp_frame_stream(&tun_device));

    let device_control = netstack_testing_common::devices::install_device(&realm, device);
    let interface_control = finterfaces_ext::admin::Control::new(
        netstack_testing_common::devices::add_pure_ip_interface(&port, &device_control, name).await,
    );
    let if_id = interface_control.get_id().await.expect("get id");
    assert_matches!(interface_control.enable().await, Ok(Ok(true)));

    let src = fidl_subnet!("fe80::1/64");
    let mut dst = std_socket_addr_v6!("[fe80::2]:1010");
    dst.set_scope_id(if_id.try_into().unwrap());

    // Add a local IP address so we can send some traffic.
    let _asp = netstack_testing_common::interfaces::add_address_wait_assigned(
        &interface_control,
        src,
        Default::default(),
    )
    .await
    .expect("add addr");
    let sock = realm
        .datagram_socket(fposix_socket::Domain::Ipv6, fposix_socket::DatagramSocketProtocol::Udp)
        .await
        .expect("create socket");

    let payload = &[1, 2, 3][..];
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());
    // Wait for the frame to show up in tun.
    assert_eq!(udp_frame_stream.next().await.unwrap(), payload);

    // Send another frame and make sure it's ready to be read by tun.
    let payload = &[4, 5, 6][..];
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());
    let tun_signals = tun_device.get_signals().await.expect("get tun signals");
    let _: zx::Signals = fasync::OnSignals::new(
        &tun_signals,
        zx::Signals::from_bits(fnet_tun::Signals::READABLE.bits()).unwrap(),
    )
    .await
    .expect("waiting readable");

    // Allow the system to go through suspension now.
    sagctl
        .set(&fsagcontrol::SystemActivityGovernorState {
            execution_state_level: Some(fpower_system::ExecutionStateLevel::Inactive),
            application_activity_level: Some(fpower_system::ApplicationActivityLevel::Inactive),
            ..Default::default()
        })
        .await
        .expect("SAG set")
        .expect("SAG set");

    if netstack_suspend_enabled {
        // When suspension is enabled, netstack is holding the system up.

        // TODO(https://fxbug.dev/367774549): We could do better than a timeout
        // here, we're just trying to guarantee that netstack is holding the system
        // from suspension. Ideally we'd observe the required and current power
        // levels of the tx power element instead.
        assert_eq!(
            sag_state
                .next()
                .on_timeout(
                    fasync::MonotonicInstant::after(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT),
                    || None
                )
                .await,
            None
        );
    } else {
        // When netstack suspension is disabled the system goes immediately to
        // inactive.
        assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Inactive));
    }

    // Now just drain the tun interface until we see the system going inactive
    // (in the suspend enabled case).
    assert_eq!(udp_frame_stream.next().await.unwrap(), payload);

    if netstack_suspend_enabled {
        // Keep polling UDP state stream until we observe inactive in case there
        // were other netstack-originated frames here, but there should be no UDP
        // traffic.
        let system_state = futures::select! {
            s = sag_state.next() => s,
            v = udp_frame_stream.next() => panic!("unexpected extra UDP frame {v:?}"),
        };
        assert_eq!(system_state, Some(fpower_system::ExecutionStateLevel::Inactive));
        assert_eq!(suspend_device.await_suspend().await.unwrap().unwrap().state_index, Some(0));
    }

    // Send more data over the socket.
    let payload = &[7, 8, 9][..];
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());

    if netstack_suspend_enabled {
        // While the system is inactive we should not observe netstack
        // attempting to send anything over the device.
        assert_eq!(
            udp_frame_stream
                .next()
                .on_timeout(
                    fasync::MonotonicInstant::after(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT),
                    || None
                )
                .await,
            None,
        );

        // But it does come out when the system wakes back up from suspension.
        suspend_device
            .resume(&ftest_suspendcontrol::DeviceResumeRequest::Result(
                ftest_suspendcontrol::SuspendResult { ..Default::default() },
            ))
            .await
            .expect("fake-suspend resume")
            .expect("fake-suspend resume");
        sagctl
            .set(&fsagcontrol::SystemActivityGovernorState {
                execution_state_level: Some(fpower_system::ExecutionStateLevel::Active),
                application_activity_level: Some(fpower_system::ApplicationActivityLevel::Active),
                ..Default::default()
            })
            .await
            .expect("SAG set")
            .expect("SAG set");

        assert_eq!(udp_frame_stream.next().await.unwrap(), payload);
    } else {
        // In the no suspension case, the payload should be available even if
        // SAG is still in the inactive state, because netstack is not observing
        // suspension.
        assert_eq!(udp_frame_stream.next().await.unwrap(), payload);
    }
}

const OFF: fpower_broker::PowerLevel = fpower_broker::BinaryPowerLevel::Off.into_primitive();
const ON: fpower_broker::PowerLevel = fpower_broker::BinaryPowerLevel::On.into_primitive();

struct TestPowerElement {
    _control: fpower_broker::ElementControlProxy,
    runner: fpower_broker::ElementRunnerRequestStream,
}

impl TestPowerElement {
    async fn add(
        realm: &netemul::TestRealm<'_>,
        name: &str,
    ) -> (Self, fpower_broker::DependencyToken) {
        let topology = realm
            .connect_to_protocol::<fpower_broker::TopologyMarker>()
            .expect("connect to Power Broker Topology");
        let (control, control_server) =
            fidl::endpoints::create_proxy::<fpower_broker::ElementControlMarker>();
        let (runner_client, runner) =
            fidl::endpoints::create_request_stream::<fpower_broker::ElementRunnerMarker>();
        topology
            .add_element(fpower_broker::ElementSchema {
                element_name: Some(name.to_string()),
                initial_current_level: Some(OFF),
                valid_levels: Some(vec![OFF, ON]),
                element_control: Some(control_server),
                element_runner: Some(runner_client),
                ..Default::default()
            })
            .await
            .expect("add_element FIDL")
            .expect("add_element");
        let dependency_token = fpower_broker::DependencyToken::create();
        let dup = dependency_token
            .duplicate_handle(zx::Rights::SAME_RIGHTS)
            .expect("duplicate dependency token");
        control
            .register_dependency_token(dup)
            .await
            .expect("register_dependency_token FIDL")
            .expect("register_dependency_token");
        let mut element = Self { _control: control, runner };
        element.wait_for_level(OFF).await.send().expect("ack initial SetLevel(OFF)");
        (element, dependency_token)
    }

    /// Asserts that the next `ElementRunner` request is `SetLevel(expected)`
    /// and returns its responder unreplied: Power Broker only completes the
    /// transition, and thus satisfies leases requiring `expected`, once the
    /// caller replies.
    async fn wait_for_level(
        &mut self,
        expected: fpower_broker::PowerLevel,
    ) -> fpower_broker::ElementRunnerSetLevelResponder {
        match self
            .runner
            .next()
            .await
            .expect("ElementRunner stream ended")
            .expect("ElementRunner FIDL")
        {
            fpower_broker::ElementRunnerRequest::SetLevel { level, responder } => {
                assert_eq!(level, expected);
                responder
            }
            req @ fpower_broker::ElementRunnerRequest::_UnknownMethod { .. } => {
                panic!("unexpected ElementRunner request: {req:?}");
            }
        }
    }
}

#[netstack_test]
async fn driver_power_element(name: &str) {
    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let realm = create_power_realm(&sandbox, name, true).await;

    let suspend_device = &realm
        .connect_to_protocol::<ftest_suspendcontrol::DeviceMarker>()
        .expect("Couldn't connect to suspend device");
    set_up_default_suspender(suspend_device).await;
    let resume_suspender = || async move {
        suspend_device
            .resume(&ftest_suspendcontrol::DeviceResumeRequest::Result(
                ftest_suspendcontrol::SuspendResult { ..Default::default() },
            ))
            .await
            .expect("fake-suspend resume")
            .expect("fake-suspend resume");
    };

    let sagctl =
        &realm.connect_to_protocol::<fsagcontrol::StateMarker>().expect("connect to SAG ctl");
    let set_sag = |active: bool| async move {
        let (execution_state_level, application_activity_level) = if active {
            (
                fpower_system::ExecutionStateLevel::Active,
                fpower_system::ApplicationActivityLevel::Active,
            )
        } else {
            (
                fpower_system::ExecutionStateLevel::Inactive,
                fpower_system::ApplicationActivityLevel::Inactive,
            )
        };
        sagctl
            .set(&fsagcontrol::SystemActivityGovernorState {
                execution_state_level: Some(execution_state_level),
                application_activity_level: Some(application_activity_level),
                ..Default::default()
            })
            .await
            .expect("SAG set")
            .expect("SAG set");
    };
    let mut sag_state = pin!(execution_state_level_stream(sagctl));
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let (mut element, dep_token) = TestPowerElement::add(&realm, "tun-port").await;

    let (tun_device, device) =
        netstack_testing_common::devices::create_tun_device_with(fnet_tun::DeviceConfig {
            blocking: Some(true),
            ..Default::default()
        });
    let (tun_port, port) = netstack_testing_common::devices::create_tun_port_with(
        &tun_device,
        netstack_testing_common::devices::TUN_DEFAULT_PORT_ID,
        [fhardware_network::FrameType::Ipv4, fhardware_network::FrameType::Ipv6],
        [fhardware_network::FrameType::Ipv4, fhardware_network::FrameType::Ipv6],
        None,
        Some(dep_token),
    )
    .await;
    tun_port.set_online(true).await.expect("set online");

    let mut udp_frame_stream = pin!(udp_frame_stream(&tun_device));

    let device_control = netstack_testing_common::devices::install_device(&realm, device);
    let interface_control = finterfaces_ext::admin::Control::new(
        netstack_testing_common::devices::add_pure_ip_interface(&port, &device_control, "tun")
            .await,
    );
    let if_id = interface_control.get_id().await.expect("get id");
    // Disable Router Solicitations so periodic RS timers cannot race with the
    // pre-suspend READABLE barrier below.
    let _: fnet_interfaces_admin::Configuration = interface_control
        .set_configuration(&fnet_interfaces_admin::Configuration {
            ipv6: Some(fnet_interfaces_admin::Ipv6Configuration {
                ndp: Some(fnet_interfaces_admin::NdpConfiguration {
                    router_solicitations: Some(
                        fnet_interfaces_admin::RouterSolicitationConfiguration {
                            max: Some(0),
                            ..Default::default()
                        },
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("set_configuration FIDL")
        .expect("set_configuration");
    assert_matches!(interface_control.enable().await, Ok(Ok(true)));

    let src = fidl_subnet!("fe80::1/64");
    let mut dst = std_socket_addr_v6!("[fe80::2]:1010");
    dst.set_scope_id(if_id.try_into().unwrap());

    let _asp = netstack_testing_common::interfaces::add_address_wait_assigned(
        &interface_control,
        src,
        Default::default(),
    )
    .await
    .expect("add addr");
    let sock = realm
        .datagram_socket(fposix_socket::Domain::Ipv6, fposix_socket::DatagramSocketProtocol::Udp)
        .await
        .expect("create socket");

    let payload = &[1, 2, 3][..];
    let on_responder = element.wait_for_level(ON).await;
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());
    assert_eq!(
        udp_frame_stream.next().on_timeout(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT, || None).await,
        None,
    );
    on_responder.send().expect("ack SetLevel(ON)");
    assert_eq!(udp_frame_stream.next().await.unwrap(), payload);

    // Drain any lingering messages before we get started.
    let tun_signals = tun_device.get_signals().await.expect("get tun signals");
    let readable = zx::Signals::from_bits(fnet_tun::Signals::READABLE.bits()).unwrap();
    while tun_signals.wait_one(readable, zx::MonotonicInstant::INFINITE_PAST).is_ok() {
        // tun raises READABLE after releasing its TX lock, so READABLE can be
        // stale with no frame queued; fail instead of blocking forever.
        let _: fnet_tun::Frame = tun_device
            .read_frame()
            .on_timeout(netstack_testing_common::ASYNC_EVENT_POSITIVE_CHECK_TIMEOUT, || {
                panic!("tun READABLE with no frame to drain")
            })
            .await
            .expect("FIDL error")
            .expect("read frame error");
        // tun replies to ReadFrame before clearing READABLE; round-trip to its
        // dispatcher so the next probe observes the cleared signal.
        let _: zx::EventPair = tun_device.get_signals().await.expect("get tun signals");
    }
    let payload = &[4, 5, 6][..];
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());
    let _: zx::Signals =
        fasync::OnSignals::new(&tun_signals, readable).await.expect("waiting readable");

    set_sag(false).await;

    futures::select! {
        _ = element.wait_for_level(OFF).fuse() => {
            panic!("driver lease dropped before TX drained")
        }
        s = sag_state.next() => panic!("system suspended before TX drained: {s:?}"),
        () = fasync::Timer::new(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT).fuse() => {}
    }

    assert_eq!(udp_frame_stream.next().await.unwrap(), payload);

    let off_responder = futures::select! {
        r = element.wait_for_level(OFF).fuse() => r,
        v = udp_frame_stream.next() => panic!("unexpected extra UDP frame {v:?}"),
    };
    off_responder.send().expect("ack SetLevel(OFF)");

    let system_state = futures::select! {
        s = sag_state.next() => s,
        v = udp_frame_stream.next() => panic!("unexpected extra UDP frame {v:?}"),
    };
    assert_eq!(system_state, Some(fpower_system::ExecutionStateLevel::Inactive));
    assert_eq!(suspend_device.await_suspend().await.unwrap().unwrap().state_index, Some(0));

    let payload = &[7, 8, 9][..];
    assert_eq!(sock.send_to(payload, &dst.into()).expect("sendto"), payload.len());

    resume_suspender().await;
    set_sag(true).await;
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let on_responder = element.wait_for_level(ON).await;
    assert_eq!(
        udp_frame_stream.next().on_timeout(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT, || None).await,
        None,
    );

    // Interrupt resume with a new suspension before the driver lease is
    // satisfied: netstack must cancel the pending lease and release its
    // suspension guard without deadlocking on `on_responder`.
    set_sag(false).await;
    let system_state = futures::select! {
        s = sag_state.next() => s,
        v = udp_frame_stream.next() => panic!("unexpected extra UDP frame {v:?}"),
    };
    assert_eq!(system_state, Some(fpower_system::ExecutionStateLevel::Inactive));
    assert_eq!(suspend_device.await_suspend().await.unwrap().unwrap().state_index, Some(0));

    on_responder.send().expect("ack SetLevel(ON)");
    let off_responder = futures::select! {
        r = element.wait_for_level(OFF).fuse() => r,
        v = udp_frame_stream.next() => panic!("unexpected extra UDP frame {v:?}"),
    };
    off_responder.send().expect("ack SetLevel(OFF)");

    resume_suspender().await;
    set_sag(true).await;
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    element.wait_for_level(ON).await.send().expect("ack SetLevel(ON)");
    assert_eq!(udp_frame_stream.next().await.unwrap(), payload);

    interface_control
        .remove()
        .await
        .expect("send remove interface request")
        .expect("remove interface");
    element.wait_for_level(OFF).await.send().expect("ack SetLevel(OFF)");
    assert_matches!(
        interface_control.wait_termination().await,
        finterfaces_ext::admin::TerminalError::Terminal(
            fnet_interfaces_admin::InterfaceRemovedReason::User
        )
    );
    assert_matches!(element.runner.next().now_or_never(), None);
}

/// A port whose power dependency token lacks `ZX_RIGHT_DUPLICATE` violates
/// `Port.GetPowerDependencyToken`'s contract, but `Installer.InstallDevice`
/// accepts any `Device`, so netstack must reject the port.
#[netstack_test]
async fn driver_power_element_non_duplicable_token(name: &str) {
    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let realm = create_power_realm(&sandbox, name, true).await;

    let (tun_device, tun_netdevice) = netstack_testing_common::devices::create_tun_device();
    let (_tun_port, port) = netstack_testing_common::devices::create_ip_tun_port(
        &tun_device,
        netstack_testing_common::devices::TUN_DEFAULT_PORT_ID,
    )
    .await;

    // tun refuses tokens lacking ZX_RIGHT_DUPLICATE, so interpose on the
    // device to hand netstack such a token.
    let tun_netdevice = &tun_netdevice.into_proxy();
    let port = &port;
    let (device, device_requests) =
        fidl::endpoints::create_request_stream::<fhardware_network::DeviceMarker>();
    let serve_device = device_requests.for_each_concurrent(None, |request| async move {
        match request.expect("Device request") {
            fhardware_network::DeviceRequest::GetInfo { responder } => {
                let info = tun_netdevice.get_info().await.expect("get device info");
                responder.send(&info).expect("send device info");
            }
            fhardware_network::DeviceRequest::OpenSession {
                session_name,
                session_info,
                responder,
            } => {
                let result = tun_netdevice
                    .open_session(&session_name, session_info)
                    .await
                    .expect("open session");
                responder.send(result).expect("send session");
            }
            fhardware_network::DeviceRequest::GetPort {
                id: _,
                port: server_end,
                control_handle: _,
            } => {
                server_end
                    .into_stream()
                    .for_each(|request| async move {
                        match request.expect("Port request") {
                            fhardware_network::PortRequest::GetInfo { responder } => {
                                let info = port.get_info().await.expect("get port info");
                                responder.send(&info).expect("send port info");
                            }
                            fhardware_network::PortRequest::GetIdentity { responder } => {
                                let identity = port.get_identity().await.expect("get identity");
                                responder.send(identity).expect("send identity");
                            }
                            fhardware_network::PortRequest::GetPowerDependencyToken {
                                responder,
                            } => {
                                let token = zx::Event::create()
                                    .replace_handle(zx::Rights::TRANSFER | zx::Rights::WAIT)
                                    .expect("replace handle");
                                responder.send(Some(token)).expect("send token");
                            }
                            request => panic!("unexpected Port request: {request:?}"),
                        }
                    })
                    .await
            }
            request => panic!("unexpected Device request: {request:?}"),
        }
    });

    let device_control = netstack_testing_common::devices::install_device(&realm, device);
    let interface_control = finterfaces_ext::admin::Control::new(
        netstack_testing_common::devices::add_pure_ip_interface(port, &device_control, "tun").await,
    );
    let reason = futures::select! {
        reason = interface_control.wait_termination().fuse() => reason,
        () = serve_device.fuse() => panic!("netstack closed the device"),
    };
    assert_matches!(
        reason,
        finterfaces_ext::admin::TerminalError::Terminal(
            fnet_interfaces_admin::InterfaceRemovedReason::BadPort
        )
    );
}

#[netstack_test]
#[test_case(true; "suspend enabled")]
#[test_case(false; "suspend disabled")]
async fn rx_lease_drops(name: &str, netstack_suspend_enabled: bool) {
    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let realm = create_power_realm(&sandbox, name, netstack_suspend_enabled).await;
    let TunInterface {
        tun_device,
        interface_control: _interface_control,
        _tun_port,
        _device_control,
    } = set_up_tun_interface(&realm).await;

    for packet_number in 1..=4 {
        let (lease, send_lease) = zx::Channel::create();
        let frame = fnet_tun::Frame {
            frame_type: Some(fhardware_network::FrameType::Ipv4),
            // NB: We don't need to send a proper packet, we just need it to
            // make it to netstack.
            data: Some(vec![0x01, 0x02, 0x03, 0x04]),
            port: Some(netstack_testing_common::devices::TUN_DEFAULT_PORT_ID),
            ..Default::default()
        };
        let delegated_lease = fhardware_network::DelegatedRxLease {
            handle: Some(fhardware_network::DelegatedRxLeaseHandle::Channel(send_lease)),
            hold_until_frame: Some(packet_number),
            ..Default::default()
        };

        // Make the test more interesting by changing the order of things
        // reaching tun.
        if packet_number % 2 == 0 {
            tun_device.delegate_rx_lease(delegated_lease).expect("delegate lease");
            tun_device.write_frame(&frame).await.expect("write frame").expect("write frame error");
        } else {
            tun_device.write_frame(&frame).await.expect("write frame").expect("write frame error");
            tun_device.delegate_rx_lease(delegated_lease).expect("delegate lease");
        };
        // Lease should always be dropped because netdevice drops leases even
        // when netstack is not subscribed to it.
        assert_eq!(
            lease
                .wait_one(zx::Signals::CHANNEL_PEER_CLOSED, zx::MonotonicInstant::INFINITE)
                .expect("wait closed"),
            zx::Signals::CHANNEL_PEER_CLOSED
        );

        // Check that netstack was the one dropping the lease via inspect. It's
        // sad to depend on the inspect interface here, but we're guaranteeing
        // this is not racy because we're waiting for the lease to be closed
        // above before checking.
        let expect_inspect_value = if netstack_suspend_enabled { packet_number } else { 0 };
        let property = netstack_testing_common::get_inspect_property(
            &realm,
            "netstack",
            "root/Counters/Bindings/Power:DroppedRxLeases",
        )
        .await
        .expect("getting inspect property");
        assert_eq!(property.uint(), Some(expect_inspect_value));
    }
}

trait WakeupSocket {
    const PAYLOAD: &'static str = "hello, world!";

    /// Sets up a pair of connected sockets in the provided realm, with the server
    /// belonging to the provided wake group, such that receiving a message from the
    /// client should notify the wake group.
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self;

    /// Sends a message from the client to the server.
    async fn client_write(&mut self, realm: &netemul::TestRealm<'_>);

    /// Reads a message from the client.
    async fn server_read(&mut self);
}

struct TcpSocketPair {
    client: fasync::net::TcpStream,
    server: fasync::net::TcpStream,
}

impl WakeupSocket for TcpSocketPair {
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self {
        let socket = realm
            .stream_socket_with_options(
                fposix_socket::Domain::Ipv4,
                fposix_socket::StreamSocketProtocol::Tcp,
                fposix_socket::SocketCreationOptions {
                    group: Some(wake_group),
                    ..Default::default()
                },
            )
            .await
            .expect("create stream socket");
        let server_addr =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8080);
        socket.bind(&server_addr.into()).expect("bind server socket");
        socket.listen(1).expect("listen on server socket");
        let listener =
            fasync::net::TcpListener::from_std(socket.into()).expect("socket2 into async listener");

        let (client, server) = futures::future::join(
            async {
                fasync::net::TcpStream::connect_in_realm(&realm, server_addr)
                    .await
                    .expect("connect to server")
            },
            async {
                let (_, stream, from) =
                    listener.accept().await.expect("accept incoming connection");
                assert_eq!(from.ip(), std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
                stream
            },
        )
        .await;

        Self { client, server }
    }

    async fn client_write(&mut self, _realm: &netemul::TestRealm<'_>) {
        let write_count =
            self.client.write(Self::PAYLOAD.as_bytes()).await.expect("send payload to server");
        assert_eq!(write_count, Self::PAYLOAD.as_bytes().len());
    }

    async fn server_read(&mut self) {
        let mut buf = [0u8; Self::PAYLOAD.as_bytes().len()];
        let read_count = self.server.read(&mut buf).await.expect("read payload from client");
        assert_eq!(read_count, Self::PAYLOAD.as_bytes().len());
        assert_eq!(&buf[..read_count], Self::PAYLOAD.as_bytes());
    }
}

struct TcpListener {
    accept_stream: fasync::net::AcceptStream,
    server_addr: std::net::SocketAddr,
    clients: Vec<fasync::net::TcpStream>,
}

impl WakeupSocket for TcpListener {
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self {
        let socket = realm
            .stream_socket_with_options(
                fposix_socket::Domain::Ipv4,
                fposix_socket::StreamSocketProtocol::Tcp,
                fposix_socket::SocketCreationOptions {
                    group: Some(wake_group),
                    ..Default::default()
                },
            )
            .await
            .expect("create stream socket");
        let server_addr =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8080);
        socket.bind(&server_addr.into()).expect("bind server socket");
        socket.listen(128).expect("listen on server socket");
        let listener =
            fasync::net::TcpListener::from_std(socket.into()).expect("socket2 into async listener");

        Self { accept_stream: listener.accept_stream(), server_addr, clients: Vec::new() }
    }

    async fn client_write(&mut self, realm: &netemul::TestRealm<'_>) {
        let client = fasync::net::TcpStream::connect_in_realm(realm, self.server_addr)
            .await
            .expect("connect to server");
        self.clients.push(client);
    }

    async fn server_read(&mut self) {
        assert!(!self.clients.is_empty());
        for _client in self.clients.drain(..) {
            let (_stream, from) = self
                .accept_stream
                .next()
                .await
                .expect("listener stream ended")
                .expect("accept incoming connection");
            assert_eq!(from.ip(), std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        }
    }
}

struct UdpSocketPair {
    client: fasync::net::UdpSocket,
    client_addr: std::net::SocketAddr,
    server: fasync::net::UdpSocket,
    server_addr: std::net::SocketAddr,
}

impl WakeupSocket for UdpSocketPair {
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self {
        let server = realm
            .datagram_socket_with_options(
                fposix_socket::Domain::Ipv4,
                fposix_socket::DatagramSocketProtocol::Udp,
                fposix_socket::SocketCreationOptions {
                    group: Some(wake_group),
                    ..Default::default()
                },
            )
            .await
            .expect("create datagram socket");
        let server_addr =
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8080);
        server.bind(&server_addr.into()).expect("bind server socket");
        let server =
            fasync::net::UdpSocket::from_socket(server.into()).expect("socket2 into async socket");

        let client = fasync::net::UdpSocket::bind_in_realm(
            &realm,
            std::net::SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0),
        )
        .await
        .expect("bind client socket");
        let client_addr = client.local_addr().expect("get client addr");

        Self { client, client_addr, server, server_addr }
    }

    async fn client_write(&mut self, _realm: &netemul::TestRealm<'_>) {
        let write_count = self
            .client
            .send_to(Self::PAYLOAD.as_bytes(), self.server_addr)
            .await
            .expect("send payload to server");
        assert_eq!(write_count, Self::PAYLOAD.as_bytes().len());
    }

    async fn server_read(&mut self) {
        let mut buf = [0u8; Self::PAYLOAD.as_bytes().len()];
        let (read_count, from) =
            self.server.recv_from(&mut buf).await.expect("read payload from client");
        assert_eq!(from, self.client_addr);
        assert_eq!(read_count, Self::PAYLOAD.as_bytes().len());
        assert_eq!(&buf[..read_count], Self::PAYLOAD.as_bytes());
    }
}

struct RawSocket<I> {
    socket: fasync::net::DatagramSocket,
    addr: std::net::SocketAddr,
    _marker: PhantomData<I>,
}

impl<I: Ip> WakeupSocket for RawSocket<I> {
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self {
        let domain = match I::VERSION {
            IpVersion::V4 => fposix_socket::Domain::Ipv4,
            IpVersion::V6 => fposix_socket::Domain::Ipv6,
        };
        let socket = realm
            .raw_socket_with_options(
                domain,
                fposix_socket_raw::ProtocolAssociation::Associated(IpProto::Udp.into()),
                fposix_socket::SocketCreationOptions {
                    group: Some(wake_group),
                    ..Default::default()
                },
            )
            .await
            .expect("create raw socket");
        let socket = fasync::net::DatagramSocket::new_from_socket(socket).expect("wrap raw socket");
        let addr = std::net::SocketAddr::new(I::LOOPBACK_ADDRESS.to_ip_addr().into(), 0);

        Self { socket, addr, _marker: PhantomData }
    }

    async fn client_write(&mut self, _realm: &netemul::TestRealm<'_>) {
        let write_count = self
            .socket
            .send_to(Self::PAYLOAD.as_bytes(), self.addr.into())
            .await
            .expect("send payload to server");
        assert_eq!(write_count, Self::PAYLOAD.as_bytes().len());
    }

    async fn server_read(&mut self) {
        let mut buf = [0u8; 128];
        let (read_count, from) =
            self.socket.recv_from(&mut buf).await.expect("read payload from client");
        assert_eq!(from.as_socket(), Some(self.addr));
        let mut received = &buf[..read_count];
        match I::VERSION {
            IpVersion::V4 => {
                let pkt = Ipv4Packet::parse(&mut received, ()).expect("parse ipv4 packet");
                assert_eq!(pkt.body(), Self::PAYLOAD.as_bytes());
            }
            IpVersion::V6 => {
                // Raw sockets omit the IPv6 header.
                assert_eq!(received, Self::PAYLOAD.as_bytes());
            }
        }
    }
}

struct PacketSocket {
    socket: fasync::net::DatagramSocket,
    addr: socket2::SockAddr,
}

impl WakeupSocket for PacketSocket {
    async fn setup(
        realm: &netemul::TestRealm<'_>,
        wake_group: fnet_resources::WakeGroupToken,
    ) -> Self {
        let loopback_id = realm
            .loopback_properties()
            .await
            .expect("get loopback properties")
            .expect("loopback should exist")
            .id;

        let addr = libc::sockaddr_ll::from(sockaddr::EthernetSockaddr {
            interface_id: Some(loopback_id),
            addr: net_types::ethernet::Mac::UNSPECIFIED,
            protocol: packet_formats::ethernet::EtherType::Ipv4,
        })
        .into_sockaddr();

        let socket = realm
            .packet_socket_with_options(
                fposix_socket_packet::Kind::Network,
                fposix_socket::SocketCreationOptions {
                    group: Some(wake_group),
                    ..Default::default()
                },
            )
            .await
            .expect("create packet socket");
        socket.bind(&addr).expect("bind packet socket");
        let socket =
            fasync::net::DatagramSocket::new_from_socket(socket).expect("wrap packet socket");

        Self { socket, addr }
    }

    async fn client_write(&mut self, _realm: &netemul::TestRealm<'_>) {
        let write_count = self
            .socket
            .send_to(Self::PAYLOAD.as_bytes(), self.addr.clone())
            .await
            .expect("send payload to server");
        assert_eq!(write_count, Self::PAYLOAD.as_bytes().len());
    }

    async fn server_read(&mut self) {
        let mut buf = [0u8; Self::PAYLOAD.as_bytes().len()];
        let (read_count, _from) =
            self.socket.recv_from(&mut buf).await.expect("read payload from client");
        assert_eq!(read_count, Self::PAYLOAD.as_bytes().len());
        assert_eq!(&buf[..read_count], Self::PAYLOAD.as_bytes());
    }
}

const GROUP_WAKEUP_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::GROUP_WAKEUP_SIGNAL).unwrap();
const GROUP_IDLE_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::GROUP_IDLE_SIGNAL).unwrap();
const WAITER_AWAKE_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::WAITER_AWAKE_SIGNAL).unwrap();
const WAITER_ASLEEP_SIGNAL: zx::Signals =
    zx::Signals::from_bits(fnet_power::WAITER_ASLEEP_SIGNAL).unwrap();

#[netstack_test]
#[test_case(PhantomData::<TcpListener>; "tcp_listener")]
#[test_case(PhantomData::<TcpSocketPair>; "tcp")]
#[test_case(PhantomData::<UdpSocketPair>; "udp")]
#[test_case(PhantomData::<RawSocket<Ipv4>>; "raw_ipv4")]
#[test_case(PhantomData::<RawSocket<Ipv6>>; "raw_ipv6")]
#[test_case(PhantomData::<PacketSocket>; "packet")]
async fn wake_group_sockets<S: WakeupSocket>(name: &str, _socket_type: PhantomData<S>) {
    let sandbox = netemul::TestSandbox::new().expect("create sandbox");
    let realm = sandbox.create_netstack_realm::<Netstack3, _>(name).expect("create realm");

    let provider = realm
        .connect_to_protocol::<fnet_power::WakeGroupProviderMarker>()
        .expect("connect to protocol");
    let (wake_watcher, wake_watcher_other) = zx::EventPair::create();
    wake_watcher_other
        .signal_peer(zx::Signals::NONE, WAITER_AWAKE_SIGNAL)
        .expect("signal initial awake state");
    let fnet_power::CreateWakeGroupResponse { token, .. } = provider
        .create_wake_group(&fnet_power::WakeGroupOptions::default(), wake_watcher)
        .await
        .expect("create wake group");
    let fnet_resources::WakeGroupToken { token } =
        token.expect("netstack must provide wake group token");

    // Newly created wake groups start in the idle state.
    let initial_signals = token
        .wait_one(GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL, zx::MonotonicInstant::INFINITE_PAST)
        .expect("wake group token should start idle");
    assert_eq!(initial_signals & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_IDLE_SIGNAL);

    // Create a client and server socket, and add the server socket to a wake group.
    let mut setup = S::setup(
        &realm,
        fnet_resources::WakeGroupToken {
            token: token
                .duplicate_handle(zx::Rights::TRANSFER | zx::Rights::DUPLICATE | zx::Rights::WAIT)
                .expect("duplicate wake group handle"),
        },
    )
    .await;

    // Subscribe to be woken up when data arrives.
    let mut fut = pin!(fasync::OnSignals::new(&token, GROUP_WAKEUP_SIGNAL).fuse());
    assert_matches!((&mut fut).now_or_never(), None);

    // If we send some data while the peer is awake, we will not be
    // notified.
    setup.client_write(&realm).await;
    assert_matches!((&mut fut).now_or_never(), None);
    setup.server_read().await;

    // If the peer signals that it is asleep, incoming data should notify the wake group.
    wake_watcher_other
        .signal_peer(WAITER_AWAKE_SIGNAL, WAITER_ASLEEP_SIGNAL)
        .expect("signal suspend");

    // There's no explicit synchronization with the netstack. The netstack has
    // to have observed our asleep signal for it to signal us, so we retry a few
    // times to give it a chance to catch up.
    let mut saw_wakeup = false;
    for _ in 0..60 {
        setup.client_write(&realm).await;

        futures::select! {
            signals = fut => {
                let signals = signals.expect("wait for data");
                assert_eq!(
                    signals & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL),
                    GROUP_WAKEUP_SIGNAL
                );
                saw_wakeup = true;
                break;
            }
            _ = fasync::Timer::new(Duration::from_secs(1)).fuse() => {
                info!("Timed out waiting for wake signal after 1 second");
            }
        }
    }

    if !saw_wakeup {
        panic!("Never saw wakeup signal from netstack");
    }

    wake_watcher_other
        .signal_peer(WAITER_ASLEEP_SIGNAL, WAITER_AWAKE_SIGNAL)
        .expect("signal resume");
    let idle_signals = fasync::OnSignals::new(&token, GROUP_IDLE_SIGNAL)
        .await
        .expect("wait for idle signal after resume");
    assert_eq!(idle_signals & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_IDLE_SIGNAL);
    setup.server_read().await;

    // Closing the wake watcher will unregister the wake group, but the socket
    // can still be used after the wake group it was attached to has become
    // defunct.
    drop(wake_watcher_other);
    setup.client_write(&realm).await;
    setup.server_read().await;
}

#[netstack_test]
async fn delegated_rx_lease_held_in_wake_group(name: &str) {
    const SRC_IP: Ipv4Addr = net_ip_v4!("192.168.0.2");
    const DST_IP: Ipv4Addr = net_ip_v4!("192.168.0.1");
    const PORT: NonZeroU16 = NonZeroU16::new(8080).unwrap();

    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let realm = create_power_realm(&sandbox, name, true).await;

    let sagctl =
        realm.connect_to_protocol::<fsagcontrol::StateMarker>().expect("connect to SAG ctl");
    let mut sag_state = pin!(execution_state_level_stream(&sagctl));
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let TunInterface { tun_device, interface_control, _tun_port, _device_control } =
        set_up_tun_interface(&realm).await;
    // The netstack only lets the system suspend once the TX queue is drained,
    // so we keep the TUN's queue empty.
    let _drain_tx_task = fasync::Task::local({
        let tun_device = tun_device.clone();
        async move {
            loop {
                let _: fnet_tun::Frame =
                    tun_device.read_frame().await.expect("FIDL error").expect("read frame error");
            }
        }
    });

    let _address_state_provider = netstack_testing_common::interfaces::add_address_wait_assigned(
        &interface_control,
        fidl_subnet!("192.168.0.1/24"),
        Default::default(),
    )
    .await
    .expect("add addr");

    let (wake_watcher, netstack_wake_watcher) = zx::EventPair::create();
    wake_watcher.signal_peer(zx::Signals::NONE, WAITER_AWAKE_SIGNAL).expect("signal awake");
    let fnet_power::CreateWakeGroupResponse { token, .. } = realm
        .connect_to_protocol::<fnet_power::WakeGroupProviderMarker>()
        .expect("connect to protocol")
        .create_wake_group(&fnet_power::WakeGroupOptions::default(), netstack_wake_watcher)
        .await
        .expect("create wake group");
    let wake_group = token.expect("netstack must provide wake group token");
    let wake_group_token =
        wake_group.token.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate token");

    let socket = realm
        .datagram_socket_with_options(
            fposix_socket::Domain::Ipv4,
            fposix_socket::DatagramSocketProtocol::Udp,
            fposix_socket::SocketCreationOptions { group: Some(wake_group), ..Default::default() },
        )
        .await
        .expect("create datagram socket");
    socket
        .bind(&std::net::SocketAddrV4::new(DST_IP.into(), PORT.get()).into())
        .expect("bind socket");

    let frame = fnet_tun::Frame {
        frame_type: Some(fhardware_network::FrameType::Ipv4),
        data: Some(
            [1, 2, 3, 4]
                .into_serializer()
                .wrap_in(UdpPacketBuilder::new(SRC_IP, DST_IP, None, PORT))
                .wrap_in(Ipv4PacketBuilder::new(SRC_IP, DST_IP, 64, IpProto::Udp.into()))
                .serialize_vec_outer(&mut NoOpSerializationContext)
                .expect("serialize packet")
                .unwrap_b()
                .into_inner(),
        ),
        port: Some(netstack_testing_common::devices::TUN_DEFAULT_PORT_ID),
        ..Default::default()
    };
    let send_frame_with_lease = async |hold_until_frame| {
        let (lease, lease_peer) = zx::Channel::create();
        tun_device
            .delegate_rx_lease(fhardware_network::DelegatedRxLease {
                handle: Some(fhardware_network::DelegatedRxLeaseHandle::Channel(lease)),
                hold_until_frame: Some(hold_until_frame),
                ..Default::default()
            })
            .expect("delegate lease");
        tun_device.write_frame(&frame).await.expect("write frame").expect("write frame error");
        lease_peer
    };

    // Signal that the client is asleep and suspend the system. Reaching
    // ExecutionStateLevel::Inactive guarantees the netstack handled
    // BeforeSuspend, so the wake group has already reset its data watcher.
    wake_watcher.signal_peer(WAITER_AWAKE_SIGNAL, WAITER_ASLEEP_SIGNAL).expect("signal asleep");
    sagctl
        .set(&fsagcontrol::SystemActivityGovernorState {
            execution_state_level: Some(fpower_system::ExecutionStateLevel::Inactive),
            application_activity_level: Some(fpower_system::ApplicationActivityLevel::Inactive),
            ..Default::default()
        })
        .await
        .expect("SAG set")
        .expect("SAG set");
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Inactive));

    let first_lease = send_frame_with_lease(1).await;
    let wake_signals = fasync::OnSignals::new(&wake_group_token, GROUP_WAKEUP_SIGNAL)
        .await
        .expect("wait for wake signal");
    assert_eq!(wake_signals & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_WAKEUP_SIGNAL);

    // Leases reach the wake group in order, so the second lease closing proves
    // the first lease was already processed and retained.
    let second_lease = send_frame_with_lease(2).await;
    let _: zx::Signals = fasync::OnSignals::new(&second_lease, zx::Signals::CHANNEL_PEER_CLOSED)
        .await
        .expect("wait closed");
    assert_matches!(
        fasync::OnSignals::new(&first_lease, zx::Signals::CHANNEL_PEER_CLOSED)
            .on_timeout(fasync::MonotonicInstant::after(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT), || {
                Err(zx::Status::TIMED_OUT)
            })
            .await,
        Err(zx::Status::TIMED_OUT)
    );

    wake_watcher.signal_peer(WAITER_ASLEEP_SIGNAL, WAITER_AWAKE_SIGNAL).expect("signal awake");
    let _: zx::Signals = fasync::OnSignals::new(&first_lease, zx::Signals::CHANNEL_PEER_CLOSED)
        .await
        .expect("wait closed");
    let idle_signals = fasync::OnSignals::new(&wake_group_token, GROUP_IDLE_SIGNAL)
        .await
        .expect("wait for idle signal");
    assert_eq!(idle_signals & (GROUP_WAKEUP_SIGNAL | GROUP_IDLE_SIGNAL), GROUP_IDLE_SIGNAL);
    assert_matches!(
        fasync::OnSignals::new(&wake_group_token, GROUP_WAKEUP_SIGNAL)
            .on_timeout(fasync::MonotonicInstant::after(ASYNC_EVENT_NEGATIVE_CHECK_TIMEOUT), || {
                Err(zx::Status::TIMED_OUT)
            })
            .await,
        Err(zx::Status::TIMED_OUT)
    );
}

struct PendingWakeAlarm {
    alarm_id: String,
    deadline: fasync::BootInstant,
    responder: falarms::WakeAlarmsSetAndWaitResponder,
}

/// Applies a single `WakeAlarms` request, dropping any superseded or cancelled
/// responder with `WakeAlarmsError::Dropped` and signaling `NotifySetupDone`
/// for new `SetAndWait` calls.
///
/// Returns `true` if a new `SetAndWait` superseded a previously armed alarm.
fn apply_wake_alarms_request(
    req: falarms::WakeAlarmsRequest,
    pending: &mut Option<PendingWakeAlarm>,
) -> bool {
    match req {
        falarms::WakeAlarmsRequest::SetAndWait { deadline, mode, alarm_id, responder } => {
            assert!(!alarm_id.is_empty());
            let superseded = if let Some(prev) = pending.take() {
                assert_eq!(prev.alarm_id, alarm_id);
                let _: Result<(), fidl::Error> =
                    prev.responder.send(Err(falarms::WakeAlarmsError::Dropped));
                true
            } else {
                false
            };
            let setup_event = assert_matches!(
                mode,
                falarms::SetMode::NotifySetupDone(event) => event
            );
            setup_event
                .signal(zx::Signals::NONE, zx::Signals::EVENT_SIGNALED)
                .expect("signal NotifySetupDone");
            *pending = Some(PendingWakeAlarm {
                alarm_id,
                deadline: fasync::BootInstant::from_nanos(deadline.into_nanos()),
                responder,
            });
            superseded
        }
        falarms::WakeAlarmsRequest::Cancel { alarm_id, .. } => {
            if let Some(prev) = pending.take_if(|a| a.alarm_id == alarm_id) {
                let _: Result<(), fidl::Error> =
                    prev.responder.send(Err(falarms::WakeAlarmsError::Dropped));
            }
            false
        }
        req => panic!("unexpected WakeAlarms request: {req:?}"),
    }
}

/// Transitions SAG to `Inactive` and waits for `fake-suspend` to enter
/// suspend, servicing any `WakeAlarms` setup/cancel requests that arrive
/// during `BeforeSuspend`.
///
/// Returns the number of `SetAndWait` requests that superseded a previously
/// armed alarm before suspend completed.
async fn suspend_while_handling_alarms(
    sagctl: &fsagcontrol::StateProxy,
    sag_state: &mut (impl Stream<Item = fpower_system::ExecutionStateLevel> + Unpin),
    suspend_device: &ftest_suspendcontrol::DeviceProxy,
    wake_alarms_stream: &mut falarms::WakeAlarmsRequestStream,
    pending_alarm: &mut Option<PendingWakeAlarm>,
) -> usize {
    let mut set_inactive = pin!(
        sagctl
            .set(&fsagcontrol::SystemActivityGovernorState {
                execution_state_level: Some(fpower_system::ExecutionStateLevel::Inactive),
                application_activity_level: Some(fpower_system::ApplicationActivityLevel::Inactive),
                ..Default::default()
            })
            .fuse()
    );
    let mut await_suspend = pin!(suspend_device.await_suspend().fuse());
    let mut sag_set_done = false;
    let mut suspended = false;
    let mut superseded_count = 0;

    while !sag_set_done || !suspended {
        futures::select! {
            res = set_inactive => {
                res.expect("SAG set FIDL").expect("SAG set");
                sag_set_done = true;
            }
            res = await_suspend => {
                assert_eq!(
                    res.expect("await_suspend FIDL").expect("await_suspend").state_index,
                    Some(0),
                );
                suspended = true;
            }
            req = wake_alarms_stream.next() => {
                let req = req.expect("wake alarms stream ended").expect("WakeAlarms FIDL");
                if apply_wake_alarms_request(req, pending_alarm) {
                    superseded_count += 1;
                }
            }
        }
    }
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Inactive));
    superseded_count
}

/// Waits for `fake-suspend` to enter suspend while servicing any `WakeAlarms`
/// setup/cancel requests that arrive during `BeforeSuspend`.
///
/// Returns the number of `SetAndWait` requests processed before suspend
/// completed.
async fn await_suspend_while_handling_alarms(
    suspend_device: &ftest_suspendcontrol::DeviceProxy,
    wake_alarms_stream: &mut falarms::WakeAlarmsRequestStream,
    pending_alarm: &mut Option<PendingWakeAlarm>,
) -> usize {
    let mut await_suspend = pin!(suspend_device.await_suspend().fuse());
    let mut set_and_wait_count = 0;
    loop {
        futures::select! {
            res = await_suspend => {
                assert_eq!(
                    res.expect("await_suspend FIDL").expect("await_suspend").state_index,
                    Some(0),
                );
                break;
            }
            req = wake_alarms_stream.next() => {
                let req = req.expect("wake alarms stream ended").expect("WakeAlarms FIDL");
                if matches!(req, falarms::WakeAlarmsRequest::SetAndWait { .. }) {
                    set_and_wait_count += 1;
                }
                let _: bool = apply_wake_alarms_request(req, pending_alarm);
            }
        }
    }
    set_and_wait_count
}

/// Sleeps until `alarm.deadline`, resumes SAG to `Active`, acquires a wake
/// lease, and replies to `SetAndWait` with that lease.
async fn wake_for_alarm(
    alarm: PendingWakeAlarm,
    sagctl: &fsagcontrol::StateProxy,
    sag_state: &mut (impl Stream<Item = fpower_system::ExecutionStateLevel> + Unpin),
    sag: &fpower_system::ActivityGovernorProxy,
    suspend_device: &ftest_suspendcontrol::DeviceProxy,
) {
    fasync::Timer::new(alarm.deadline).await;

    let (resume_res, set_res) = futures::future::join(
        suspend_device.resume(&ftest_suspendcontrol::DeviceResumeRequest::Result(
            ftest_suspendcontrol::SuspendResult { ..Default::default() },
        )),
        sagctl.set(&fsagcontrol::SystemActivityGovernorState {
            execution_state_level: Some(fpower_system::ExecutionStateLevel::Active),
            application_activity_level: Some(fpower_system::ApplicationActivityLevel::Active),
            ..Default::default()
        }),
    )
    .await;
    resume_res.expect("fake-suspend resume FIDL").expect("fake-suspend resume");
    set_res.expect("SAG set FIDL").expect("SAG set");
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let wake_lease = sag
        .acquire_wake_lease("mock-wake-alarm")
        .await
        .expect("acquire_wake_lease FIDL")
        .expect("acquire_wake_lease");
    let _: Result<(), fidl::Error> = alarm.responder.send(Ok(wake_lease));
}

async fn wait_for_router_solicitation(tx_frame_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>) {
    async {
        loop {
            let data = tx_frame_rx.next().await.expect("TX frame channel closed");
            if parse_icmp_packet_in_ip_packet_in_ethernet_frame::<Ipv6, _, RouterSolicitation, _>(
                &data,
                EthernetFrameLengthCheck::NoCheck,
                |_| {},
            )
            .is_ok()
            {
                return;
            }
        }
    }
    .on_timeout(netstack_testing_common::ASYNC_EVENT_POSITIVE_CHECK_TIMEOUT, || {
        panic!("timed out waiting for Router Solicitation")
    })
    .await;
}

async fn expect_dad_ns_in_prefix(
    tx_frame_rx: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    prefix: net_types::ip::Subnet<Ipv6Addr>,
) -> Ipv6Addr {
    async {
        loop {
            let data = tx_frame_rx.next().await.expect("TX frame channel closed");
            if let Ok((_src_mac, _dst_mac, src_ip, _dst_ip, _ttl, message, _code)) =
                parse_icmp_packet_in_ip_packet_in_ethernet_frame::<
                    Ipv6,
                    _,
                    NeighborSolicitation,
                    _,
                >(&data, EthernetFrameLengthCheck::NoCheck, |_| {})
            {
                let target = *message.target_address();
                if src_ip == Ipv6::UNSPECIFIED_ADDRESS && prefix.contains(&target) {
                    return target;
                }
            }
        }
    }
    .on_timeout(netstack_testing_common::ASYNC_EVENT_POSITIVE_CHECK_TIMEOUT, || {
        panic!("timed out waiting for DAD NS in {prefix}")
    })
    .await
}

fn find_assigned_ipv6_addr(
    iface: &finterfaces_ext::PropertiesAndState<(), finterfaces_ext::DefaultInterest>,
    pred: impl Fn(Ipv6Addr) -> bool,
) -> Option<Ipv6Addr> {
    iface.properties.addresses.iter().find_map(
        |finterfaces_ext::Address { addr, assignment_state, .. }| {
            assert_eq!(*assignment_state, fnet_interfaces::AddressAssignmentState::Assigned);
            match addr.addr {
                fnet::IpAddress::Ipv6(fnet::Ipv6Address { addr }) => {
                    let v6 = Ipv6Addr::from_bytes(addr);
                    pred(v6).then_some(v6)
                }
                fnet::IpAddress::Ipv4(fnet::Ipv4Address { .. }) => None,
            }
        },
    )
}

/// Tests end-to-end IPv6 provisioning (link-up while suspended with a status
/// wake lease baton, link-local DAD, Router Solicitation, Router Advertisement
/// SLAAC with a delegated RX wake lease, and global address DAD) while the
/// system suspends between wake alarms.
#[netstack_test]
async fn ipv6_provisioning_resumes_from_suspend(name: &str) {
    // Use a 5s RetransTimer in the RA so `BeforeSuspend` has ample headroom to
    // suspend SAG before the global SLAAC DAD timer elapses in Netstack3's
    // timer heap.
    const RA_RETRANS_TIMER_MS: u32 = 5_000;

    let scope = fasync::Scope::new_with_name("ipv6_provisioning_resumes_from_suspend");
    let sandbox = netemul::TestSandbox::new().expect("failed to create sandbox");
    let (realm, mut wake_alarms_fs) =
        create_power_realm_with_wake_alarms(&sandbox, name, true).await;

    let suspend_device = realm
        .connect_to_protocol::<ftest_suspendcontrol::DeviceMarker>()
        .expect("connect to suspend device");
    set_up_default_suspender(&suspend_device).await;

    let sagctl =
        realm.connect_to_protocol::<fsagcontrol::StateMarker>().expect("connect to SAG ctl");
    let mut sag_state = pin!(execution_state_level_stream(&sagctl));
    assert_eq!(sag_state.next().await, Some(fpower_system::ExecutionStateLevel::Active));

    let sag = realm
        .connect_to_protocol::<fpower_system::ActivityGovernorMarker>()
        .expect("connect to SAG");

    // Create an initially offline, administratively enabled Ethernet TUN
    // interface so we can exercise `SetOnlineWithLease` while SAG is suspended
    // and `DelegateRxLease` on Router Advertisement delivery.
    let (tun_device, device) =
        netstack_testing_common::devices::create_tun_device_with(fnet_tun::DeviceConfig {
            blocking: Some(true),
            ..Default::default()
        });
    let (tun_port, port) = netstack_testing_common::devices::create_eth_tun_port(
        &tun_device,
        netstack_testing_common::devices::TUN_DEFAULT_PORT_ID,
        fnet::MacAddress { octets: eth_consts::MAC_ADDR2.bytes() },
    )
    .await;
    let (tx_frame_tx, mut tx_frame_rx) = mpsc::unbounded::<Vec<u8>>();
    let tun_device_for_tx = tun_device.clone();
    let _: fasync::JoinHandle<()> = scope.spawn(async move {
        loop {
            let fnet_tun::Frame { data, .. } =
                tun_device_for_tx.read_frame().await.expect("read_frame FIDL").expect("read_frame");
            let data = data.expect("TX frame missing data");
            if tx_frame_tx.unbounded_send(data).is_err() {
                break;
            }
        }
    });

    let device_control = netstack_testing_common::devices::install_device(&realm, device);
    let port_id = port.get_info().await.expect("get port info").id.expect("port id");
    let (admin_control, admin_server) =
        fidl::endpoints::create_proxy::<fnet_interfaces_admin::ControlMarker>();
    device_control
        .create_interface(
            &port_id,
            admin_server,
            fnet_interfaces_admin::Options { name: Some("eth".into()), ..Default::default() },
        )
        .expect("create ethernet interface");
    let control = finterfaces_ext::admin::Control::new(admin_control);
    let if_id = control.get_id().await.expect("get interface id");

    // Disable temporary SLAAC addresses so only one stable global address
    // undergoes DAD, and allow plenty of Router Solicitation retries so RS
    // never exhausts before the RA arrives, even if test stalls.
    let _: fnet_interfaces_admin::Configuration = control
        .set_configuration(&fnet_interfaces_admin::Configuration {
            ipv6: Some(fnet_interfaces_admin::Ipv6Configuration {
                ndp: Some(fnet_interfaces_admin::NdpConfiguration {
                    slaac: Some(fnet_interfaces_admin::SlaacConfiguration {
                        temporary_address: Some(false),
                        ..Default::default()
                    }),
                    router_solicitations: Some(
                        fnet_interfaces_admin::RouterSolicitationConfiguration {
                            max: Some(u8::MAX),
                            ..Default::default()
                        },
                    ),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        })
        .await
        .expect("set_configuration FIDL")
        .expect("set_configuration");
    assert_matches!(control.enable().await, Ok(Ok(true)));

    let mut wake_alarms_stream = wake_alarms_fs.next().await.expect("wake alarms connection");

    let interfaces_state =
        realm.connect_to_protocol::<fnet_interfaces::StateMarker>().expect("connect to state");
    let mut if_watcher_state =
        finterfaces_ext::InterfaceState::<(), finterfaces_ext::DefaultInterest>::Unknown(if_id);
    let mut if_event_stream = pin!(
        finterfaces_ext::event_stream_from_state::<finterfaces_ext::DefaultInterest>(
            &interfaces_state,
            Default::default(),
        )
        .expect("creating interface event stream")
    );
    finterfaces_ext::wait_interface_with_id(&mut if_event_stream, &mut if_watcher_state, |iface| {
        assert!(!iface.properties.online);
        Some(())
    })
    .await
    .expect("wait initial offline state");

    // Suspend SAG while the interface is offline.
    let mut pending_alarm: Option<PendingWakeAlarm> = None;
    let _: usize = suspend_while_handling_alarms(
        &sagctl,
        &mut sag_state,
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    assert!(pending_alarm.is_none(), "no wake alarms should be armed while offline");

    // Bring up the interface while SAG is suspended using a real SAG wake lease
    // baton (`SetOnlineWithLease`). Netstack3 must hold the baton across link-up,
    // arm its initial IPv6 DAD/RS wake alarm before `BeforeSuspend` completes,
    // and then allow SAG to re-enter suspend.
    let (nic_link_up_lease, resume_res) = futures::future::join(
        sag.acquire_wake_lease("nic-link-up"),
        suspend_device.resume(&ftest_suspendcontrol::DeviceResumeRequest::Result(
            ftest_suspendcontrol::SuspendResult { ..Default::default() },
        )),
    )
    .await;
    let nic_link_up_lease =
        nic_link_up_lease.expect("acquire_wake_lease FIDL").expect("acquire_wake_lease");
    resume_res.expect("fake-suspend resume FIDL").expect("fake-suspend resume");
    tun_port
        .set_online_with_lease(true, Some(nic_link_up_lease))
        .await
        .expect("set_online_with_lease");

    let _: usize = await_suspend_while_handling_alarms(
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    let first_alarm =
        pending_alarm.take().expect("IPv6 DAD/RS wake alarm should be armed after link-up");

    // Wake SAG at the first link-up alarm deadline and complete initial
    // link-local DAD + RS #1 while servicing any subsequent WakeAlarms.
    wake_for_alarm(first_alarm, &sagctl, &mut sag_state, &sag, &suspend_device).await;

    let link_local_addr = {
        let mut alarm_timer = pin!(OptionFuture::default());
        let mut initial_provisioning = pin!(
            futures::future::join(
                wait_for_router_solicitation(&mut tx_frame_rx),
                finterfaces_ext::wait_interface_with_id(
                    &mut if_event_stream,
                    &mut if_watcher_state,
                    |iface| find_assigned_ipv6_addr(iface, |addr| addr.is_unicast_link_local()),
                )
                .map(|res| res.expect("wait for link-local address")),
            )
            .fuse()
        );
        loop {
            futures::select! {
                ((), addr) = initial_provisioning => break addr,
                req = wake_alarms_stream.next() => {
                    let req = req.expect("wake alarms stream ended").expect("WakeAlarms FIDL");
                    let _: bool = apply_wake_alarms_request(req, &mut pending_alarm);
                    alarm_timer.set(
                        pending_alarm
                            .as_ref()
                            .map(|a| fasync::Timer::new(a.deadline).fuse())
                            .into(),
                    );
                }
                res = alarm_timer => {
                    let () = res.expect("OptionFuture never yields None");
                    alarm_timer.set(None.into());
                    let alarm =
                        pending_alarm.take().expect("active alarm must exist when timer fires");
                    let wake_lease = sag
                        .acquire_wake_lease("mock-wake-alarm")
                        .await
                        .expect("acquire_wake_lease FIDL")
                        .expect("acquire_wake_lease");
                    let _: Result<(), fidl::Error> = alarm.responder.send(Ok(wake_lease));
                }
            }
        }
    };
    info!("link-local address assigned: {link_local_addr}");

    // Suspend SAG while the next Router Solicitation wake alarm is pending,
    // then wake SAG at its deadline and observe the RS transmission.
    let early_rs_count = suspend_while_handling_alarms(
        &sagctl,
        &mut sag_state,
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    let rs_alarm = pending_alarm.take().expect("RS wake alarm should be armed during suspend");
    wake_for_alarm(rs_alarm, &sagctl, &mut sag_state, &sag, &suspend_device).await;
    for _ in 0..=early_rs_count {
        wait_for_router_solicitation(&mut tx_frame_rx).await;
    }

    // Suspend SAG while the next RS wake alarm is armed, then deliver a Router
    // Advertisement with a SLAAC prefix and non-zero router lifetime
    // (cancelling further RS wake timers) while SAG is suspended using a
    // delegated RX wake lease. Netstack3 must hold the RX wake lease across RA
    // processing, send the global SLAAC DAD NS, arm the global DAD wake alarm
    // before `BeforeSuspend` completes, and then allow SAG to re-enter suspend.
    let _: usize = suspend_while_handling_alarms(
        &sagctl,
        &mut sag_state,
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    let rs_alarm_deadline = pending_alarm
        .as_ref()
        .expect("RS wake alarm should be armed during suspend before RA")
        .deadline;

    let ra = RouterAdvertisement::new(
        0,                   /* current_hop_limit */
        false,               /* managed_flag */
        false,               /* other_config_flag */
        9999,                /* router_lifetime */
        0,                   /* reachable_time */
        RA_RETRANS_TIMER_MS, /* retransmit_timer */
    );
    let options = [NdpOptionBuilder::PrefixInformation(PrefixInformation::new(
        ipv6_consts::GLOBAL_PREFIX.prefix(),
        false, /* on_link_flag */
        true,  /* autonomous_address_configuration_flag */
        99999, /* valid_lifetime */
        99999, /* preferred_lifetime */
        ipv6_consts::GLOBAL_PREFIX.network(),
    ))];
    let ra_bytes = netstack_testing_common::ndp::create_message(
        eth_consts::MAC_ADDR,
        Mac::from(&Ipv6::ALL_NODES_LINK_LOCAL_MULTICAST_ADDRESS),
        ipv6_consts::LINK_LOCAL_ADDR,
        Ipv6::ALL_NODES_LINK_LOCAL_MULTICAST_ADDRESS.get(),
        ra,
        &options,
    )
    .expect("create Router Advertisement");
    let (ra_rx_lease, resume_res) = futures::future::join(
        sag.acquire_wake_lease("nic-rx-ra"),
        suspend_device.resume(&ftest_suspendcontrol::DeviceResumeRequest::Result(
            ftest_suspendcontrol::SuspendResult { ..Default::default() },
        )),
    )
    .await;
    let ra_rx_lease = ra_rx_lease.expect("acquire_wake_lease FIDL").expect("acquire_wake_lease");
    resume_res.expect("fake-suspend resume FIDL").expect("fake-suspend resume");
    tun_device
        .delegate_rx_lease(fhardware_network::DelegatedRxLease {
            handle: Some(fhardware_network::DelegatedRxLeaseHandle::Eventpair(ra_rx_lease)),
            hold_until_frame: Some(1),
            ..Default::default()
        })
        .expect("delegate RA RX wake lease");
    tun_device
        .write_frame(&fnet_tun::Frame {
            frame_type: Some(fhardware_network::FrameType::Ethernet),
            data: Some(ra_bytes.as_ref().to_vec()),
            port: Some(netstack_testing_common::devices::TUN_DEFAULT_PORT_ID),
            ..Default::default()
        })
        .await
        .expect("write_frame FIDL")
        .expect("write_frame RA");

    let ra_set_and_wait_count = await_suspend_while_handling_alarms(
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    assert!(
        ra_set_and_wait_count > 0,
        "global DAD wake alarm should be armed after RA processing before re-suspend"
    );
    let dad_alarm =
        pending_alarm.take().expect("global DAD wake alarm should be armed during suspend");
    assert!(
        dad_alarm.deadline > rs_alarm_deadline,
        "expected global DAD alarm ({:?}) to replace earlier RS alarm ({:?})",
        dad_alarm.deadline,
        rs_alarm_deadline,
    );
    let global_dad_addr =
        expect_dad_ns_in_prefix(&mut tx_frame_rx, ipv6_consts::GLOBAL_PREFIX).await;

    // While SAG is suspended and the DAD wake alarm has not fired, the global
    // SLAAC address must still be tentative.
    let mut global_addr_fut = pin!(finterfaces_ext::wait_interface_with_id(
        &mut if_event_stream,
        &mut if_watcher_state,
        |iface| find_assigned_ipv6_addr(iface, |addr| addr == global_dad_addr),
    ));
    assert_matches!((&mut global_addr_fut).now_or_never(), None);

    // Wake SAG at the DAD deadline and verify the global SLAAC address becomes
    // assigned.
    wake_for_alarm(dad_alarm, &sagctl, &mut sag_state, &sag, &suspend_device).await;
    let assigned_global_addr = global_addr_fut.await.expect("wait for global SLAAC address");
    assert_eq!(assigned_global_addr, global_dad_addr);

    // With RS cancelled by the RA and global DAD complete, netstack should
    // release its keep-alive lease and allow SAG to suspend with no further
    // wake alarms armed.
    let _: usize = suspend_while_handling_alarms(
        &sagctl,
        &mut sag_state,
        &suspend_device,
        &mut wake_alarms_stream,
        &mut pending_alarm,
    )
    .await;
    assert!(pending_alarm.is_none(), "no wake alarms should remain armed after provisioning");

    scope.cancel().await;
}
