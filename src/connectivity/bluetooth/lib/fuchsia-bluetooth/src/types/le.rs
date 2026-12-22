// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! This module declares native Rust encodings equivalent to FIDL structs for the
//! Bluetooth LowEnergy interfaces. These structs use standard Rust primitives
//! rather than the default mapping from FIDL, and derive the `Clone` trait for a
//! more ergonomic api than those exposed in the `fidl_fuchsia_bluetooth_le`
//! crate.
//!
//! These types also implement the `From` trait, so usage when receiving a fidl
//! struct is simply a case of calling `.into(...)` (`From` implies `Into`):
//!
//! ```ignore
//!   fn use_peer(fidl_peer: fidl_fuchsia_bluetooth_le::RemoteDevice) {
//!      let peer: Le::RemoteDevice = fidl_peer.into();
//!      ...
//!   }
//! ```

use fidl_fuchsia_bluetooth::Appearance;
use fidl_fuchsia_bluetooth_le as fidl;
use std::fmt;
use std::str::FromStr;

use crate::error::Error;
use crate::types::id::PeerId;
use crate::types::uuid::Uuid;
use crate::util::SanitizedStr;

#[derive(Clone, Debug)]
pub struct RemoteDevice {
    pub identifier: String,
    pub connectable: bool,
    pub rssi: Option<i8>,
    pub advertising_data: Option<AdvertisingData>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    pub id: PeerId,
    pub name: Option<String>,
    pub connectable: bool,
    pub rssi: Option<i8>,
    pub advertising_data: Option<AdvertisingData>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AdvertisingData {
    pub name: Option<String>,
    pub tx_power_level: Option<i8>,
    pub appearance: Option<Appearance>,
    pub service_uuids: Vec<Uuid>,
    pub service_data: Vec<ServiceData>,
    pub manufacturer_data: Vec<ManufacturerData>,
    pub uris: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ServiceData {
    pub uuid: Uuid,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ManufacturerData {
    pub company_id: u16,
    pub data: Vec<u8>,
}

impl TryFrom<fidl::RemoteDevice> for RemoteDevice {
    type Error = Error;
    fn try_from(src: fidl::RemoteDevice) -> Result<RemoteDevice, Self::Error> {
        Ok(RemoteDevice {
            identifier: src.identifier,
            connectable: src.connectable,
            rssi: src.rssi.map(|v| v.value),
            advertising_data: match src.advertising_data {
                Some(a) => Some(AdvertisingData::try_from(*a)?),
                None => None,
            },
        })
    }
}

impl TryFrom<fidl::Peer> for Peer {
    type Error = Error;
    fn try_from(src: fidl::Peer) -> Result<Peer, Error> {
        Ok(Peer {
            id: src.id.map(PeerId::from).ok_or_else(|| Error::missing("le.Peer.id"))?,
            name: src.name,
            connectable: src.connectable.unwrap_or_default(),
            rssi: src.rssi,
            advertising_data: src.advertising_data.map(|ad| ad.into()),
        })
    }
}

impl From<fidl::AdvertisingData> for AdvertisingData {
    fn from(src: fidl::AdvertisingData) -> AdvertisingData {
        AdvertisingData {
            name: src.name,
            tx_power_level: src.tx_power_level,
            appearance: src.appearance,
            service_uuids: src
                .service_uuids
                .unwrap_or_default()
                .into_iter()
                .map(|uuid| Uuid::from(uuid))
                .collect(),
            service_data: src
                .service_data
                .unwrap_or_default()
                .into_iter()
                .map(|data| data.into())
                .collect(),
            manufacturer_data: src
                .manufacturer_data
                .unwrap_or_default()
                .into_iter()
                .map(|data| data.into())
                .collect(),
            uris: src.uris.unwrap_or_default(),
        }
    }
}

impl TryFrom<fidl::AdvertisingDataDeprecated> for AdvertisingData {
    type Error = Error;
    fn try_from(src: fidl::AdvertisingDataDeprecated) -> Result<AdvertisingData, Self::Error> {
        Ok(AdvertisingData {
            name: src.name,
            tx_power_level: src.tx_power_level.map(|v| v.value),
            appearance: src
                .appearance
                .map(|v| {
                    Appearance::from_primitive(v.value).ok_or_else(|| {
                        Error::conversion("invalid AdvertisingDataDeprecated.appearance")
                    })
                })
                .map_or(Ok(None), |v| v.map(Some))?,
            service_uuids: src
                .service_uuids
                .unwrap_or_default()
                .into_iter()
                .map(|uuid| Uuid::from_str(&uuid).map_err(|e| e.into()))
                .collect::<Result<Vec<Uuid>, Error>>()?,
            service_data: src
                .service_data
                .unwrap_or_default()
                .into_iter()
                .map(ServiceData::try_from)
                .collect::<Result<Vec<_>, Error>>()?,
            manufacturer_data: src
                .manufacturer_specific_data
                .unwrap_or_default()
                .into_iter()
                .map(|data| data.into())
                .collect(),
            uris: src.uris.unwrap_or_default(),
        })
    }
}

impl TryFrom<fidl::ServiceDataEntry> for ServiceData {
    type Error = Error;
    fn try_from(src: fidl::ServiceDataEntry) -> Result<ServiceData, Self::Error> {
        Ok(ServiceData { uuid: Uuid::from_str(&src.uuid)?, data: src.data })
    }
}

impl From<fidl::ServiceData> for ServiceData {
    fn from(src: fidl::ServiceData) -> ServiceData {
        ServiceData { uuid: Uuid::from(src.uuid), data: src.data }
    }
}

impl From<fidl::ManufacturerSpecificDataEntry> for ManufacturerData {
    fn from(src: fidl::ManufacturerSpecificDataEntry) -> ManufacturerData {
        ManufacturerData { company_id: src.company_id, data: src.data }
    }
}

impl From<fidl::ManufacturerData> for ManufacturerData {
    fn from(src: fidl::ManufacturerData) -> ManufacturerData {
        ManufacturerData { company_id: src.company_id, data: src.data }
    }
}

impl fmt::Display for RemoteDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let connectable = if self.connectable { "connectable" } else { "non-connectable" };

        write!(f, "[device ({}) ", connectable)?;

        if let Some(rssi) = &self.rssi {
            write!(f, "rssi: {}, ", rssi)?;
        }

        if let Some(ad) = &self.advertising_data {
            if let Some(name) = &ad.name {
                write!(f, "{}, ", SanitizedStr(name))?;
            }
            for m in &ad.manufacturer_data {
                write!(f, "(mfct data: {:#06x} - {:x?}), ", m.company_id, m.data)?;
            }
        }

        write!(f, "id: {}]", SanitizedStr(&self.identifier))
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let connectable = if self.connectable { "connectable" } else { "non-connectable" };

        write!(f, "[peer ({}) ", connectable)?;

        if let Some(rssi) = &self.rssi {
            write!(f, "rssi: {}, ", rssi)?;
        }

        if let Some(ad) = &self.advertising_data {
            if let Some(name) = &ad.name {
                write!(f, "{}, ", SanitizedStr(name))?;
            }
        }

        write!(f, "id: {}]", self.id)
    }
}

#[cfg(test)]
mod tests {
    use fidl_fuchsia_bluetooth as fbt;
    use fidl_fuchsia_bluetooth_le as fble;
    use proptest::option;
    use proptest::prelude::*;

    use super::*;
    use crate::util::is_unsafe_display_char;

    fn empty_advertising_data() -> AdvertisingData {
        AdvertisingData {
            name: None,
            tx_power_level: None,
            appearance: None,
            service_uuids: vec![],
            service_data: vec![],
            manufacturer_data: vec![],
            uris: vec![],
        }
    }

    #[test]
    fn advertising_data_from_fidl_empty() {
        let empty_data = fble::AdvertisingData::default();
        let expected = AdvertisingData {
            name: None,
            tx_power_level: None,
            appearance: None,
            service_uuids: vec![],
            service_data: vec![],
            manufacturer_data: vec![],
            uris: vec![],
        };
        let data = AdvertisingData::from(empty_data);
        assert_eq!(expected, data);
    }

    #[test]
    fn advertising_data_from_fidl() {
        let uuid = fbt::Uuid {
            value: [
                0xfb, 0x34, 0x9b, 0x5f, 0x80, 0x00, 0x00, 0x80, 0x00, 0x10, 0x00, 0x00, 0x0d, 0x18,
                0x00, 0x00,
            ],
        };
        let data = fble::AdvertisingData {
            name: Some("hello".to_string()),
            tx_power_level: Some(-10),
            appearance: Some(fbt::Appearance::Watch),
            service_uuids: Some(vec![uuid.clone()]),
            service_data: Some(vec![fble::ServiceData { uuid: uuid.clone(), data: vec![1, 2, 3] }]),
            manufacturer_data: Some(vec![fble::ManufacturerData {
                company_id: 1,
                data: vec![3, 4, 5],
            }]),
            uris: Some(vec!["some/uri".to_string()]),
            ..Default::default()
        };
        let expected = AdvertisingData {
            name: Some("hello".to_string()),
            tx_power_level: Some(-10),
            appearance: Some(fbt::Appearance::Watch),
            service_uuids: vec![Uuid::new16(0x180d)],
            service_data: vec![ServiceData { uuid: Uuid::new16(0x180d), data: vec![1, 2, 3] }],
            manufacturer_data: vec![ManufacturerData { company_id: 1, data: vec![3, 4, 5] }],
            uris: vec!["some/uri".to_string()],
        };
        let data = AdvertisingData::from(data);
        assert_eq!(expected, data);
    }

    #[test]
    fn advertising_data_from_deprecated_fidl_malformed_appearance() {
        let data = fble::AdvertisingDataDeprecated {
            name: None,
            tx_power_level: None,
            appearance: Some(Box::new(fbt::UInt16 { value: 1 })), // fbt::Appearance does not declare this entry
            service_uuids: None,
            service_data: None,
            manufacturer_specific_data: None,
            solicited_service_uuids: None,
            uris: None,
        };
        let data = AdvertisingData::try_from(data);
        assert!(data.is_err());
    }

    #[test]
    fn advertising_data_from_deprecated_fidl_malformed_service_uuid() {
        let data = fble::AdvertisingDataDeprecated {
            name: None,
            tx_power_level: None,
            appearance: None,
            service_uuids: Some(vec!["💩".to_string()]),
            service_data: None,
            manufacturer_specific_data: None,
            solicited_service_uuids: None,
            uris: None,
        };
        let data = AdvertisingData::try_from(data);
        assert!(data.is_err());
    }

    #[test]
    fn advertising_data_from_deprecated_fidl_malformed_service_data() {
        let data = fble::AdvertisingDataDeprecated {
            name: None,
            tx_power_level: None,
            appearance: None,
            service_uuids: None,
            service_data: Some(vec![fble::ServiceDataEntry {
                uuid: "💩".to_string(),
                data: vec![1, 2],
            }]),
            manufacturer_specific_data: None,
            solicited_service_uuids: None,
            uris: None,
        };
        let data = AdvertisingData::try_from(data);
        assert!(data.is_err());
    }

    #[test]
    fn advertising_data_from_deprecated_fidl() {
        let data = fble::AdvertisingDataDeprecated {
            name: Some("hello".to_string()),
            tx_power_level: Some(Box::new(fbt::Int8 { value: -10 })),
            appearance: Some(Box::new(fbt::UInt16 { value: 64 })), // "Phone"
            service_uuids: Some(vec!["0000180d-0000-1000-8000-00805f9b34fb".to_string()]),
            service_data: Some(vec![fble::ServiceDataEntry {
                uuid: "0000180d-0000-1000-8000-00805f9b34fb".to_string(),
                data: vec![1, 2],
            }]),
            manufacturer_specific_data: Some(vec![fble::ManufacturerSpecificDataEntry {
                company_id: 1,
                data: vec![1],
            }]),
            solicited_service_uuids: None,
            uris: Some(vec!["some/uri".to_string()]),
        };
        let expected = AdvertisingData {
            name: Some("hello".to_string()),
            tx_power_level: Some(-10),
            appearance: Some(fbt::Appearance::Phone),
            service_uuids: vec![Uuid::new16(0x180d)],
            service_data: vec![ServiceData { uuid: Uuid::new16(0x180d), data: vec![1, 2] }],
            manufacturer_data: vec![ManufacturerData { company_id: 1, data: vec![1] }],
            uris: vec!["some/uri".to_string()],
        };
        let data = AdvertisingData::try_from(data).expect("expected successful conversion");
        assert_eq!(expected, data);
    }

    #[test]
    fn peer_from_fidl_no_id() {
        let peer = fble::Peer {
            id: None, // Omitted
            ..Default::default()
        };
        let peer = Peer::try_from(peer);
        assert!(peer.is_err());
    }

    #[test]
    fn peer_from_fidl_mandatory_fields_only() {
        let peer = fble::Peer { id: Some(fbt::PeerId { value: 1 }), ..Default::default() };
        let expected = Peer {
            id: PeerId(1),
            name: None,
            connectable: false,
            rssi: None,
            advertising_data: None,
        };
        let peer = Peer::try_from(peer).expect("expected successful conversion");
        assert_eq!(expected, peer);
    }

    #[test]
    fn peer_from_fidl() {
        let peer = fble::Peer {
            id: Some(fbt::PeerId { value: 1 }),
            connectable: Some(true),
            rssi: Some(-10),
            advertising_data: Some(fble::AdvertisingData {
                name: Some("hello".to_string()),
                tx_power_level: Some(-10),
                appearance: Some(fbt::Appearance::Watch),
                ..Default::default()
            }),
            ..Default::default()
        };
        let expected = Peer {
            id: PeerId(1),
            name: None,
            connectable: true,
            rssi: Some(-10),
            advertising_data: Some(AdvertisingData {
                name: Some("hello".to_string()),
                tx_power_level: Some(-10),
                appearance: Some(fbt::Appearance::Watch),
                service_uuids: vec![],
                service_data: vec![],
                manufacturer_data: vec![],
                uris: vec![],
            }),
        };
        let peer = Peer::try_from(peer).expect("expected successful conversion");
        assert_eq!(expected, peer);
    }

    #[test]
    fn remote_device_display_clean_and_optional_fields() {
        let minimal = RemoteDevice {
            identifier: "0000000000000001".to_string(),
            connectable: false,
            rssi: None,
            advertising_data: None,
        };
        assert_eq!(minimal.to_string(), "[device (non-connectable) id: 0000000000000001]");

        let full = RemoteDevice {
            identifier: "1bc18fc31e3b0092".to_string(),
            connectable: true,
            rssi: Some(-42),
            advertising_data: Some(AdvertisingData {
                name: Some("Jürgen's 日本語 Buds 🎧".to_string()),
                manufacturer_data: vec![
                    ManufacturerData { company_id: 0x00e0, data: vec![0x00, 0x0a, 0x1b, 0xff] },
                    ManufacturerData { company_id: 0xffff, data: vec![] },
                ],
                ..empty_advertising_data()
            }),
        };
        let expected_full = "[device (connectable) rssi: -42, Jürgen's 日本語 Buds 🎧, (mfct data: 0x00e0 - [0, a, 1b, ff]), (mfct data: 0xffff - []), id: 1bc18fc31e3b0092]";
        assert_eq!(full.to_string(), expected_full);
        assert_eq!(format!("{full:#}"), expected_full);

        let ad_without_name = RemoteDevice {
            identifier: "0000000000000002".to_string(),
            connectable: false,
            rssi: Some(0),
            advertising_data: Some(empty_advertising_data()),
        };
        assert_eq!(
            ad_without_name.to_string(),
            "[device (non-connectable) rssi: 0, id: 0000000000000002]"
        );

        let empty_strings = RemoteDevice {
            identifier: String::new(),
            connectable: true,
            rssi: None,
            advertising_data: Some(AdvertisingData {
                name: Some(String::new()),
                ..empty_advertising_data()
            }),
        };
        assert_eq!(empty_strings.to_string(), "[device (connectable) , id: ]");
    }

    #[test]
    fn remote_device_display_sanitizes_name_and_identifier() {
        let raw_name = "Bad\r\n[INFO] spoof\t\0\x1b[31m\x7f\u{0085}\u{009b}2J\u{2028}\u{2029}\u{061c}\u{202e}x\u{202c}\u{2066}y\u{2069}";
        let raw_id = "id\n1\r\x1b[2J\u{009b}\u{202e}";
        let device = RemoteDevice {
            identifier: raw_id.to_string(),
            connectable: true,
            rssi: Some(-128),
            advertising_data: Some(AdvertisingData {
                name: Some(raw_name.to_string()),
                ..empty_advertising_data()
            }),
        };

        let formatted = device.to_string();
        assert_eq!(
            formatted,
            r"[device (connectable) rssi: -128, Bad\r\n[INFO] spoof\t\u{0}\u{1b}[31m\u{7f}\u{85}\u{9b}2J\u{2028}\u{2029}\u{61c}\u{202e}x\u{202c}\u{2066}y\u{2069}, id: id\n1\r\u{1b}[2J\u{9b}\u{202e}]"
        );
        assert!(!formatted.chars().any(is_unsafe_display_char));
        // Raw fields stay unmodified for programmatic callers.
        assert_eq!(device.advertising_data.as_ref().unwrap().name.as_deref(), Some(raw_name));
        assert_eq!(device.identifier, raw_id);

        // Trailing ESC in `name` cannot combine with characters later in the formatted record.
        let split_escape = RemoteDevice {
            identifier: "[31m".to_string(),
            connectable: false,
            rssi: None,
            advertising_data: Some(AdvertisingData {
                name: Some("tail\x1b".to_string()),
                ..empty_advertising_data()
            }),
        };
        assert_eq!(split_escape.to_string(), r"[device (non-connectable) tail\u{1b}, id: [31m]");
    }

    #[test]
    fn remote_device_display_from_fidl_preserves_raw_and_handles_max_length_payload() {
        let max_esc_name = "\x1b".repeat(fbt::MAX_DEVICE_NAME_LENGTH as usize);
        let raw_id = "0123456789\n\r\x1bdef";
        let fidl_device = fble::RemoteDevice {
            identifier: raw_id.to_string(),
            connectable: true,
            rssi: Some(Box::new(fbt::Int8 { value: 127 })),
            advertising_data: Some(Box::new(fble::AdvertisingDataDeprecated {
                name: Some(max_esc_name.clone()),
                tx_power_level: None,
                appearance: None,
                service_uuids: None,
                service_data: None,
                manufacturer_specific_data: None,
                solicited_service_uuids: None,
                uris: None,
            })),
        };
        let device = RemoteDevice::try_from(fidl_device).expect("expected successful conversion");
        assert_eq!(
            device.advertising_data.as_ref().unwrap().name.as_deref(),
            Some(max_esc_name.as_str())
        );
        assert_eq!(device.identifier, raw_id);

        let expected = format!(
            r"[device (connectable) rssi: 127, {}, id: 0123456789\n\r\u{{1b}}def]",
            r"\u{1b}".repeat(fbt::MAX_DEVICE_NAME_LENGTH as usize),
        );
        assert_eq!(device.to_string(), expected);
    }

    #[test]
    fn peer_display_clean_and_optional_fields() {
        let minimal = Peer {
            id: PeerId(1),
            name: None,
            connectable: false,
            rssi: None,
            advertising_data: None,
        };
        assert_eq!(minimal.to_string(), "[peer (non-connectable) id: 0000000000000001]");

        let full = Peer {
            id: PeerId(0x1bc18fc31e3b0092),
            name: Some("ignored".to_string()),
            connectable: true,
            rssi: Some(-70),
            advertising_data: Some(AdvertisingData {
                name: Some("Café's Watch ⌚".to_string()),
                ..empty_advertising_data()
            }),
        };
        let expected_full = "[peer (connectable) rssi: -70, Café's Watch ⌚, id: 1bc18fc31e3b0092]";
        assert_eq!(full.to_string(), expected_full);
        assert_eq!(format!("{full:#}"), expected_full);

        let ad_without_name = Peer {
            id: PeerId(2),
            name: Some("top-level\n\x1b[31m".to_string()),
            connectable: false,
            rssi: None,
            advertising_data: Some(empty_advertising_data()),
        };
        assert_eq!(ad_without_name.to_string(), "[peer (non-connectable) id: 0000000000000002]");

        let empty_name = Peer {
            id: PeerId(3),
            name: None,
            connectable: true,
            rssi: None,
            advertising_data: Some(AdvertisingData {
                name: Some(String::new()),
                ..empty_advertising_data()
            }),
        };
        assert_eq!(empty_name.to_string(), "[peer (connectable) , id: 0000000000000003]");
    }

    #[test]
    fn peer_display_sanitizes_advertising_name_and_preserves_raw_fidl_fields() {
        let raw_ad_name = "Headset\n[ERROR] fake\r\n\t\0\x07\x08\x1b]0;pwn\x07\x7f\u{0085}\u{009b}31m\u{009d}0;x\u{009c}\u{2028}\u{2029}\u{200e}\u{200f}\u{202e}txt";
        let raw_top_name = "Top\nName\x1b[0m";
        let fidl_peer = fble::Peer {
            id: Some(fbt::PeerId { value: 0xdeadbeef }),
            name: Some(raw_top_name.to_string()),
            connectable: Some(true),
            rssi: Some(-55),
            advertising_data: Some(fble::AdvertisingData {
                name: Some(raw_ad_name.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let peer = Peer::try_from(fidl_peer).expect("expected successful conversion");

        let formatted = peer.to_string();
        assert_eq!(
            formatted,
            r"[peer (connectable) rssi: -55, Headset\n[ERROR] fake\r\n\t\u{0}\u{7}\u{8}\u{1b}]0;pwn\u{7}\u{7f}\u{85}\u{9b}31m\u{9d}0;x\u{9c}\u{2028}\u{2029}\u{200e}\u{200f}\u{202e}txt, id: 00000000deadbeef]"
        );
        assert!(!formatted.chars().any(is_unsafe_display_char));
        // Raw fields stay unmodified for programmatic callers.
        assert_eq!(peer.name.as_deref(), Some(raw_top_name));
        assert_eq!(peer.advertising_data.as_ref().unwrap().name.as_deref(), Some(raw_ad_name));

        let max_nl_peer = Peer {
            id: PeerId(u64::MAX),
            name: None,
            connectable: false,
            rssi: None,
            advertising_data: Some(AdvertisingData {
                name: Some("\n".repeat(fbt::MAX_DEVICE_NAME_LENGTH as usize)),
                ..empty_advertising_data()
            }),
        };
        let expected_max = format!(
            "[peer (non-connectable) {}, id: ffffffffffffffff]",
            r"\n".repeat(fbt::MAX_DEVICE_NAME_LENGTH as usize),
        );
        assert_eq!(max_nl_peer.to_string(), expected_max);
    }

    proptest! {
        #[test]
        fn le_types_display_and_debug_never_emit_unsafe_chars(
            connectable in any::<bool>(),
            rssi in option::of(any::<i8>()),
            ad_name in option::of("(?s:.*)"),
            peer_name in option::of("(?s:.*)"),
            identifier in "(?s:.*)",
            id in any::<u64>(),
        ) {
            let ad = ad_name.map(|name| AdvertisingData { name: Some(name), ..empty_advertising_data() });
            let device = RemoteDevice {
                identifier,
                connectable,
                rssi,
                advertising_data: ad.clone(),
            };
            let peer = Peer {
                id: PeerId(id),
                name: peer_name,
                connectable,
                rssi,
                advertising_data: ad,
            };

            let device_display = device.to_string();
            let device_debug = format!("{device:?}");
            let peer_display = peer.to_string();
            let peer_debug = format!("{peer:?}");

            prop_assert!(!device_display.chars().any(is_unsafe_display_char));
            prop_assert!(!device_debug.chars().any(is_unsafe_display_char));
            prop_assert!(!peer_display.chars().any(is_unsafe_display_char));
            prop_assert!(!peer_debug.chars().any(is_unsafe_display_char));
        }
    }
}
