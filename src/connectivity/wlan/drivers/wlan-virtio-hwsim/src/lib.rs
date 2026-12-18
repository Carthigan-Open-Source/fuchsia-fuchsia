// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#[cfg_attr(not(test), expect(dead_code, reason = "wired in upcoming transport/softmac commits"))]
pub(crate) mod netlink;
pub(crate) mod phy;

use fdf_component::{Driver, DriverContext, DriverError, ServiceInstance};
use fidl_next_fuchsia_hardware_pci as pci;
use fidl_next_fuchsia_wlan_phy as phy_fidl;
use fuchsia_component::server::ServiceFs;
use fuchsia_trace;
use futures::StreamExt;
use zx::Status;

struct WlanVirtioHwsim {
    _node: fdf_component::Node,
    _scope: fuchsia_async::Scope,
}

fdf_component::driver_register!(WlanVirtioHwsim);

impl Driver for WlanVirtioHwsim {
    const NAME: &'static str = "wlan-virtio-hwsim";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        fuchsia_trace::duration!(c"wlan-virtio-hwsim", c"driver_start");
        log::info!("Starting {} driver skeleton", Self::NAME);

        let pci_service: ServiceInstance<pci::Service> =
            context.incoming.service().connect_next().inspect_err(|status| {
                log::error!(status:?; "Failed to connect to PCI service");
            })?;

        let (client_end, server_end) = zx::Channel::create();
        let _pci_device =
            fidl_next::ClientEnd::<pci::Device, zx::Channel>::from_untyped(client_end);
        pci_service.device(fidl_next::ServerEnd::from_untyped(server_end)).map_err(|e| {
            log::error!("Failed to get PCI device proxy: {:?}", e);
            Status::INTERNAL
        })?;

        let node = context.take_node()?;
        let scope = fuchsia_async::Scope::new_with_name(Self::NAME);
        let mut outgoing = ServiceFs::new();

        let offer = fdf_component::ServiceOffer::<phy_fidl::Service>::new_next()
            .add_default_named_next(
                &mut outgoing,
                "default",
                phy::PhyService {
                    scope: scope.to_handle(),
                    next_conn_id: std::sync::atomic::AtomicU32::new(0),
                },
            )
            .build_zircon_offer_next();

        let child_builder = fdf_component::NodeBuilder::new("wlanphy").add_offer(offer);
        let child_args = child_builder.build();

        let _child_controller = node.add_child(child_args).await?;

        context.serve_outgoing(&mut outgoing)?;
        scope.spawn(outgoing.collect());

        Ok(WlanVirtioHwsim { _node: node, _scope: scope })
    }

    async fn stop(self) {
        log::info!("Stopping {} driver", Self::NAME);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fdf_component::ServiceOffer;
    use fdf_component::testing::harness::TestHarness;
    use fidl_next_fuchsia_wlan_common as wlan_common;
    use fuchsia_component::server::ServiceFs;

    #[fuchsia::test]
    async fn test_driver_start() {
        let mut service_fs = ServiceFs::new();
        let tasks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tasks_clone = tasks.clone();

        struct FakePciService {
            tasks: std::sync::Arc<std::sync::Mutex<Vec<fuchsia_async::Task<()>>>>,
        }

        impl pci::ServiceHandler for FakePciService {
            fn device(&self, server_end: fidl_next::ServerEnd<pci::Device>) {
                let task = fuchsia_async::Task::spawn(async move {
                    let _server_end = server_end;
                    futures::future::pending::<()>().await;
                });
                self.tasks.lock().unwrap().push(task);
            }
        }

        let offer = ServiceOffer::<pci::Service>::new_next()
            .add_default_named_next(
                &mut service_fs,
                "default",
                FakePciService { tasks: tasks_clone },
            )
            .build_zircon_offer_next();

        let mut harness =
            TestHarness::<WlanVirtioHwsim>::new().set_driver_incoming(service_fs).add_offer(offer);

        let started_driver = harness.start_driver().await.expect("failed to start driver");

        let service_proxy: fdf_component::ServiceInstance<phy_fidl::Service> =
            started_driver.driver_outgoing().service().connect_next().unwrap();

        let (client_end, server_end) = fidl_next::fuchsia::create_channel();
        service_proxy.device(server_end).unwrap();

        let client = client_end.spawn();

        let response = client.get_supported_mac_roles().await;
        assert!(response.is_ok());
        let get_roles_res = response.unwrap();
        assert!(get_roles_res.is_ok());
        let roles_table = get_roles_res.unwrap();
        let supported_roles = roles_table.supported_mac_roles.as_ref().unwrap();
        assert_eq!(supported_roles.len(), 1);
        assert_eq!(supported_roles[0], wlan_common::WlanMacRole::Client);

        started_driver.stop_driver().await;
    }
}
