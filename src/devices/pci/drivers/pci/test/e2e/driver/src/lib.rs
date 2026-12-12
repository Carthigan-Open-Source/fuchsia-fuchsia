// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod checks;
mod e1000e;
mod edu;
mod pci_testdev;
mod virtio_balloon;

use fdf_component::{Driver, DriverContext, DriverError, Node, ServiceInstance, driver_register};
use fidl_next::Client;
use fidl_next::fuchsia::create_channel;
use fidl_next_fuchsia_hardware_pci::{Device as PciDevice, DeviceInfo, Service as PciService};
use log::error;
use zx::Status;

struct PciQemuTestDriver {
    _node: Node,
}

async fn connect_pci(context: &DriverContext) -> Result<(Client<PciDevice>, DeviceInfo), Status> {
    let service: ServiceInstance<PciService> =
        context.incoming.service().instance("pci").connect_next().map_err(|err| {
            error!("Failed to connect to PCI service instance: {err}");
            Status::NOT_FOUND
        })?;
    let (client_end, server_end) = create_channel();
    service.device(server_end).map_err(|err| {
        error!("Failed to connect to PCI device protocol: {err}");
        Status::NOT_FOUND
    })?;
    let client = client_end.spawn();
    let info = client
        .get_device_info()
        .await
        .map_err(|err| {
            error!("Failed to query PCI device info: {err:?}");
            Status::INTERNAL
        })?
        .info;
    Ok((client, info))
}

impl Driver for PciQemuTestDriver {
    const NAME: &str = "pci-qemu-test-driver";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let node = context.take_node()?;
        let (pci, info) = connect_pci(&context).await?;

        match (info.vendor_id, info.device_id) {
            (pci_testdev::VID, pci_testdev::DID) => pci_testdev::run(&pci, &info).await,
            (virtio_balloon::VID, virtio_balloon::DID) => virtio_balloon::run(&pci, &info).await,
            (edu::VID, edu::DID) => edu::run(&pci, &info).await,
            (e1000e::VID, e1000e::DID) => e1000e::run(&pci, &info).await,
            (vid, did) => {
                error!(
                    "PCI_QEMU_TEST {} unknown FAIL unexpected device {vid:#06x}:{did:#06x}",
                    checks::bdf_string(&info),
                );
            }
        }

        Ok(Self { _node: node })
    }
}

driver_register!(PciQemuTestDriver);
