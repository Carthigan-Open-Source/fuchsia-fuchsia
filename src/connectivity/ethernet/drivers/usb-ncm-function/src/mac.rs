// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdf_component::Incoming;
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

pub async fn resolve_mac_address(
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

#[cfg(test)]
mod tests {
    use fdf_component::ServiceOffer;
    use fidl_fuchsia_net as fnet;
    use fuchsia_async::ScopeHandle;
    use fuchsia_component::DEFAULT_SERVICE_INSTANCE;
    use fuchsia_component::server::ServiceFs;
    use futures::StreamExt as _;

    use super::*;

    #[derive(Clone)]
    enum FakeMetadataBehavior {
        Respond(Result<Vec<u8>, Status>),
        CloseWithEpitaph(Status),
    }

    struct FakeMetadataHandler {
        behavior: FakeMetadataBehavior,
        scope: ScopeHandle,
    }

    impl fdf_metadata::ServiceHandler for FakeMetadataHandler {
        fn metadata(&self, server_end: fidl_next::ServerEnd<fdf_metadata::Metadata>) {
            match self.behavior.clone() {
                FakeMetadataBehavior::Respond(response) => {
                    drop(self.scope.spawn_local(async move {
                        let dispatcher = fidl_next::ServerDispatcher::new(server_end);
                        let _: FakeMetadataServer = dispatcher
                            .run_local(FakeMetadataServer { response })
                            .await
                            .expect("metadata server run");
                    }));
                }
                FakeMetadataBehavior::CloseWithEpitaph(status) => {
                    fidl::epitaph::ChannelEpitaphExt::close_with_epitaph(
                        server_end.into_untyped(),
                        status,
                    )
                    .expect("close metadata server with epitaph");
                }
            }
        }
    }

    struct FakeMetadataServer {
        response: Result<Vec<u8>, Status>,
    }

    impl fdf_metadata::MetadataLocalServerHandler for FakeMetadataServer {
        async fn get_persisted_metadata(
            &mut self,
            responder: fidl_next::Responder<fdf_metadata::metadata::GetPersistedMetadata>,
        ) {
            match &self.response {
                Ok(bytes) => {
                    responder.respond(bytes.as_slice()).await.expect("respond with metadata");
                }
                Err(status) => {
                    responder.respond_err(*status).await.expect("respond with metadata error");
                }
            }
        }
    }

    fn incoming_with_mac_metadata(
        behavior: Option<FakeMetadataBehavior>,
        scope: &Scope,
    ) -> Incoming {
        let mut fs = ServiceFs::new_local();
        if let Some(behavior) = behavior {
            let _: ServiceOffer<_> = ServiceOffer::<fdf_metadata::Service>::new_with_name(
                <fboot_metadata::MacAddressMetadata as fidl::Serializable>::SERIALIZABLE_NAME,
            )
            .add_default_named_next(
                &mut fs,
                DEFAULT_SERVICE_INSTANCE,
                FakeMetadataHandler { behavior, scope: scope.to_handle() },
            );
        }
        let (client, server) = fidl::endpoints::create_endpoints::<fio::DirectoryMarker>();
        let _: &mut ServiceFs<_> = fs.serve_connection(server).expect("serve_connection");
        drop(scope.spawn_local(fs.collect()));
        Incoming::from(client)
    }

    #[fuchsia::test]
    fn test_generated_mac_is_unicast_locally_administered() {
        for _ in 0..16 {
            let mac = generate_locally_administered_mac();
            assert_eq!(mac.bytes()[0] & 0x01, 0, "multicast bit must be clear");
            assert_eq!(mac.bytes()[0] & 0x02, 0x02, "locally administered bit must be set");
        }
    }

    #[fuchsia::test]
    async fn test_resolve_mac_address_from_boot_metadata() {
        let scope = Scope::new();
        let expected_mac = UnicastAddr::new(Mac::new([0x02, 0x11, 0x22, 0x33, 0x44, 0x55]))
            .expect("test MAC must be unicast");
        let persisted = fidl::persist(&fboot_metadata::MacAddressMetadata {
            mac_address: Some(fnet::MacAddress { octets: expected_mac.bytes() }),
            ..Default::default()
        })
        .expect("persist MacAddressMetadata");
        let incoming =
            incoming_with_mac_metadata(Some(FakeMetadataBehavior::Respond(Ok(persisted))), &scope);

        let mac = resolve_mac_address(&incoming, &scope)
            .await
            .expect("resolve_mac_address should succeed");
        assert_eq!(mac, expected_mac);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_resolve_mac_address_absent_metadata_falls_back_to_random() {
        let scope = Scope::new();

        // Empty incoming namespace (`Incoming::open` returns `Status::NOT_FOUND`).
        let empty_incoming = Incoming::from(Vec::new());
        let mac = resolve_mac_address(&empty_incoming, &scope)
            .await
            .expect("empty incoming should fall back to random MAC");
        assert_eq!(mac.bytes()[0] & 0x03, 0x02);

        // ServiceFs without `MacAddressMetadata` routed (channel closes on open).
        let unrouted_incoming = incoming_with_mac_metadata(None, &scope);
        let mac = resolve_mac_address(&unrouted_incoming, &scope)
            .await
            .expect("unrouted metadata should fall back to random MAC");
        assert_eq!(mac.bytes()[0] & 0x03, 0x02);

        // Metadata service routed but reporting `Status::NOT_FOUND`.
        let not_found_incoming = incoming_with_mac_metadata(
            Some(FakeMetadataBehavior::Respond(Err(Status::NOT_FOUND))),
            &scope,
        );
        let mac = resolve_mac_address(&not_found_incoming, &scope)
            .await
            .expect("NOT_FOUND metadata should fall back to random MAC");
        assert_eq!(mac.bytes()[0] & 0x03, 0x02);

        // Metadata channel closed with a `Status::NOT_FOUND` epitaph.
        let not_found_epitaph_incoming = incoming_with_mac_metadata(
            Some(FakeMetadataBehavior::CloseWithEpitaph(Status::NOT_FOUND)),
            &scope,
        );
        let mac = resolve_mac_address(&not_found_epitaph_incoming, &scope)
            .await
            .expect("NOT_FOUND epitaph should fall back to random MAC");
        assert_eq!(mac.bytes()[0] & 0x03, 0x02);

        scope.cancel().await;
    }

    #[fuchsia::test(logging = false)]
    async fn test_resolve_mac_address_missing_mac_field_returns_error() {
        let scope = Scope::new();
        let persisted = fidl::persist(&fboot_metadata::MacAddressMetadata {
            mac_address: None,
            ..Default::default()
        })
        .expect("persist empty MacAddressMetadata");
        let incoming =
            incoming_with_mac_metadata(Some(FakeMetadataBehavior::Respond(Ok(persisted))), &scope);

        assert_eq!(resolve_mac_address(&incoming, &scope).await, Err(Status::INTERNAL));
        scope.cancel().await;
    }

    #[fuchsia::test(logging = false)]
    async fn test_resolve_mac_address_non_unicast_mac_returns_error() {
        let scope = Scope::new();
        for bad_mac in
            [Mac::UNSPECIFIED, Mac::new([0x01, 0x11, 0x22, 0x33, 0x44, 0x55]), Mac::BROADCAST]
        {
            let persisted = fidl::persist(&fboot_metadata::MacAddressMetadata {
                mac_address: Some(fnet::MacAddress { octets: bad_mac.bytes() }),
                ..Default::default()
            })
            .expect("persist invalid MacAddressMetadata");
            let incoming = incoming_with_mac_metadata(
                Some(FakeMetadataBehavior::Respond(Ok(persisted))),
                &scope,
            );
            assert_eq!(resolve_mac_address(&incoming, &scope).await, Err(Status::INTERNAL));
        }
        scope.cancel().await;
    }

    #[fuchsia::test(logging = false)]
    async fn test_resolve_mac_address_corrupt_metadata_returns_error() {
        let scope = Scope::new();
        let incoming = incoming_with_mac_metadata(
            Some(FakeMetadataBehavior::Respond(Ok(vec![0xFF, 0x00, 0x01]))),
            &scope,
        );

        assert_eq!(resolve_mac_address(&incoming, &scope).await, Err(Status::INTERNAL));
        scope.cancel().await;
    }

    #[fuchsia::test(logging = false)]
    async fn test_resolve_mac_address_unexpected_server_status_returns_error() {
        let scope = Scope::new();
        let incoming = incoming_with_mac_metadata(
            Some(FakeMetadataBehavior::Respond(Err(Status::IO))),
            &scope,
        );

        assert_eq!(resolve_mac_address(&incoming, &scope).await, Err(Status::IO));

        let epitaph_incoming = incoming_with_mac_metadata(
            Some(FakeMetadataBehavior::CloseWithEpitaph(Status::UNAVAILABLE)),
            &scope,
        );
        assert_eq!(resolve_mac_address(&epitaph_incoming, &scope).await, Err(Status::INTERNAL));
        scope.cancel().await;
    }
}
