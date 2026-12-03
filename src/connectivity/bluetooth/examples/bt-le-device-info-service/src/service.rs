// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Context as _, Error, format_err};
use fidl::endpoints::{Responder, create_request_stream};
use fidl_fuchsia_bluetooth_gatt2 as gatt;
use fuchsia_bluetooth::types::Uuid;
use futures::stream::TryStreamExt;

use crate::device_info::DeviceInfo;

#[derive(Clone, Copy, Debug)]
struct CharacteristicSpec {
    handle: gatt::Handle,
    uuid: Uuid,
}

impl CharacteristicSpec {
    fn publish(self, value: Option<impl Into<Vec<u8>>>) -> Option<PublishedCharacteristic> {
        Some(PublishedCharacteristic { handle: self.handle, uuid: self.uuid, value: value?.into() })
    }
}

// DIS v1.1 service and characteristic UUIDs (Bluetooth Assigned Numbers) and fixed local handles.
const DEVICE_INFORMATION_SERVICE_UUID: Uuid = Uuid::new16(0x180a);
const DEVICE_INFORMATION_SERVICE_HANDLE: gatt::ServiceHandle = gatt::ServiceHandle { value: 1 };

const MANUFACTURER_NAME: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 1 }, uuid: Uuid::new16(0x2a29) };
const MODEL_NUMBER: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 2 }, uuid: Uuid::new16(0x2a24) };
const SERIAL_NUMBER: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 3 }, uuid: Uuid::new16(0x2a25) };
const HARDWARE_REVISION: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 4 }, uuid: Uuid::new16(0x2a27) };
const FIRMWARE_REVISION: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 5 }, uuid: Uuid::new16(0x2a26) };
const SOFTWARE_REVISION: CharacteristicSpec =
    CharacteristicSpec { handle: gatt::Handle { value: 6 }, uuid: Uuid::new16(0x2a28) };

#[derive(Debug)]
struct PublishedCharacteristic {
    handle: gatt::Handle,
    uuid: Uuid,
    value: Vec<u8>,
}

/// GATT Device Information Service (DIS) server backed by a fixed set of characteristics.
#[derive(Debug)]
pub struct DeviceInformationService {
    characteristics: Vec<PublishedCharacteristic>,
    security: gatt::SecurityRequirements,
}

impl DeviceInformationService {
    pub fn new(info: DeviceInfo, security: gatt::SecurityRequirements) -> Self {
        let characteristics = [
            MANUFACTURER_NAME.publish(info.manufacturer_name),
            MODEL_NUMBER.publish(info.model_number),
            SERIAL_NUMBER.publish(info.serial_number),
            HARDWARE_REVISION.publish(info.hardware_revision),
            FIRMWARE_REVISION.publish(info.firmware_revision),
            SOFTWARE_REVISION.publish(info.software_revision),
        ]
        .into_iter()
        .flatten()
        .collect();
        Self { characteristics, security }
    }

    pub fn characteristic_count(&self) -> usize {
        self.characteristics.len()
    }

    fn service_info(&self) -> gatt::ServiceInfo {
        let characteristics = self
            .characteristics
            .iter()
            .map(|characteristic| gatt::Characteristic {
                handle: Some(characteristic.handle),
                type_: Some(characteristic.uuid.into()),
                // DIS v1.1 Table 3.1 permits only READ.
                properties: Some(gatt::CharacteristicPropertyBits::READ),
                permissions: Some(gatt::AttributePermissions {
                    read: Some(self.security.clone()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .collect();
        gatt::ServiceInfo {
            handle: Some(DEVICE_INFORMATION_SERVICE_HANDLE),
            kind: Some(gatt::ServiceKind::Primary),
            type_: Some(DEVICE_INFORMATION_SERVICE_UUID.into()),
            characteristics: Some(characteristics),
            ..Default::default()
        }
    }

    pub async fn publish(
        &self,
        gatt_server: &gatt::Server_Proxy,
    ) -> Result<gatt::LocalServiceRequestStream, Error> {
        let (service_client, service_stream) = create_request_stream::<gatt::LocalServiceMarker>();
        gatt_server
            .publish_service(&self.service_info(), service_client)
            .await
            .context("error sending the request to publish the service")?
            .map_err(|error| {
                format_err!("failed to publish the service to the GATT server: {error:?}")
            })?;
        Ok(service_stream)
    }

    /// Returns the remainder of the characteristic value from `offset`; the GATT server truncates
    /// responses to `ATT_MTU - 1`.
    fn read_value(&self, handle: gatt::Handle, offset: i32) -> Result<&[u8], gatt::Error> {
        let characteristic = self
            .characteristics
            .iter()
            .find(|characteristic| characteristic.handle == handle)
            .ok_or(gatt::Error::InvalidHandle)?;
        let offset = usize::try_from(offset).map_err(|_| gatt::Error::InvalidOffset)?;
        // Per ATT_READ_BLOB_REQ, offset == len is valid and returns an empty slice.
        characteristic.value.get(offset..).ok_or(gatt::Error::InvalidOffset)
    }

    fn handle_request(&self, request: gatt::LocalServiceRequest) {
        match request {
            gatt::LocalServiceRequest::ReadValue { handle, offset, responder, .. } => {
                let _ = responder.send(self.read_value(handle, offset));
            }
            gatt::LocalServiceRequest::WriteValue { responder, .. } => {
                let _ = responder.send(Err(gatt::Error::WriteNotPermitted));
            }
            gatt::LocalServiceRequest::CharacteristicConfiguration { responder, .. } => {
                let _ = responder.send();
            }
            gatt::LocalServiceRequest::ValueChangedCredit { .. } => {}
            gatt::LocalServiceRequest::PeerUpdate { responder, .. } => {
                // Not responding suppresses further PeerUpdate calls; the stack does not send
                // PeerUpdate yet.
                responder.drop_without_shutdown();
            }
        }
    }

    pub async fn run(&self, mut stream: gatt::LocalServiceRequestStream) -> Result<(), Error> {
        while let Some(request) =
            stream.try_next().await.context("error reading a request to the service")?
        {
            self.handle_request(request);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use fidl::endpoints::{ClientEnd, Proxy, create_proxy_and_stream};
    use fuchsia_bluetooth::assigned_numbers::{find_characteristic_number, find_service_uuid};
    use fuchsia_bluetooth::types::PeerId;
    use futures::future;
    use futures::stream::StreamExt;
    use std::collections::HashSet;
    use std::pin::pin;
    use std::task::Poll;

    /// Max characteristic value bytes in a single response at the default LE ATT_MTU (23 - 1).
    const DEFAULT_RESPONSE_VALUE_SIZE: usize = 22;

    fn no_security() -> gatt::SecurityRequirements {
        gatt::SecurityRequirements::default()
    }

    fn example_device_info() -> DeviceInfo {
        DeviceInfo {
            manufacturer_name: Some("Example Manufacturer".to_string()),
            model_number: Some("Model 1".to_string()),
            serial_number: Some("SN-0001".to_string()),
            hardware_revision: Some("B".to_string()),
            firmware_revision: Some("0.9".to_string()),
            software_revision: Some("1.2.3".to_string()),
        }
    }

    async fn serve<Client, ClientFuture>(service: &DeviceInformationService, client: Client)
    where
        Client: FnOnce(gatt::LocalServiceProxy) -> ClientFuture,
        ClientFuture: Future<Output = ()>,
    {
        let (proxy, stream) = create_proxy_and_stream::<gatt::LocalServiceMarker>();
        let (result, ()) = future::join(service.run(stream), client(proxy)).await;
        assert_matches!(result, Ok(()));
    }

    async fn read(
        proxy: &gatt::LocalServiceProxy,
        handle: gatt::Handle,
        offset: i32,
    ) -> Result<Vec<u8>, gatt::Error> {
        proxy.read_value(&PeerId(1).into(), &handle, offset).await.expect("FIDL response")
    }

    async fn expect_publish(
        gatt_server: &mut gatt::Server_RequestStream,
        result: Result<(), gatt::PublishServiceError>,
    ) -> (gatt::ServiceInfo, ClientEnd<gatt::LocalServiceMarker>) {
        let request = gatt_server.next().await.expect("a request").expect("FIDL request");
        let (info, service, responder) =
            request.into_publish_service().expect("only possible request");
        responder.send(result).expect("response is sent");
        (info, service)
    }

    fn read_only_characteristic(
        spec: CharacteristicSpec,
        security: &gatt::SecurityRequirements,
    ) -> gatt::Characteristic {
        gatt::Characteristic {
            handle: Some(spec.handle),
            type_: Some(spec.uuid.into()),
            properties: Some(gatt::CharacteristicPropertyBits::READ),
            permissions: Some(gatt::AttributePermissions {
                read: Some(security.clone()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[fuchsia::test]
    fn service_definition_has_configured_values_only() {
        let security =
            gatt::SecurityRequirements { encryption_required: Some(true), ..Default::default() };
        let info = DeviceInfo {
            manufacturer_name: Some("Example Manufacturer".to_string()),
            software_revision: Some("1.2.3".to_string()),
            ..Default::default()
        };
        let service = DeviceInformationService::new(info, security.clone());
        assert_eq!(service.characteristic_count(), 2);

        assert_eq!(
            service.service_info(),
            gatt::ServiceInfo {
                handle: Some(DEVICE_INFORMATION_SERVICE_HANDLE),
                kind: Some(gatt::ServiceKind::Primary),
                type_: Some(DEVICE_INFORMATION_SERVICE_UUID.into()),
                characteristics: Some(vec![
                    read_only_characteristic(MANUFACTURER_NAME, &security),
                    read_only_characteristic(SOFTWARE_REVISION, &security),
                ]),
                ..Default::default()
            }
        );
    }

    #[fuchsia::test]
    fn service_definition_without_values_has_no_characteristics() {
        let service = DeviceInformationService::new(DeviceInfo::default(), no_security());
        assert_eq!(service.characteristic_count(), 0);

        // The list of characteristics must be present to publish an empty service.
        assert_eq!(service.service_info().characteristics, Some(vec![]));
    }

    #[fuchsia::test]
    fn uuids_match_assigned_numbers() {
        let service = find_service_uuid("Device Information Service").expect("assigned number");
        assert_eq!(DEVICE_INFORMATION_SERVICE_UUID, Uuid::new16(service.number));

        let characteristics = [
            (MANUFACTURER_NAME.uuid, "Manufacturer Name String"),
            (MODEL_NUMBER.uuid, "Model Number String"),
            (SERIAL_NUMBER.uuid, "Serial Number String"),
            (HARDWARE_REVISION.uuid, "Hardware Revision String"),
            (FIRMWARE_REVISION.uuid, "Firmware Revision String"),
            (SOFTWARE_REVISION.uuid, "Software Revision String"),
        ];
        for (uuid, name) in characteristics {
            let characteristic = find_characteristic_number(name).expect("assigned number");
            assert_eq!(uuid, Uuid::new16(characteristic.number), "{name}");
        }
    }

    #[fuchsia::test]
    fn service_definition_pairs_each_handle_with_its_uuid() {
        let security = no_security();
        let service = DeviceInformationService::new(example_device_info(), security.clone());
        let characteristics = service.service_info().characteristics.expect("characteristics");

        let expected_characteristics = [
            MANUFACTURER_NAME,
            MODEL_NUMBER,
            SERIAL_NUMBER,
            HARDWARE_REVISION,
            FIRMWARE_REVISION,
            SOFTWARE_REVISION,
        ]
        .map(|spec| read_only_characteristic(spec, &security));
        assert_eq!(characteristics, expected_characteristics);

        let handles: HashSet<_> =
            characteristics.iter().map(|characteristic| characteristic.handle).collect();
        assert_eq!(handles.len(), characteristics.len());
        let uuids: HashSet<_> =
            characteristics.iter().map(|characteristic| characteristic.type_).collect();
        assert_eq!(uuids.len(), characteristics.len());
    }

    #[fuchsia::test]
    async fn publish_sends_service_definition() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        let (gatt_server, mut gatt_server_stream) =
            create_proxy_and_stream::<gatt::Server_Marker>();

        let (result, (published_info, _service_client)) = future::join(
            service.publish(&gatt_server),
            expect_publish(&mut gatt_server_stream, Ok(())),
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(published_info, service.service_info());
    }

    #[fuchsia::test]
    async fn published_service_serves_reads_until_closed() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        let (gatt_server, mut gatt_server_stream) =
            create_proxy_and_stream::<gatt::Server_Marker>();

        let (publish_result, (published_info, service_client)) = future::join(
            service.publish(&gatt_server),
            expect_publish(&mut gatt_server_stream, Ok(())),
        )
        .await;
        assert_eq!(published_info, service.service_info());
        let service_stream = publish_result.expect("service is published");
        let service_proxy = service_client.into_proxy();

        let mut run_fut = pin!(service.run(service_stream));
        let read_result = {
            let read_fut = pin!(read(&service_proxy, MANUFACTURER_NAME.handle, 0));
            match future::select(read_fut, &mut run_fut).await {
                future::Either::Left((read_result, _)) => read_result,
                future::Either::Right((run_result, _)) => {
                    panic!("service exited before LocalServiceProxy was dropped: {run_result:?}")
                }
            }
        };
        assert_eq!(read_result, Ok(b"Example Manufacturer".to_vec()));

        assert_matches!(futures::poll!(&mut run_fut), Poll::Pending);
        assert!(!gatt_server.is_closed());

        drop(service_proxy);
        assert_matches!(run_fut.await, Ok(()));
        drop((gatt_server, gatt_server_stream));
    }

    #[fuchsia::test]
    async fn publish_error_is_returned() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        let (gatt_server, mut gatt_server_stream) =
            create_proxy_and_stream::<gatt::Server_Marker>();

        let (result, _) = future::join(
            service.publish(&gatt_server),
            expect_publish(
                &mut gatt_server_stream,
                Err(gatt::PublishServiceError::InvalidServiceHandle),
            ),
        )
        .await;

        assert!(result.is_err());
    }

    #[fuchsia::test]
    async fn read_returns_value_of_each_characteristic() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        serve(&service, |proxy| async move {
            let expected_values = [
                (MANUFACTURER_NAME.handle, "Example Manufacturer"),
                (MODEL_NUMBER.handle, "Model 1"),
                (SERIAL_NUMBER.handle, "SN-0001"),
                (HARDWARE_REVISION.handle, "B"),
                (FIRMWARE_REVISION.handle, "0.9"),
                (SOFTWARE_REVISION.handle, "1.2.3"),
            ];
            for (handle, expected_value) in expected_values {
                assert_eq!(read(&proxy, handle, 0).await, Ok(expected_value.as_bytes().to_vec()));
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn read_at_offset_returns_remainder_of_value() {
        // Place multi-byte "é" across byte 22 to verify offsets slice raw UTF-8 bytes.
        let manufacturer_name = "Example Manufacturer é With A Long Name";
        let value = manufacturer_name.as_bytes().to_vec();
        assert!(value.len() > DEFAULT_RESPONSE_VALUE_SIZE);
        assert!(!manufacturer_name.is_char_boundary(DEFAULT_RESPONSE_VALUE_SIZE));

        let info = DeviceInfo {
            manufacturer_name: Some(manufacturer_name.to_string()),
            ..Default::default()
        };
        let service = DeviceInformationService::new(info, no_security());
        serve(&service, |proxy| async move {
            let handle = MANUFACTURER_NAME.handle;
            let length = i32::try_from(value.len()).expect("length fits in the offset");
            let second_part_offset =
                i32::try_from(DEFAULT_RESPONSE_VALUE_SIZE).expect("size fits in the offset");

            assert_eq!(read(&proxy, handle, 0).await, Ok(value.clone()));
            assert_eq!(
                read(&proxy, handle, second_part_offset).await,
                Ok(value[DEFAULT_RESPONSE_VALUE_SIZE..].to_vec())
            );
            assert_eq!(read(&proxy, handle, length).await, Ok(vec![]));
            assert_eq!(read(&proxy, handle, length + 1).await, Err(gatt::Error::InvalidOffset));
            assert_eq!(read(&proxy, handle, -1).await, Err(gatt::Error::InvalidOffset));
        })
        .await;
    }

    #[fuchsia::test]
    async fn read_of_unpublished_characteristic_is_error() {
        let info = DeviceInfo {
            manufacturer_name: Some("Example Manufacturer".to_string()),
            ..Default::default()
        };
        let service = DeviceInformationService::new(info, no_security());
        serve(&service, |proxy| async move {
            assert_eq!(
                read(&proxy, SERIAL_NUMBER.handle, 0).await,
                Err(gatt::Error::InvalidHandle)
            );
            let unknown_handle = gatt::Handle { value: 100 };
            assert_eq!(read(&proxy, unknown_handle, 0).await, Err(gatt::Error::InvalidHandle));
        })
        .await;
    }

    #[fuchsia::test]
    async fn write_is_error() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        serve(&service, |proxy| async move {
            let request = gatt::LocalServiceWriteValueRequest {
                peer_id: Some(PeerId(1).into()),
                handle: Some(MANUFACTURER_NAME.handle),
                offset: Some(0),
                value: Some(b"Other Manufacturer".to_vec()),
                ..Default::default()
            };
            let result = proxy.write_value(&request).await.expect("FIDL response");
            assert_eq!(result, Err(gatt::Error::WriteNotPermitted));

            assert_eq!(
                read(&proxy, MANUFACTURER_NAME.handle, 0).await,
                Ok(b"Example Manufacturer".to_vec())
            );
        })
        .await;
    }

    #[fuchsia::test]
    async fn requests_that_do_not_apply_are_ignored() {
        let service = DeviceInformationService::new(example_device_info(), no_security());
        serve(&service, |proxy| async move {
            let peer_id = PeerId(1).into();
            proxy
                .characteristic_configuration(
                    &peer_id,
                    &MANUFACTURER_NAME.handle,
                    /* notify */ true,
                    /* indicate */ false,
                )
                .await
                .expect("configuration is acknowledged");
            proxy.value_changed_credit(1).expect("credit is sent");
            let _peer_update_response = proxy.peer_update(&gatt::LocalServicePeerUpdateRequest {
                peer_id: Some(peer_id),
                ..Default::default()
            });

            assert_eq!(read(&proxy, HARDWARE_REVISION.handle, 0).await, Ok(b"B".to_vec()));
        })
        .await;
    }
}
