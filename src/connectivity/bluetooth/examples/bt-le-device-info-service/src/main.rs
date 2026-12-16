// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use bt_le_device_info_service_config::Config;
use fidl_fuchsia_bluetooth_gatt2 as gatt;
use fuchsia_component::client::connect_to_protocol;
use log::{info, warn};

mod device_info;
mod service;

use crate::device_info::DeviceInfo;
use crate::service::DeviceInformationService;

fn security_requirements(security: &str) -> Result<gatt::SecurityRequirements, Error> {
    match security {
        "none" => Ok(gatt::SecurityRequirements::default()),
        "enc" => {
            Ok(gatt::SecurityRequirements { encryption_required: Some(true), ..Default::default() })
        }
        "auth" => Ok(gatt::SecurityRequirements {
            encryption_required: Some(true),
            authentication_required: Some(true),
            ..Default::default()
        }),
        other => Err(format_err!("invalid security value: {other}")),
    }
}

#[fuchsia::main(logging_tags = ["bt-le-device-info-service"])]
async fn main() -> Result<(), Error> {
    let config = Config::take_from_startup_handle();
    let security = security_requirements(&config.security)?;
    let service = DeviceInformationService::new(DeviceInfo::from(config), security);
    if service.characteristic_count() == 0 {
        warn!("No device information is configured. The published service will be empty.");
    }

    // The connection to the gatt2.Server protocol must be kept open for as long as the service
    // is published.
    let gatt_server = connect_to_protocol::<gatt::Server_Marker>()?;
    let service_requests = service.publish(&gatt_server).await?;
    info!(
        "Published the Device Information Service with {} characteristic(s) to the local GATT \
        database.",
        service.characteristic_count()
    );

    service.run(service_requests).await?;
    warn!("Device Information GATT service was closed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;

    #[fuchsia::test]
    fn security_requirements_from_configuration() {
        assert_eq!(
            security_requirements("none").expect("valid"),
            gatt::SecurityRequirements::default()
        );
        assert_eq!(
            security_requirements("enc").expect("valid"),
            gatt::SecurityRequirements { encryption_required: Some(true), ..Default::default() }
        );
        assert_eq!(
            security_requirements("auth").expect("valid"),
            gatt::SecurityRequirements {
                encryption_required: Some(true),
                authentication_required: Some(true),
                ..Default::default()
            }
        );
    }

    #[fuchsia::test]
    fn invalid_security_configuration_is_error() {
        assert_matches!(security_requirements(""), Err(_));
        assert_matches!(security_requirements("high"), Err(_));
    }
}
