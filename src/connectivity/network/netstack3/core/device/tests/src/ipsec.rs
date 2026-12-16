// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assert_matches::assert_matches;
use ip_test_macro::ip_test;
use net_types::ip::{AddrSubnet, Ipv4, Ipv6, Mtu};
use net_types::{Witness, ZonedAddr};
use netstack3_base::testutil::TestIpExt;
use netstack3_core::IpExt;
use netstack3_core::routes::{AddableEntry, AddableMetric, RawMetric};
use netstack3_core::sync::RemoveResourceResult;
use netstack3_core::testutil::{
    CtxPairExt as _, DEFAULT_INTERFACE_METRIC, FakeBindingsCtx, FakeCtx,
};
use netstack3_core::udp::UdpRemotePort;
use netstack3_device::DeviceId;
use netstack3_device::ipsec::{self, IpsecDevice, IpsecDeviceCreationProperties};
use netstack3_device::testutil::DeviceCounterExpectations;
use netstack3_ip as ip;

const MTU: Mtu = Mtu::new(1400);

fn add_ipsec_device(ctx: &mut FakeCtx) -> DeviceId<FakeBindingsCtx> {
    ctx.core_api()
        .device::<IpsecDevice>()
        .add_device_with_default_state(
            IpsecDeviceCreationProperties { mtu: MTU },
            DEFAULT_INTERFACE_METRIC,
        )
        .into()
}

// Smoke test verifying [`IpsecDevice`] implements the traits required to
// satisfy the [`DeviceApi`].
#[test]
fn add_remove_ipsec_device() {
    let mut ctx = FakeCtx::default();
    let mut device_api = ctx.core_api().device::<IpsecDevice>();
    let device = device_api.add_device_with_default_state(
        IpsecDeviceCreationProperties { mtu: MTU },
        DEFAULT_INTERFACE_METRIC,
    );
    assert_matches!(device_api.remove_device(device), RemoveResourceResult::Removed(_));
}

#[test]
fn get_set_mtu() {
    const MTU1: Mtu = Mtu::new(1);
    const MTU2: Mtu = Mtu::new(2);

    let mut ctx = FakeCtx::default();
    let device = ctx.core_api().device::<IpsecDevice>().add_device_with_default_state(
        IpsecDeviceCreationProperties { mtu: MTU1 },
        DEFAULT_INTERFACE_METRIC,
    );
    assert_eq!(ipsec::get_mtu(&mut ctx.core_ctx(), &device), MTU1);
    ipsec::set_mtu(&mut ctx.core_ctx(), &device, MTU2);
    assert_eq!(ipsec::get_mtu(&mut ctx.core_ctx(), &device), MTU2);

    // The IP layer observes the device's MTU.
    let device: DeviceId<_> = device.into();
    assert_eq!(ip::IpDeviceMtuContext::<Ipv4>::get_mtu(&mut ctx.core_ctx(), &device), MTU2);
    assert_eq!(ip::IpDeviceMtuContext::<Ipv6>::get_mtu(&mut ctx.core_ctx(), &device), MTU2);
}

// Verify that a socket can listen on an IP address that is assigned to an IPsec
// device and send through that device, and that the sent frames are dropped
// since IPsec devices can't transmit yet.
#[netstack3_macros::context_ip_bounds(I, FakeBindingsCtx)]
#[ip_test(I)]
fn available_to_socket_layer<I: TestIpExt + IpExt>() {
    let mut ctx = FakeCtx::default();
    let device = add_ipsec_device(&mut ctx);
    ctx.test_api().enable_device(&device);

    let addr =
        AddrSubnet::new(I::TEST_ADDRS.local_ip.get(), I::TEST_ADDRS.subnet.prefix()).unwrap();
    ctx.core_api()
        .device_ip::<I>()
        .add_ip_addr_subnet(&device, addr)
        .expect("add address should succeed");

    let socket = ctx.core_api().udp::<I>().create();
    ctx.core_api()
        .udp::<I>()
        .listen(&socket, Some(ZonedAddr::Unzoned(I::TEST_ADDRS.local_ip)), None)
        .expect("listen should succeed");

    ctx.test_api()
        .add_route(
            AddableEntry::without_gateway(
                I::TEST_ADDRS.subnet,
                device.clone(),
                AddableMetric::ExplicitMetric(RawMetric(0)),
            )
            .into(),
        )
        .expect("add route through IPsec device");

    let buf = packet::Buf::new(b"hello".to_vec(), ..);
    ctx.core_api()
        .udp::<I>()
        .send_to(
            &socket,
            Some(ZonedAddr::Unzoned(I::TEST_ADDRS.remote_ip)),
            UdpRemotePort::from(8080),
            buf,
            Default::default(),
        )
        .expect("send should succeed");

    DeviceCounterExpectations {
        send_total_frames: 1,
        send_dropped_no_queue: 1,
        ..Default::default()
    }
    .assert_counters(&ctx.core_ctx(), &device);
}
