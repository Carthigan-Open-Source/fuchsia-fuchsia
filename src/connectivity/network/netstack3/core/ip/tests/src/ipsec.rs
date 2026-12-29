// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assert_matches::assert_matches;
use ip_test_macro::ip_test;
use net_types::SpecifiedAddr;
use net_types::ip::{Ip, Mtu};
use netstack3_base::testutil::TestIpExt;
use netstack3_core::IpExt;
use netstack3_core::device::{IpsecDevice, IpsecDeviceCreationProperties, IpsecDeviceId};
use netstack3_core::error::{ExistsError, NotFoundError};
use netstack3_core::ip::{InboundSa, InboundSaKey, SaAddr};
use netstack3_core::sync::RemoveResourceResult;
use netstack3_core::testutil::{
    CtxPairExt as _, DEFAULT_INTERFACE_METRIC, FakeBindingsCtx, FakeCtx,
};
use packet_formats::esp::Spi;

const SPI: Spi = Spi::new(0x1234).unwrap();
const OTHER_SPI: Spi = Spi::new(0x5678).unwrap();

fn add_ipsec_device(ctx: &mut FakeCtx) -> IpsecDeviceId<FakeBindingsCtx> {
    ctx.core_api().device::<IpsecDevice>().add_device_with_default_state(
        IpsecDeviceCreationProperties { mtu: Mtu::new(1400) },
        DEFAULT_INTERFACE_METRIC,
    )
}

fn sa_addr<I: Ip>(addr: SpecifiedAddr<I::Addr>) -> SaAddr<I::Addr> {
    SaAddr::try_from(addr).unwrap()
}

fn inbound_sa<I: TestIpExt>(
    device: &IpsecDeviceId<FakeBindingsCtx>,
) -> InboundSa<I, IpsecDeviceId<FakeBindingsCtx>> {
    InboundSa { src_addr: sa_addr::<I>(I::TEST_ADDRS.remote_ip), device: device.clone() }
}

#[netstack3_macros::context_ip_bounds(I, FakeBindingsCtx)]
#[ip_test(I)]
fn add_remove_inbound_sa<I: TestIpExt + IpExt>() {
    let mut ctx = FakeCtx::default();
    let device = add_ipsec_device(&mut ctx);
    let key = InboundSaKey { spi: SPI, dst_addr: sa_addr::<I>(I::TEST_ADDRS.local_ip) };

    let mut api = ctx.core_api().ipsec::<I>();
    assert_eq!(api.add_inbound_sa(key, inbound_sa::<I>(&device)), Ok(()));
    assert_eq!(api.add_inbound_sa(key, inbound_sa::<I>(&device)), Err(ExistsError));
    assert_eq!(api.remove_inbound_sa(key), Ok(()));
    assert_eq!(api.remove_inbound_sa(key), Err(NotFoundError));
}

/// How a second inbound SA differs from an existing one.
#[derive(Debug)]
enum SecondSaDifference {
    Same,
    DifferentSpi,
    DifferentSrcAddr,
    DifferentDstAddr,
}

#[netstack3_macros::context_ip_bounds(I, FakeBindingsCtx)]
#[ip_test(I, test = false)]
#[test_case::test_case(SecondSaDifference::Same => Err(ExistsError); "identical")]
#[test_case::test_case(SecondSaDifference::DifferentSpi => Ok(()); "different SPI")]
#[test_case::test_case(
    SecondSaDifference::DifferentSrcAddr => Err(ExistsError);
    "different source address"
)]
#[test_case::test_case(
    SecondSaDifference::DifferentDstAddr => Ok(());
    "different destination address"
)]
fn inbound_sa_key_uniqueness<I: TestIpExt + IpExt>(
    difference: SecondSaDifference,
) -> Result<(), ExistsError> {
    let mut ctx = FakeCtx::default();
    let device = add_ipsec_device(&mut ctx);
    let dst_addr = sa_addr::<I>(I::TEST_ADDRS.local_ip);
    let src_addr = sa_addr::<I>(I::TEST_ADDRS.remote_ip);

    let mut api = ctx.core_api().ipsec::<I>();
    assert_eq!(
        api.add_inbound_sa(
            InboundSaKey { spi: SPI, dst_addr },
            InboundSa { src_addr, device: device.clone() },
        ),
        Ok(())
    );

    let (spi, dst_addr, src_addr) = match difference {
        SecondSaDifference::Same => (SPI, dst_addr, src_addr),
        SecondSaDifference::DifferentSpi => (OTHER_SPI, dst_addr, src_addr),
        SecondSaDifference::DifferentSrcAddr => {
            (SPI, dst_addr, sa_addr::<I>(I::get_other_remote_ip_address(3)))
        }
        SecondSaDifference::DifferentDstAddr => {
            (SPI, sa_addr::<I>(I::get_other_ip_address(3)), src_addr)
        }
    };
    api.add_inbound_sa(InboundSaKey { spi, dst_addr }, InboundSa { src_addr, device })
}

// Verify that an inbound SA doesn't keep its IPsec device alive.
#[netstack3_macros::context_ip_bounds(I, FakeBindingsCtx)]
#[ip_test(I)]
fn inbound_sa_does_not_hold_device<I: TestIpExt + IpExt>() {
    let mut ctx = FakeCtx::default();
    let device = add_ipsec_device(&mut ctx);
    let key = InboundSaKey { spi: SPI, dst_addr: sa_addr::<I>(I::TEST_ADDRS.local_ip) };

    assert_eq!(ctx.core_api().ipsec::<I>().add_inbound_sa(key, inbound_sa::<I>(&device)), Ok(()));
    assert_matches!(
        ctx.core_api().device::<IpsecDevice>().remove_device(device),
        RemoveResourceResult::Removed(_)
    );
    assert_eq!(ctx.core_api().ipsec::<I>().remove_inbound_sa(key), Ok(()));
}
