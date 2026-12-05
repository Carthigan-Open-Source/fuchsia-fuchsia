// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/502205225): Remove once the control plane and datapath wire up `cdc`.
#[expect(dead_code, unused_imports)]
mod cdc;

use fdf_component::{
    Driver, DriverContext, DriverError, Incoming, Node, NodeBuilder, driver_register,
};
use fidl_fuchsia_boot_metadata as fboot_metadata;
use fidl_fuchsia_io as fio;
use fidl_next::ProtocolError;
use fidl_next_fuchsia_driver_metadata as fdf_metadata;
use fuchsia_async::Scope;
use fuchsia_component::directory::Directory;
use log::{error, info};
use net_types::UnicastAddr;
use net_types::ethernet::Mac;
use zx::Status;

struct UsbNcmDriver {
    _node: Node,
    scope: Scope,
}

fn generate_locally_administered_mac() -> UnicastAddr<Mac> {
    let mut random_mac = [0u8; Mac::BYTES];
    zx::cprng_draw(&mut random_mac);
    // Set locally administered bit (bit 1) and clear multicast bit (bit 0).
    random_mac[0] = (random_mac[0] & 0xFE) | 0x02;
    UnicastAddr::new(Mac::new(random_mac))
        .expect("locally administered MAC with multicast bit cleared must be unicast")
}

async fn read_boot_mac_address(
    incoming: &Incoming,
    scope: &Scope,
) -> Result<Option<UnicastAddr<Mac>>, Status> {
    let path = format!(
        "/svc/{}/default/metadata",
        <fboot_metadata::MacAddressMetadata as fidl::Serializable>::SERIALIZABLE_NAME,
    );
    let (client_end, server_end) = fidl_next::fuchsia::create_channel::<fdf_metadata::Metadata>();
    match incoming.open(&path, fio::Flags::PROTOCOL_SERVICE, server_end.into_untyped()) {
        Ok(()) => {}
        // `MacAddressMetadata` is optional; absence is expected on boards/tests without boot MAC
        // metadata.
        Err(err) if err.root_cause().downcast_ref::<Status>() == Some(&Status::NOT_FOUND) => {
            return Ok(None);
        }
        Err(err) => {
            error!("Failed to open MacAddressMetadata service: {err:?}");
            return Err(err
                .root_cause()
                .downcast_ref::<Status>()
                .copied()
                .unwrap_or(Status::INTERNAL));
        }
    }

    let client = client_end.spawn_on(scope);
    let resp = match client.get_persisted_metadata().await {
        Ok(Ok(resp)) => resp,
        // Expected when the optional `MacAddressMetadata` capability is not routed.
        Ok(Err(Status::NOT_FOUND)) | Err(fidl_next::Error::Protocol(ProtocolError::PeerClosed)) => {
            return Ok(None);
        }
        Err(fidl_next::Error::Protocol(ProtocolError::PeerClosedWithEpitaph(raw)))
            if raw == Status::NOT_FOUND.into_raw() =>
        {
            return Ok(None);
        }
        Ok(Err(status)) => {
            error!("get_persisted_metadata returned unexpected status: {status:?}");
            return Err(status);
        }
        Err(err) => {
            error!("FIDL error reading MacAddressMetadata: {err:?}");
            return Err(Status::INTERNAL);
        }
    };

    let meta = match fidl::unpersist::<fboot_metadata::MacAddressMetadata>(&resp.persisted_metadata)
    {
        Ok(meta) => meta,
        Err(err) => {
            error!("Failed to unpersist MacAddressMetadata: {err:?}");
            return Err(Status::INTERNAL);
        }
    };

    let mac = match meta.mac_address {
        Some(mac) => Mac::new(mac.octets),
        None => {
            error!("MacAddressMetadata did not contain a mac_address field");
            return Err(Status::INTERNAL);
        }
    };
    if mac == Mac::UNSPECIFIED {
        error!("MacAddressMetadata contains unspecified MAC address");
        return Err(Status::INTERNAL);
    }
    match UnicastAddr::new(mac) {
        Some(unicast) => Ok(Some(unicast)),
        None => {
            error!("MacAddressMetadata contains non-unicast MAC address");
            Err(Status::INTERNAL)
        }
    }
}

async fn resolve_mac_address(
    incoming: &Incoming,
    scope: &Scope,
) -> Result<UnicastAddr<Mac>, Status> {
    match read_boot_mac_address(incoming, scope).await? {
        Some(mac) => Ok(mac),
        None => {
            let mac = generate_locally_administered_mac();
            info!("Boot MAC address metadata absent; using generated MAC {mac}");
            Ok(mac)
        }
    }
}

impl Driver for UsbNcmDriver {
    const NAME: &str = "usb-ncm-function";

    async fn start(mut context: DriverContext) -> Result<Self, DriverError> {
        let scope = Scope::new_with_name("usb-ncm-function-driver");
        let _base_mac = resolve_mac_address(&context.incoming, &scope).await?;
        let node = context.take_node()?;
        let child_args = NodeBuilder::new(Self::NAME).build();
        node.add_child(child_args).await?;

        Ok(Self { _node: node, scope })
    }

    async fn stop(self) {
        self.scope.cancel().await;
    }
}

driver_register!(UsbNcmDriver);

#[cfg(test)]
mod tests;
