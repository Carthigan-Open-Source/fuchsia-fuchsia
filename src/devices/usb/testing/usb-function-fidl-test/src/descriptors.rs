// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use std::collections::{HashMap, HashSet};

pub const USB_DT_INTERFACE: u8 = fusb_descriptor::DescriptorType::Interface.into_primitive();
pub const USB_DT_ENDPOINT: u8 = fusb_descriptor::DescriptorType::Endpoint.into_primitive();
pub const USB_DT_INTERFACE_ASSOCIATION: u8 =
    fusb_descriptor::DescriptorType::InterfaceAssociation.into_primitive();
pub const USB_DT_CS_INTERFACE: u8 = fusb_descriptor::DescriptorType::CsInterface.into_primitive();
pub const USB_DT_SS_EP_COMPANION: u8 =
    fusb_descriptor::DescriptorType::SsEpCompanion.into_primitive();

pub const USB_DT_INTERFACE_LEN: usize = 9;
pub const USB_DT_ENDPOINT_LEN: usize = 7;
pub const USB_DT_AUDIO_ENDPOINT_LEN: usize = 9;
pub const USB_DT_IAD_LEN: usize = 8;
pub const USB_DT_SS_EP_COMPANION_LEN: usize = 6;
pub const USB_DT_CDC_UNION_MIN_LEN: usize = 5;
pub const USB_DT_CDC_CALL_MGMT_LEN: usize = 5;
pub const USB_DT_CDC_ETHERNET_LEN: usize = 13;
const USB_CDC_CALL_MGMT_SELF_MGMT_CAP: u8 = 0x01;
const USB_CDC_CALL_MGMT_DATA_IFACE_CAP: u8 = 0x02;
const USB_CDC_CALL_MGMT_DATA_IFACE_MASK: u8 =
    USB_CDC_CALL_MGMT_SELF_MGMT_CAP | USB_CDC_CALL_MGMT_DATA_IFACE_CAP;

pub const USB_ENDPOINT_XFERTYPE_MASK: u8 = fusb_descriptor::ENDPOINT_TYPE_MASK;
pub const USB_ENDPOINT_XFER_CONTROL: u8 = fusb_descriptor::EndpointType::Control.into_primitive();
pub const USB_ENDPOINT_XFER_ISOC: u8 = fusb_descriptor::EndpointType::Isochronous.into_primitive();
pub const USB_ENDPOINT_XFER_BULK: u8 = fusb_descriptor::EndpointType::Bulk.into_primitive();
pub const USB_ENDPOINT_XFER_INT: u8 = fusb_descriptor::EndpointType::Interrupt.into_primitive();

pub const USB_CLASS_AUDIO: u8 = fusb_descriptor::UsbClass::Audio.into_primitive();
pub const USB_CLASS_COMM: u8 = fusb_descriptor::UsbClass::Comm.into_primitive();
pub const USB_SUBCLASS_CDC_ETHERNET: u8 = fusb_descriptor::CdcSubclass::Ethernet.into_primitive();
pub const USB_CLASS_WIRELESS: u8 = fusb_descriptor::UsbClass::Wireless.into_primitive();
pub const USB_SUBCLASS_WIRELESS_MISC: u8 = fusb_descriptor::WirelessSubclass::Misc.into_primitive();
pub const USB_PROTOCOL_WIRELESS_RNDIS: u8 =
    fusb_descriptor::WirelessProtocol::MiscRndis.into_primitive();
pub const USB_CLASS_VENDOR: u8 = fusb_descriptor::UsbClass::Vendor.into_primitive();
pub const USB_SUBCLASS_ADB_FASTBOOT: u8 =
    fusb_descriptor::VendorSubclass::AdbFastboot.into_primitive();
pub const USB_PROTOCOL_ADB: u8 = fusb_descriptor::AdbFastbootProtocol::Adb.into_primitive();
pub const USB_PROTOCOL_FASTBOOT: u8 =
    fusb_descriptor::AdbFastbootProtocol::Fastboot.into_primitive();
pub const USB_SUBCLASS_VSOCK_BRIDGE: u8 =
    fusb_descriptor::VendorSubclass::VsockBridge.into_primitive();
pub const USB_PROTOCOL_VSOCK_BRIDGE: u8 =
    fusb_descriptor::VsockProtocol::VsockBridge.into_primitive();
pub const USB_SUBCLASS_ZERO: u8 = 0x00;
pub const USB_PROTOCOL_ZERO_SOURCE_SINK: u8 = 0x01;
pub const USB_PROTOCOL_ZERO_LOOPBACK: u8 = 0x02;
pub const USB_SUBCLASS_VIRTUAL_BUS_TESTER: u8 = 0xFF;
pub const USB_PROTOCOL_VIRTUAL_BUS_TESTER: u8 = 0xFF;

pub const USB_CS_INTERFACE_SUBTYPE_CALL_MGMT: u8 =
    fusb_descriptor::CdcDescriptorSubtype::CallMgmt.into_primitive();
pub const USB_CS_INTERFACE_SUBTYPE_UNION: u8 =
    fusb_descriptor::CdcDescriptorSubtype::Union.into_primitive();
pub const USB_CS_INTERFACE_SUBTYPE_ETHERNET: u8 =
    fusb_descriptor::CdcDescriptorSubtype::Ethernet.into_primitive();

pub const USB_MAX_STRING_CHARS: usize = 126;

const USB_ENDPOINT_ADDR_RESERVED_MASK: u8 = 0x70;
const USB_ENDPOINT_ATTR_RESERVED_MASK: u8 = 0xC0;
const USB_ENDPOINT_ATTR_CTRL_BULK_RESERVED_MASK: u8 =
    fusb_descriptor::SYNCHRONIZATION_TYPE_MASK | fusb_descriptor::USAGE_TYPE_MASK;
pub const USB_ENDPOINT_MPS_RESERVED_MASK: u16 = 0xE000;
pub const USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK: u16 = 0x1800;
pub const USB_ENDPOINT_MPS_TXN_PER_UFRAME_SHIFT: u32 = 11;
const USB_ENDPOINT_USAGE_TYPE_SHIFT: u32 = 4;
const USB_SS_COMP_BULK_RESERVED_MASK: u8 = 0xE0;
const USB_SS_COMP_BULK_MAX_STREAMS_MASK: u8 = 0x1F;
const USB_SS_COMP_ISOC_RESERVED_MASK: u8 = 0x7C;

pub const USB_CLASS_INTERFACE_OUT: u8 = fusb_descriptor::EndpointDirection::Out.into_primitive()
    | fusb_descriptor::RequestType::Class.into_primitive()
    | fusb_descriptor::RequestRecipient::Interface.into_primitive();
pub const USB_CLASS_INTERFACE_IN: u8 = fusb_descriptor::EndpointDirection::In.into_primitive()
    | fusb_descriptor::RequestType::Class.into_primitive()
    | fusb_descriptor::RequestRecipient::Interface.into_primitive();
pub const CDC_SEND_ENCAPSULATED_COMMAND: u8 =
    fusb_descriptor::CdcRequest::SendEncapsulatedCommand.into_primitive();
pub const CDC_GET_ENCAPSULATED_RESPONSE: u8 =
    fusb_descriptor::CdcRequest::GetEncapsulatedResponse.into_primitive();
pub const RNDIS_SET_MSG: u32 = 0x0000_0005;
pub const RNDIS_KEEPALIVE_MSG: u32 = 0x0000_0008;
pub const OID_GEN_CURRENT_PACKET_FILTER: u32 = 0x0001_010E;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEndpointDescriptor {
    pub addr: u8,
    pub bm_attributes: u8,
    pub w_max_packet_size: u16,
    pub b_interval: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedIad {
    pub first_interface: u8,
    pub interface_count: u8,
    pub function_class: u8,
    pub function_subclass: u8,
    pub function_protocol: u8,
    pub i_function: u8,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCdcUnion {
    pub enclosing_interface: u8,
    pub control_interface: u8,
    pub subordinate_interfaces: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct InterfaceAltSetting {
    pub interface_num: u8,
    pub alt_setting: u8,
    pub b_num_endpoints: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub i_interface: u8,
    pub endpoints: Vec<u8>,
    pub endpoint_descriptors: Vec<ParsedEndpointDescriptor>,
    pub offset: usize,
}

#[derive(Debug, Clone)]
pub struct ParsedUsbConfig {
    pub interfaces: Vec<InterfaceAltSetting>,
    pub endpoints_by_addr: HashMap<u8, ParsedEndpointDescriptor>,
    pub iads: Vec<ParsedIad>,
    pub cdc_unions: Vec<ParsedCdcUnion>,
    pub cdc_call_mgmt_data_interfaces: Vec<u8>,
    pub cdc_ethernet_mac_strings: Vec<u8>,
}

impl ParsedUsbConfig {
    pub fn first_interface(&self) -> u8 {
        self.interfaces
            .iter()
            .map(|i| i.interface_num)
            .min()
            .expect("No interfaces found in ParsedUsbConfig")
    }

    pub fn all_interfaces(&self) -> HashSet<u8> {
        self.interfaces.iter().map(|i| i.interface_num).collect()
    }

    pub fn all_endpoints(&self) -> HashSet<u8> {
        self.interfaces.iter().flat_map(|i| i.endpoints.iter().copied()).collect()
    }

    pub fn default_endpoints(&self) -> Vec<u8> {
        self.interfaces
            .iter()
            .filter(|i| i.alt_setting == 0)
            .flat_map(|i| i.endpoints.iter().copied())
            .collect()
    }

    pub fn alt_interfaces(&self) -> Vec<InterfaceAltSetting> {
        self.interfaces
            .iter()
            .filter(|i| i.alt_setting > 0 && !i.endpoints.is_empty())
            .cloned()
            .collect()
    }

    pub fn interface_endpoints(&self, interface_num: u8, alt_setting: u8) -> Vec<u8> {
        self.interfaces
            .iter()
            .find(|i| i.interface_num == interface_num && i.alt_setting == alt_setting)
            .map(|i| i.endpoints.clone())
            .unwrap_or_default()
    }

    pub fn interface_endpoint_descriptor(
        &self,
        interface_num: u8,
        alt_setting: u8,
        ep_addr: u8,
    ) -> Option<&ParsedEndpointDescriptor> {
        self.interfaces
            .iter()
            .find(|i| i.interface_num == interface_num && i.alt_setting == alt_setting)
            .and_then(|i| i.endpoint_descriptors.iter().find(|d| d.addr == ep_addr))
    }

    pub fn default_endpoint_descriptor(&self, ep_addr: u8) -> Option<&ParsedEndpointDescriptor> {
        self.interfaces
            .iter()
            .filter(|i| i.alt_setting == 0)
            .flat_map(|i| i.endpoint_descriptors.iter())
            .find(|d| d.addr == ep_addr)
    }

    pub fn unsupported_interface_alts(&self) -> Vec<(u8, u8)> {
        let mut pairs = Vec::new();
        let mut seen = HashSet::new();
        let mut push_unique = |pair: (u8, u8)| {
            if seen.insert(pair) {
                pairs.push(pair);
            }
        };

        let mut owned: Vec<u8> = self.all_interfaces().into_iter().collect();
        owned.sort_unstable();
        for &iface in &owned {
            let max_alt = self
                .interfaces
                .iter()
                .filter(|i| i.interface_num == iface)
                .map(|i| i.alt_setting)
                .max()
                .unwrap_or(0);
            if max_alt < u8::MAX {
                push_unique((iface, max_alt + 1));
                push_unique((iface, u8::MAX));
            }
        }

        if let (Some(&min_iface), Some(&max_iface)) = (owned.first(), owned.last()) {
            if min_iface > 0 {
                push_unique((0, 0));
            }
            if min_iface > 1 {
                push_unique((min_iface - 1, 0));
            }
            if max_iface < u8::MAX {
                push_unique((max_iface + 1, 0));
                push_unique((u8::MAX, 0));
            }
        }
        pairs
    }

    pub fn rndis_comm_interface(&self) -> Option<u8> {
        self.interfaces.iter().find_map(|i| {
            (i.class == USB_CLASS_WIRELESS
                && i.subclass == USB_SUBCLASS_WIRELESS_MISC
                && i.protocol == USB_PROTOCOL_WIRELESS_RNDIS)
                .then_some(i.interface_num)
        })
    }

    pub fn is_rndis(&self) -> bool {
        self.rndis_comm_interface().is_some()
    }

    pub fn is_cdc(&self) -> bool {
        self.interfaces
            .iter()
            .any(|i| i.class == USB_CLASS_COMM && i.subclass == USB_SUBCLASS_CDC_ETHERNET)
    }

    pub fn is_adb(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_ADB_FASTBOOT
                && i.protocol == USB_PROTOCOL_ADB
        })
    }

    pub fn is_fastboot(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_ADB_FASTBOOT
                && i.protocol == USB_PROTOCOL_FASTBOOT
        })
    }

    pub fn is_vsock(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_VSOCK_BRIDGE
                && i.protocol == USB_PROTOCOL_VSOCK_BRIDGE
        })
    }

    pub fn is_virtual_bus_tester(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_VIRTUAL_BUS_TESTER
                && i.protocol == USB_PROTOCOL_VIRTUAL_BUS_TESTER
        })
    }

    pub fn is_usb_zero_source_sink(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_ZERO
                && i.protocol == USB_PROTOCOL_ZERO_SOURCE_SINK
        })
    }

    pub fn is_usb_zero_loopback(&self) -> bool {
        self.interfaces.iter().any(|i| {
            i.class == USB_CLASS_VENDOR
                && i.subclass == USB_SUBCLASS_ZERO
                && i.protocol == USB_PROTOCOL_ZERO_LOOPBACK
        })
    }

    pub fn is_usb_zero(&self) -> bool {
        self.is_usb_zero_source_sink() || self.is_usb_zero_loopback()
    }

    pub fn is_bulk_endpoint(&self, ep_addr: u8) -> bool {
        self.endpoints_by_addr.get(&ep_addr).is_some_and(|d| {
            (d.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK) == USB_ENDPOINT_XFER_BULK
        })
    }

    pub fn is_interrupt_endpoint(&self, ep_addr: u8) -> bool {
        self.endpoints_by_addr.get(&ep_addr).is_some_and(|d| {
            (d.bm_attributes & USB_ENDPOINT_XFERTYPE_MASK) == USB_ENDPOINT_XFER_INT
        })
    }

    pub fn interrupt_endpoints(&self) -> Vec<u8> {
        let mut eps: Vec<u8> = self
            .endpoints_by_addr
            .keys()
            .copied()
            .filter(|&addr| self.is_interrupt_endpoint(addr))
            .collect();
        eps.sort_unstable();
        eps
    }

    pub fn interrupt_in_endpoints(&self) -> Vec<u8> {
        let mut eps: Vec<u8> = self
            .endpoints_by_addr
            .keys()
            .copied()
            .filter(|&addr| {
                (addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) != 0
                    && self.is_interrupt_endpoint(addr)
            })
            .collect();
        eps.sort_unstable();
        eps
    }

    /// Returns active bulk endpoints expected to pre-queue their request pool automatically upon
    /// configuration / alternate-setting activation (or RNDIS packet filter setup). Client-owned
    /// or on-demand protocols (ADB, Fastboot, virtual-bus tester) do not pre-queue requests inside
    /// the function driver, so this returns empty for them.
    pub fn expected_prequeued_endpoints(&self, active: &HashSet<u8>) -> Vec<u8> {
        if self.is_adb() || self.is_fastboot() || self.is_virtual_bus_tester() {
            return Vec::new();
        }
        let include_bulk_in = self.is_usb_zero_source_sink();
        let mut eps: Vec<u8> = active
            .iter()
            .copied()
            .filter(|&addr| {
                self.is_bulk_endpoint(addr)
                    && ((addr & fusb_descriptor::ENDPOINT_DIRECTION_MASK) == 0 || include_bulk_in)
            })
            .collect();
        eps.sort_unstable();
        eps
    }
}

pub fn validate_ss_companion_fields(
    ep_addr: u8,
    ep_bm_attributes: u8,
    ep_w_max_packet_size: u16,
    b_max_burst: u8,
    comp_bm_attributes: u8,
    w_bytes_per_interval: u16,
    context: &str,
) {
    assert!(
        b_max_burst <= 15,
        "Endpoint 0x{:02x} SuperSpeed companion bMaxBurst {} exceeds 15 ({})",
        ep_addr,
        b_max_burst,
        context
    );
    assert_eq!(
        ep_w_max_packet_size & !fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK,
        0,
        "Endpoint 0x{:02x} SuperSpeed wMaxPacketSize 0x{:04x} has reserved bits [15:11] set ({})",
        ep_addr,
        ep_w_max_packet_size,
        context
    );
    match ep_bm_attributes & USB_ENDPOINT_XFERTYPE_MASK {
        USB_ENDPOINT_XFER_BULK => {
            assert_eq!(
                comp_bm_attributes & USB_SS_COMP_BULK_RESERVED_MASK,
                0,
                "Bulk endpoint 0x{:02x} SuperSpeed companion bmAttributes 0x{:02x} has reserved bits set ({})",
                ep_addr,
                comp_bm_attributes,
                context
            );
            assert!(
                (comp_bm_attributes & USB_SS_COMP_BULK_MAX_STREAMS_MASK) <= 16,
                "Bulk endpoint 0x{:02x} SuperSpeed companion MaxStreams {} exceeds 16 ({})",
                ep_addr,
                comp_bm_attributes & USB_SS_COMP_BULK_MAX_STREAMS_MASK,
                context
            );
            assert_eq!(
                w_bytes_per_interval, 0,
                "Bulk endpoint 0x{:02x} SuperSpeed companion wBytesPerInterval {} must be 0 ({})",
                ep_addr, w_bytes_per_interval, context
            );
        }
        USB_ENDPOINT_XFER_INT => {
            assert!(
                b_max_burst <= 2,
                "Interrupt endpoint 0x{:02x} SuperSpeed companion bMaxBurst {} exceeds 2 ({})",
                ep_addr,
                b_max_burst,
                context
            );
            assert_eq!(
                comp_bm_attributes, 0,
                "Interrupt endpoint 0x{:02x} SuperSpeed companion bmAttributes 0x{:02x} must be 0 ({})",
                ep_addr, comp_bm_attributes, context
            );
            let mps_bytes = ep_w_max_packet_size;
            assert!(
                mps_bytes == 1024 || b_max_burst == 0,
                "Interrupt endpoint 0x{:02x} SuperSpeed companion bMaxBurst {} must be 0 when wMaxPacketSize {} < 1024 ({})",
                ep_addr,
                b_max_burst,
                mps_bytes,
                context
            );
            let max_bytes = (u32::from(b_max_burst) + 1) * u32::from(mps_bytes);
            assert!(
                w_bytes_per_interval > 0 && u32::from(w_bytes_per_interval) <= max_bytes,
                "Interrupt endpoint 0x{:02x} SuperSpeed companion wBytesPerInterval {} outside 1..={} (bMaxBurst={}, wMaxPacketSize={}) ({})",
                ep_addr,
                w_bytes_per_interval,
                max_bytes,
                b_max_burst,
                mps_bytes,
                context
            );
        }
        USB_ENDPOINT_XFER_ISOC => {
            assert_eq!(
                comp_bm_attributes & USB_SS_COMP_ISOC_RESERVED_MASK,
                0,
                "Isoch endpoint 0x{:02x} SuperSpeed companion bmAttributes 0x{:02x} has reserved bits set ({})",
                ep_addr,
                comp_bm_attributes,
                context
            );
            let mult = comp_bm_attributes & fusb_descriptor::SS_EP_COMP_ISOCH_MULT_MASK;
            assert!(
                mult <= 2,
                "Isoch endpoint 0x{:02x} SuperSpeed companion Mult {} exceeds 2 ({})",
                ep_addr,
                mult,
                context
            );
            let mps_bytes = ep_w_max_packet_size;
            assert!(
                mps_bytes == 1024 || (b_max_burst == 0 && mult == 0),
                "Isoch endpoint 0x{:02x} SuperSpeed companion bMaxBurst {} and Mult {} must be 0 when wMaxPacketSize {} < 1024 ({})",
                ep_addr,
                b_max_burst,
                mult,
                mps_bytes,
                context
            );
            assert!(
                b_max_burst > 0 || mult == 0,
                "Isoch endpoint 0x{:02x} SuperSpeed companion Mult {} must be 0 when bMaxBurst is 0 ({})",
                ep_addr,
                mult,
                context
            );
            if (comp_bm_attributes & fusb_descriptor::SS_EP_COMP_ISOCH_COMP_MASK) == 0 {
                let max_bytes =
                    (u32::from(mult) + 1) * (u32::from(b_max_burst) + 1) * u32::from(mps_bytes);
                assert!(
                    u32::from(w_bytes_per_interval) <= max_bytes,
                    "Isoch endpoint 0x{:02x} SuperSpeed companion wBytesPerInterval {} exceeds {} (Mult={}, bMaxBurst={}, wMaxPacketSize={}) ({})",
                    ep_addr,
                    w_bytes_per_interval,
                    max_bytes,
                    mult,
                    b_max_burst,
                    mps_bytes,
                    context
                );
            } else {
                assert_eq!(
                    mult, 0,
                    "Isoch endpoint 0x{:02x} SuperSpeed companion Mult {} must be 0 when SSP ISO is set ({})",
                    ep_addr, mult, context
                );
            }
        }
        _ => {
            assert_eq!(
                b_max_burst, 0,
                "Control endpoint 0x{:02x} SuperSpeed companion bMaxBurst {} must be 0 ({})",
                ep_addr, b_max_burst, context
            );
            assert_eq!(
                comp_bm_attributes, 0,
                "Control endpoint 0x{:02x} SuperSpeed companion bmAttributes 0x{:02x} must be 0 ({})",
                ep_addr, comp_bm_attributes, context
            );
            assert_eq!(
                w_bytes_per_interval, 0,
                "Control endpoint 0x{:02x} SuperSpeed companion wBytesPerInterval {} must be 0 ({})",
                ep_addr, w_bytes_per_interval, context
            );
        }
    }
}

pub fn parse_usb_descriptors(config_desc: &[u8]) -> ParsedUsbConfig {
    let mut interfaces: Vec<InterfaceAltSetting> = Vec::new();
    let mut endpoints_by_addr: HashMap<u8, ParsedEndpointDescriptor> = HashMap::new();
    let mut iads: Vec<ParsedIad> = Vec::new();
    let mut cdc_unions: Vec<ParsedCdcUnion> = Vec::new();
    let mut cdc_call_mgmt_data_interfaces: Vec<u8> = Vec::new();
    let mut cdc_ethernet_mac_strings: Vec<u8> = Vec::new();
    let mut endpoint_owner_interface: HashMap<u8, u8> = HashMap::new();

    let mut offset = 0;
    let mut current_interface: Option<InterfaceAltSetting> = None;
    let mut last_desc_type: Option<u8> = None;
    let mut last_endpoint: Option<ParsedEndpointDescriptor> = None;

    let flush_interface = |cur: InterfaceAltSetting, out: &mut Vec<InterfaceAltSetting>| {
        assert_eq!(
            usize::from(cur.b_num_endpoints),
            cur.endpoints.len(),
            "Interface ({}, alt {}) bNumEndpoints={} does not match actual endpoint count {}",
            cur.interface_num,
            cur.alt_setting,
            cur.b_num_endpoints,
            cur.endpoints.len()
        );
        out.push(cur);
    };

    while offset < config_desc.len() {
        assert!(
            offset.checked_add(2).is_some_and(|end| end <= config_desc.len()),
            "Truncated USB descriptor header at offset {} (total len {})",
            offset,
            config_desc.len()
        );
        let length = config_desc[offset] as usize;
        let desc_end = offset
            .checked_add(length)
            .filter(|&end| end <= config_desc.len())
            .unwrap_or_else(|| {
                panic!(
                    "Invalid USB descriptor bLength {} at offset {} (total len {})",
                    length,
                    offset,
                    config_desc.len()
                )
            });
        assert!(
            length >= 2,
            "Invalid USB descriptor bLength {} at offset {} (total len {})",
            length,
            offset,
            config_desc.len()
        );
        let record = &config_desc[offset..desc_end];
        let desc_type = record[1];
        match desc_type {
            USB_DT_INTERFACE => {
                // Interface Descriptor (USB 2.0 §9.6.5: exact 9 bytes)
                assert_eq!(
                    length, USB_DT_INTERFACE_LEN,
                    "Interface descriptor at offset {} has bLength {}, expected {}",
                    offset, length, USB_DT_INTERFACE_LEN
                );
                if let Some(prev) = current_interface.take() {
                    flush_interface(prev, &mut interfaces);
                }
                current_interface = Some(InterfaceAltSetting {
                    interface_num: record[2],
                    alt_setting: record[3],
                    b_num_endpoints: record[4],
                    class: record[5],
                    subclass: record[6],
                    protocol: record[7],
                    i_interface: record[8],
                    offset,
                    endpoints: Vec::new(),
                    endpoint_descriptors: Vec::new(),
                });
                last_endpoint = None;
            }
            USB_DT_ENDPOINT => {
                // Endpoint Descriptor (USB 2.0 §9.6.6: exact 7 bytes, or 9 for Audio class)
                let cur = current_interface.as_mut().unwrap_or_else(|| {
                    panic!(
                        "Endpoint descriptor at offset {} precedes any Interface descriptor",
                        offset
                    )
                });
                let valid_len = length == USB_DT_ENDPOINT_LEN
                    || (cur.class == USB_CLASS_AUDIO && length == USB_DT_AUDIO_ENDPOINT_LEN);
                assert!(
                    valid_len,
                    "Endpoint descriptor at offset {} has invalid bLength {} for interface class 0x{:02x}",
                    offset, length, cur.class
                );
                let ep_addr = record[2];
                let bm_attributes = record[3];
                let w_max_packet_size = u16::from_le_bytes([record[4], record[5]]);
                let b_interval = record[6];

                // USB 2.0 §9.6.6 Table 9-13 bEndpointAddress validation
                assert_eq!(
                    ep_addr & USB_ENDPOINT_ADDR_RESERVED_MASK,
                    0,
                    "Endpoint descriptor at offset {} has reserved bEndpointAddress bits set: 0x{:02x}",
                    offset,
                    ep_addr
                );
                let ep_num = ep_addr & fusb_descriptor::ENDPOINT_NUMBER_MASK;
                assert!(
                    (1..=15).contains(&ep_num),
                    "Endpoint descriptor at offset {} has invalid endpoint number {} (bEndpointAddress=0x{:02x})",
                    offset,
                    ep_num,
                    ep_addr
                );
                assert!(
                    !cur.endpoints.contains(&ep_addr),
                    "Duplicate endpoint address 0x{:02x} within interface ({}, alt {})",
                    ep_addr,
                    cur.interface_num,
                    cur.alt_setting
                );
                if let Some(&owner_iface) = endpoint_owner_interface.get(&ep_addr) {
                    assert_eq!(
                        owner_iface, cur.interface_num,
                        "Endpoint address 0x{:02x} shared across distinct interfaces {} and {}",
                        ep_addr, owner_iface, cur.interface_num
                    );
                } else {
                    endpoint_owner_interface.insert(ep_addr, cur.interface_num);
                }

                // USB 2.0 §9.6.6 Table 9-13 bmAttributes, wMaxPacketSize, and bInterval validation
                assert_eq!(
                    bm_attributes & USB_ENDPOINT_ATTR_RESERVED_MASK,
                    0,
                    "Endpoint 0x{:02x} has reserved bmAttributes bits [7:6] set: 0x{:02x}",
                    ep_addr,
                    bm_attributes
                );
                assert_eq!(
                    w_max_packet_size & USB_ENDPOINT_MPS_RESERVED_MASK,
                    0,
                    "Endpoint 0x{:02x} has reserved wMaxPacketSize bits [15:13] set: 0x{:04x}",
                    ep_addr,
                    w_max_packet_size
                );
                let xfer_type = bm_attributes & USB_ENDPOINT_XFERTYPE_MASK;
                let mps_bytes = w_max_packet_size & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK;
                let txn_per_uframe = (w_max_packet_size & USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK)
                    >> USB_ENDPOINT_MPS_TXN_PER_UFRAME_SHIFT;
                match xfer_type {
                    USB_ENDPOINT_XFER_CONTROL => {
                        assert_eq!(
                            bm_attributes & USB_ENDPOINT_ATTR_CTRL_BULK_RESERVED_MASK,
                            0,
                            "Control endpoint 0x{:02x} has reserved bmAttributes bits set: 0x{:02x}",
                            ep_addr,
                            bm_attributes
                        );
                        assert_eq!(
                            w_max_packet_size & USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK,
                            0,
                            "Control endpoint 0x{:02x} has high-bandwidth bits set: 0x{:04x}",
                            ep_addr,
                            w_max_packet_size
                        );
                        assert!(
                            matches!(mps_bytes, 8 | 16 | 32 | 64 | 512),
                            "Control endpoint 0x{:02x} has illegal wMaxPacketSize {}",
                            ep_addr,
                            w_max_packet_size
                        );
                    }
                    USB_ENDPOINT_XFER_BULK => {
                        assert_eq!(
                            bm_attributes & USB_ENDPOINT_ATTR_CTRL_BULK_RESERVED_MASK,
                            0,
                            "Bulk endpoint 0x{:02x} has reserved bmAttributes bits set: 0x{:02x}",
                            ep_addr,
                            bm_attributes
                        );
                        assert_eq!(
                            w_max_packet_size & USB_ENDPOINT_MPS_TXN_PER_UFRAME_MASK,
                            0,
                            "Bulk endpoint 0x{:02x} has reserved wMaxPacketSize bits [12:11] set: 0x{:04x}",
                            ep_addr,
                            w_max_packet_size
                        );
                        assert!(
                            matches!(w_max_packet_size, 8 | 16 | 32 | 64 | 512 | 1024),
                            "Bulk endpoint 0x{:02x} has illegal wMaxPacketSize {}",
                            ep_addr,
                            w_max_packet_size
                        );
                    }
                    USB_ENDPOINT_XFER_INT => {
                        assert_eq!(
                            bm_attributes & fusb_descriptor::SYNCHRONIZATION_TYPE_MASK,
                            0,
                            "Interrupt endpoint 0x{:02x} has reserved bmAttributes bits [3:2] set: 0x{:02x}",
                            ep_addr,
                            bm_attributes
                        );
                        assert!(
                            ((bm_attributes & fusb_descriptor::USAGE_TYPE_MASK)
                                >> USB_ENDPOINT_USAGE_TYPE_SHIFT)
                                <= 1,
                            "Interrupt endpoint 0x{:02x} has invalid usage type in bmAttributes 0x{:02x}",
                            ep_addr,
                            bm_attributes
                        );
                        assert!(
                            (1..=1024).contains(&mps_bytes),
                            "Interrupt endpoint 0x{:02x} wMaxPacketSize {} outside 1..=1024",
                            ep_addr,
                            mps_bytes
                        );
                        assert!(
                            txn_per_uframe <= 2,
                            "Interrupt endpoint 0x{:02x} wMaxPacketSize additional transactions {} exceeds 2",
                            ep_addr,
                            txn_per_uframe
                        );
                        assert!(
                            b_interval >= 1,
                            "Interrupt endpoint 0x{:02x} has illegal bInterval 0",
                            ep_addr
                        );
                    }
                    USB_ENDPOINT_XFER_ISOC => {
                        assert!(
                            ((bm_attributes & fusb_descriptor::USAGE_TYPE_MASK)
                                >> USB_ENDPOINT_USAGE_TYPE_SHIFT)
                                <= 2,
                            "Isoch endpoint 0x{:02x} has invalid usage type in bmAttributes 0x{:02x}",
                            ep_addr,
                            bm_attributes
                        );
                        assert!(
                            mps_bytes <= 1024 && txn_per_uframe <= 2,
                            "Isoch endpoint 0x{:02x} has illegal wMaxPacketSize 0x{:04x}",
                            ep_addr,
                            w_max_packet_size
                        );
                        assert!(
                            (1..=16).contains(&b_interval),
                            "Isoch endpoint 0x{:02x} has illegal bInterval {} (expected 1..=16)",
                            ep_addr,
                            b_interval
                        );
                    }
                    _ => unreachable!(),
                }

                let parsed_ep = ParsedEndpointDescriptor {
                    addr: ep_addr,
                    bm_attributes,
                    w_max_packet_size,
                    b_interval,
                };
                endpoints_by_addr.insert(ep_addr, parsed_ep.clone());
                cur.endpoints.push(ep_addr);
                cur.endpoint_descriptors.push(parsed_ep.clone());
                last_endpoint = Some(parsed_ep);
            }
            USB_DT_INTERFACE_ASSOCIATION => {
                // Interface Association Descriptor (USB 2.0 ECN: exact 8 bytes)
                assert_eq!(
                    length, USB_DT_IAD_LEN,
                    "IAD at offset {} has bLength {}, expected {}",
                    offset, length, USB_DT_IAD_LEN
                );
                if let Some(prev) = current_interface.take() {
                    flush_interface(prev, &mut interfaces);
                }
                let first_interface = record[2];
                let interface_count = record[3];
                assert!(
                    interface_count >= 2,
                    "IAD at offset {} has invalid bInterfaceCount {} (must be >= 2)",
                    offset,
                    interface_count
                );
                assert!(
                    u16::from(first_interface) + u16::from(interface_count) <= 256,
                    "IAD at offset {} interface range [{}..+{}) overflows uint8",
                    offset,
                    first_interface,
                    interface_count
                );
                iads.push(ParsedIad {
                    first_interface,
                    interface_count,
                    function_class: record[4],
                    function_subclass: record[5],
                    function_protocol: record[6],
                    i_function: record[7],
                    offset,
                });
                last_endpoint = None;
            }
            USB_DT_SS_EP_COMPANION => {
                // SuperSpeed Endpoint Companion Descriptor (USB 3.2 §9.6.7: exact 6 bytes)
                assert_eq!(
                    length, USB_DT_SS_EP_COMPANION_LEN,
                    "SuperSpeed Endpoint Companion descriptor at offset {} has bLength {}, expected {}",
                    offset, length, USB_DT_SS_EP_COMPANION_LEN
                );
                assert_eq!(
                    last_desc_type,
                    Some(USB_DT_ENDPOINT),
                    "SuperSpeed Endpoint Companion descriptor at offset {} must immediately follow an Endpoint descriptor (previous type: {:?})",
                    offset,
                    last_desc_type
                );
                let prev_ep = last_endpoint
                    .as_ref()
                    .expect("Missing preceding Endpoint descriptor for SS companion");
                let b_max_burst = record[2];
                let comp_bm_attributes = record[3];
                let w_bytes_per_interval = u16::from_le_bytes([record[4], record[5]]);
                validate_ss_companion_fields(
                    prev_ep.addr,
                    prev_ep.bm_attributes,
                    prev_ep.w_max_packet_size,
                    b_max_burst,
                    comp_bm_attributes,
                    w_bytes_per_interval,
                    "configuration descriptor",
                );
                last_endpoint = None;
            }
            USB_DT_CS_INTERFACE => {
                let cur = current_interface.as_ref().unwrap_or_else(|| {
                    panic!(
                        "CS_INTERFACE descriptor at offset {} precedes any Interface descriptor",
                        offset
                    )
                });
                assert!(
                    length >= 3,
                    "CS_INTERFACE descriptor at offset {} has bLength {} < 3",
                    offset,
                    length
                );
                let is_cdc_or_rndis = cur.class == USB_CLASS_COMM
                    || (cur.class == USB_CLASS_WIRELESS
                        && cur.subclass == USB_SUBCLASS_WIRELESS_MISC
                        && cur.protocol == USB_PROTOCOL_WIRELESS_RNDIS);
                if is_cdc_or_rndis {
                    let subtype = record[2];
                    match subtype {
                        USB_CS_INTERFACE_SUBTYPE_UNION => {
                            assert!(
                                length >= USB_DT_CDC_UNION_MIN_LEN,
                                "CDC Union descriptor at offset {} has bLength {} < {}",
                                offset,
                                length,
                                USB_DT_CDC_UNION_MIN_LEN
                            );
                            cdc_unions.push(ParsedCdcUnion {
                                enclosing_interface: cur.interface_num,
                                control_interface: record[3],
                                subordinate_interfaces: record[4..].to_vec(),
                            });
                        }
                        USB_CS_INTERFACE_SUBTYPE_CALL_MGMT => {
                            assert_eq!(
                                length, USB_DT_CDC_CALL_MGMT_LEN,
                                "CDC Call Management descriptor at offset {} has bLength {}, expected {}",
                                offset, length, USB_DT_CDC_CALL_MGMT_LEN
                            );
                            // CDC PSTN 1.2 §5.3.1 Table 3: bit D1 (data interface) applies only when
                            // bit D0 (device handles call management itself) is set.
                            if (record[3] & USB_CDC_CALL_MGMT_DATA_IFACE_MASK)
                                == USB_CDC_CALL_MGMT_DATA_IFACE_MASK
                            {
                                cdc_call_mgmt_data_interfaces.push(record[4]);
                            }
                        }
                        USB_CS_INTERFACE_SUBTYPE_ETHERNET => {
                            assert_eq!(
                                length, USB_DT_CDC_ETHERNET_LEN,
                                "CDC Ethernet descriptor at offset {} has bLength {}, expected {}",
                                offset, length, USB_DT_CDC_ETHERNET_LEN
                            );
                            cdc_ethernet_mac_strings.push(record[3]);
                        }
                        _ => {}
                    }
                }
                last_endpoint = None;
            }
            _ => {
                last_endpoint = None;
            }
        }
        last_desc_type = Some(desc_type);
        offset = desc_end;
    }

    if let Some(cur) = current_interface {
        flush_interface(cur, &mut interfaces);
    }

    assert!(!interfaces.is_empty(), "No Interface descriptors found in configuration descriptor");

    // Verify no duplicate (bInterfaceNumber, bAlternateSetting) pairs and contiguous 0..N
    // alternate settings for every bInterfaceNumber.
    let mut alts_by_iface: HashMap<u8, Vec<u8>> = HashMap::new();
    let mut seen_iface_alts: HashSet<(u8, u8)> = HashSet::new();
    for iface in &interfaces {
        assert!(
            seen_iface_alts.insert((iface.interface_num, iface.alt_setting)),
            "Duplicate (bInterfaceNumber={}, bAlternateSetting={}) descriptor",
            iface.interface_num,
            iface.alt_setting
        );
        alts_by_iface.entry(iface.interface_num).or_default().push(iface.alt_setting);
    }
    for (iface_num, mut alts) in alts_by_iface {
        alts.sort_unstable();
        let expected: Vec<u8> = (0..alts.len()).map(|i| i as u8).collect();
        assert_eq!(
            alts, expected,
            "Interface {} alternate settings {:?} must start at 0 and be contiguous {:?}",
            iface_num, alts, expected
        );
    }

    // Verify IADs claim disjoint interface ranges declared contiguously immediately after the IAD
    // (USB 2.0 IAD ECN §9.6.4).
    let mut claimed_iad_ifaces: HashSet<u8> = HashSet::new();
    for iad in &iads {
        let start = u16::from(iad.first_interface);
        let end = start + u16::from(iad.interface_count);
        let in_range = |num: u8| -> bool {
            let n = u16::from(num);
            n >= start && n < end
        };
        for iface_num in start..end {
            let iface_num = iface_num as u8;
            assert!(
                claimed_iad_ifaces.insert(iface_num),
                "IAD at offset {} overlaps interface {} already claimed by another IAD",
                iad.offset,
                iface_num
            );
            assert!(
                !interfaces.iter().any(|i| i.interface_num == iface_num && i.offset < iad.offset),
                "IAD at offset {} references interface {} declared before the IAD",
                iad.offset,
                iface_num
            );
        }
        let mut found_in_block: HashSet<u8> = HashSet::new();
        let mut seen_trailing_unrelated = false;
        for iface in interfaces.iter().filter(|i| i.offset > iad.offset) {
            if in_range(iface.interface_num) {
                assert!(
                    !seen_trailing_unrelated,
                    "IAD at offset {} has associated interface {} interleaved with unrelated interfaces",
                    iad.offset, iface.interface_num
                );
                found_in_block.insert(iface.interface_num);
            } else {
                seen_trailing_unrelated = true;
            }
        }
        for iface_num in start..end {
            let iface_num = iface_num as u8;
            assert!(
                found_in_block.contains(&iface_num),
                "IAD at offset {} references interface {} not declared contiguously after the IAD",
                iad.offset,
                iface_num
            );
        }
    }

    ParsedUsbConfig {
        interfaces,
        endpoints_by_addr,
        iads,
        cdc_unions,
        cdc_call_mgmt_data_interfaces,
        cdc_ethernet_mac_strings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface_desc(
        iface_num: u8,
        alt: u8,
        num_eps: u8,
        class: u8,
        subclass: u8,
        protocol: u8,
        i_interface: u8,
    ) -> [u8; 9] {
        [9, USB_DT_INTERFACE, iface_num, alt, num_eps, class, subclass, protocol, i_interface]
    }

    fn ep_desc(addr: u8, attrs: u8, mps: u16, interval: u8) -> [u8; 7] {
        let [mps_lo, mps_hi] = mps.to_le_bytes();
        [7, USB_DT_ENDPOINT, addr, attrs, mps_lo, mps_hi, interval]
    }

    fn iad_desc(
        first_iface: u8,
        count: u8,
        class: u8,
        subclass: u8,
        protocol: u8,
        i_function: u8,
    ) -> [u8; 8] {
        [8, USB_DT_INTERFACE_ASSOCIATION, first_iface, count, class, subclass, protocol, i_function]
    }

    fn ss_comp_desc(max_burst: u8, attrs: u8, bytes_per_interval: u16) -> [u8; 6] {
        let [bpi_lo, bpi_hi] = bytes_per_interval.to_le_bytes();
        [6, USB_DT_SS_EP_COMPANION, max_burst, attrs, bpi_lo, bpi_hi]
    }

    #[fuchsia::test]
    fn parse_valid_cdc_with_iad_cs_interfaces_and_ss_companions() {
        let mut desc = Vec::new();
        // IAD associating interfaces 2 and 3
        desc.extend_from_slice(&iad_desc(2, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 5));
        // Interface 2 (alt 0): CDC Comm with 1 interrupt IN ep + SS companion
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            1,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            4,
        ));
        // CDC Union (len 5): control=2, subordinate=3
        desc.extend_from_slice(&[5, USB_DT_CS_INTERFACE, USB_CS_INTERFACE_SUBTYPE_UNION, 2, 3]);
        // CDC Call Mgmt (len 5): caps=0x03 (D0|D1), data_iface=3
        desc.extend_from_slice(&[
            USB_DT_CDC_CALL_MGMT_LEN as u8,
            USB_DT_CS_INTERFACE,
            USB_CS_INTERFACE_SUBTYPE_CALL_MGMT,
            0x03,
            3,
        ]);
        // CDC Ethernet (len 13): iMACAddress=6
        desc.extend_from_slice(&[
            13,
            USB_DT_CS_INTERFACE,
            USB_CS_INTERFACE_SUBTYPE_ETHERNET,
            6,
            0,
            0,
            0,
            0,
            0xEA,
            0x05,
            0,
            0,
            0,
        ]);
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 16, 8));
        desc.extend_from_slice(&ss_comp_desc(0, 0, 16));
        // Interface 3 (alt 0): 0 endpoints
        desc.extend_from_slice(&iface_desc(3, 0, 0, 0x0A, 0, 0, 0));
        // Interface 3 (alt 1): 2 bulk endpoints + SS companions
        desc.extend_from_slice(&iface_desc(3, 1, 2, 0x0A, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x02, USB_ENDPOINT_XFER_BULK, 512, 0));
        desc.extend_from_slice(&ss_comp_desc(15, 0, 0));
        desc.extend_from_slice(&ep_desc(0x84, USB_ENDPOINT_XFER_BULK, 1024, 0));
        desc.extend_from_slice(&ss_comp_desc(15, 0, 0));

        let parsed = parse_usb_descriptors(&desc);
        assert_eq!(parsed.first_interface(), 2);
        assert!(parsed.is_cdc());
        assert_eq!(parsed.interrupt_endpoints(), vec![0x83]);
        assert_eq!(parsed.default_endpoints(), vec![0x83]);
        assert_eq!(parsed.alt_interfaces().len(), 1);
        assert_eq!(
            parsed.iads,
            vec![ParsedIad {
                first_interface: 2,
                interface_count: 2,
                function_class: USB_CLASS_COMM,
                function_subclass: USB_SUBCLASS_CDC_ETHERNET,
                function_protocol: 0,
                i_function: 5,
                offset: 0,
            }]
        );
        assert_eq!(
            parsed.cdc_unions,
            vec![ParsedCdcUnion {
                enclosing_interface: 2,
                control_interface: 2,
                subordinate_interfaces: vec![3],
            }]
        );
        assert_eq!(parsed.cdc_call_mgmt_data_interfaces, vec![3]);
        assert_eq!(parsed.cdc_ethernet_mac_strings, vec![6]);
        assert_eq!(
            parsed.endpoints_by_addr.get(&0x83),
            Some(&ParsedEndpointDescriptor {
                addr: 0x83,
                bm_attributes: USB_ENDPOINT_XFER_INT,
                w_max_packet_size: 16,
                b_interval: 8,
            })
        );
        assert_eq!(
            parsed.unsupported_interface_alts(),
            vec![(2, 1), (2, 255), (3, 2), (3, 255), (0, 0), (1, 0), (4, 0), (255, 0)]
        );
    }

    #[fuchsia::test]
    fn parse_valid_audio_nine_byte_endpoint_descriptor() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_AUDIO, 0x02, 0, 0));
        // 9-byte Audio class endpoint descriptor (isochronous)
        desc.extend_from_slice(&[
            9,
            USB_DT_ENDPOINT,
            0x83,
            USB_ENDPOINT_XFER_ISOC,
            0x00,
            0x01,
            1,
            0,
            0,
        ]);
        let parsed = parse_usb_descriptors(&desc);
        assert_eq!(parsed.interfaces.len(), 1);
        assert_eq!(parsed.interfaces[0].endpoints, vec![0x83]);
    }

    #[fuchsia::test]
    fn parse_valid_ss_interrupt_bytes_per_interval_less_than_max_packet_size() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 64, 1));
        // USB 3.2 §9.6.7 Table 9-26 permits 0 < wBytesPerInterval < wMaxPacketSize.
        desc.extend_from_slice(&ss_comp_desc(0, 0, 8));
        let parsed = parse_usb_descriptors(&desc);
        assert_eq!(parsed.interrupt_endpoints(), vec![0x83]);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "wBytesPerInterval 0 outside 1..=64")]
    fn parse_rejects_ss_interrupt_zero_bytes_per_interval() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 64, 1));
        desc.extend_from_slice(&ss_comp_desc(0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "wBytesPerInterval 2049 outside 1..=2048")]
    fn parse_rejects_ss_interrupt_bytes_per_interval_exceeding_burst_max() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 1024, 1));
        // bMaxBurst=1 -> max = (1 + 1) * 1024 = 2048; 2049 must be rejected.
        desc.extend_from_slice(&ss_comp_desc(1, 0, 2049));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "bMaxBurst 3 exceeds 2")]
    fn parse_rejects_ss_interrupt_b_max_burst_exceeding_2() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(3, 0, 1024));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "must be 0 when wMaxPacketSize 64 < 1024")]
    fn parse_rejects_ss_interrupt_nonzero_burst_when_mps_lt_1024() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 64, 1));
        desc.extend_from_slice(&ss_comp_desc(1, 0, 64));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test]
    fn parse_valid_ss_isoch_bytes_per_interval_and_ssp_iso() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 2, USB_CLASS_VENDOR, 0, 0, 0));
        // Mult=2, bMaxBurst=1, wMaxPacketSize=1024 -> max = 3 * 2 * 1024 = 6144.
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_ISOC, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(1, 2, 6144));
        // SSP ISO (bit 7) set requires Mult=0 and defers bytes-per-interval sizing to the SSP companion.
        desc.extend_from_slice(&ep_desc(0x02, USB_ENDPOINT_XFER_ISOC, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(1, fusb_descriptor::SS_EP_COMP_ISOCH_COMP_MASK, 8192));
        let parsed = parse_usb_descriptors(&desc);
        assert_eq!(parsed.all_endpoints().len(), 2);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Mult 1 must be 0 when SSP ISO is set")]
    fn parse_rejects_ss_isoch_nonzero_mult_with_ssp_iso() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_ISOC, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(
            1,
            fusb_descriptor::SS_EP_COMP_ISOCH_COMP_MASK | 1,
            0,
        ));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Mult 1 must be 0 when bMaxBurst is 0")]
    fn parse_rejects_ss_isoch_nonzero_mult_when_burst_zero() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_ISOC, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(0, 1, 2048));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "must be 0 when wMaxPacketSize 512 < 1024")]
    fn parse_rejects_ss_isoch_nonzero_burst_when_mps_lt_1024() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_ISOC, 512, 1));
        desc.extend_from_slice(&ss_comp_desc(1, 0, 512));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "wBytesPerInterval 4097 exceeds 4096")]
    fn parse_rejects_ss_isoch_bytes_per_interval_exceeding_mult_burst_max() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        // Mult=1, bMaxBurst=1, wMaxPacketSize=1024 -> max = 2 * 2 * 1024 = 4096.
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_ISOC, 1024, 1));
        desc.extend_from_slice(&ss_comp_desc(1, 1, 4097));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "bNumEndpoints")]
    fn parse_rejects_mismatched_b_num_endpoints() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 2, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "contiguous")]
    fn parse_rejects_non_contiguous_alt_settings() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(2, 2, 0, USB_CLASS_VENDOR, 0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Duplicate (bInterfaceNumber=2, bAlternateSetting=0)")]
    fn parse_rejects_duplicate_interface_alt() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Duplicate endpoint address")]
    fn parse_rejects_duplicate_endpoints_in_same_interface() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 2, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "shared across distinct interfaces")]
    fn parse_rejects_duplicate_endpoints_across_distinct_interfaces() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        desc.extend_from_slice(&iface_desc(3, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "illegal wMaxPacketSize")]
    fn parse_rejects_bad_bulk_max_packet_size() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 100, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "illegal bInterval 0")]
    fn parse_rejects_zero_interval_on_interrupt_endpoint() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_INT, 64, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "bInterfaceCount")]
    fn parse_rejects_iad_with_interface_count_lt_2() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iad_desc(2, 1, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            0,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            0,
        ));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "not declared contiguously after the IAD")]
    fn parse_rejects_iad_referencing_missing_interface() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iad_desc(2, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            0,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            0,
        ));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "must immediately follow an Endpoint descriptor")]
    fn parse_rejects_orphan_ss_companion_descriptor() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&ss_comp_desc(0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "invalid bLength 9")]
    fn parse_rejects_nine_byte_endpoint_for_non_audio_interface() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(2, 0, 1, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&[
            9,
            USB_DT_ENDPOINT,
            0x83,
            USB_ENDPOINT_XFER_BULK,
            0x00,
            0x02,
            0,
            0,
            0,
        ]);
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "precedes any Interface descriptor")]
    fn parse_rejects_endpoint_orphaned_after_iad() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(0, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iad_desc(1, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&ep_desc(0x83, USB_ENDPOINT_XFER_BULK, 512, 0));
        desc.extend_from_slice(&iface_desc(1, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test]
    fn unsupported_interface_alts_skips_u8_max_when_all_alts_defined() {
        let mut desc = Vec::new();
        for alt in 0..=u8::MAX {
            desc.extend_from_slice(&iface_desc(0, alt, 0, USB_CLASS_VENDOR, 0, 0, 0));
        }
        let parsed = parse_usb_descriptors(&desc);
        assert_eq!(parsed.unsupported_interface_alts(), vec![(1, 0), (u8::MAX, 0)]);
    }

    #[fuchsia::test]
    fn parse_ignores_cdc_call_mgmt_data_interface_when_capabilities_zero() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            0,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            0,
        ));
        desc.extend_from_slice(&[
            USB_DT_CDC_CALL_MGMT_LEN as u8,
            USB_DT_CS_INTERFACE,
            USB_CS_INTERFACE_SUBTYPE_CALL_MGMT,
            0,
            0,
        ]);
        let parsed = parse_usb_descriptors(&desc);
        assert!(parsed.cdc_call_mgmt_data_interfaces.is_empty());
    }

    #[fuchsia::test]
    fn parse_ignores_cdc_call_mgmt_data_interface_when_d1_clear() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            0,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            0,
        ));
        desc.extend_from_slice(&[
            USB_DT_CDC_CALL_MGMT_LEN as u8,
            USB_DT_CS_INTERFACE,
            USB_CS_INTERFACE_SUBTYPE_CALL_MGMT,
            0x01,
            9,
        ]);
        let parsed = parse_usb_descriptors(&desc);
        assert!(parsed.cdc_call_mgmt_data_interfaces.is_empty());
    }

    #[fuchsia::test]
    fn parse_ignores_cdc_call_mgmt_data_interface_when_d0_clear() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iface_desc(
            2,
            0,
            0,
            USB_CLASS_COMM,
            USB_SUBCLASS_CDC_ETHERNET,
            0,
            0,
        ));
        desc.extend_from_slice(&[
            USB_DT_CDC_CALL_MGMT_LEN as u8,
            USB_DT_CS_INTERFACE,
            USB_CS_INTERFACE_SUBTYPE_CALL_MGMT,
            0x02,
            9,
        ]);
        let parsed = parse_usb_descriptors(&desc);
        assert!(parsed.cdc_call_mgmt_data_interfaces.is_empty());
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "bMaxBurst 1 must be 0")]
    fn parse_rejects_ss_control_nonzero_max_burst() {
        validate_ss_companion_fields(0, USB_ENDPOINT_XFER_CONTROL, 64, 1, 0, 0, "unit test");
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "reserved bits [15:11] set")]
    fn parse_rejects_ss_interrupt_nonzero_reserved_mps_bits() {
        validate_ss_companion_fields(
            0x81,
            USB_ENDPOINT_XFER_INT,
            0x0800 | 1024,
            0,
            0,
            1024,
            "unit test",
        );
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "reserved bits [15:11] set")]
    fn parse_rejects_ss_isoc_nonzero_reserved_mps_bits() {
        validate_ss_companion_fields(
            0x82,
            USB_ENDPOINT_XFER_ISOC,
            0x0800 | 1024,
            0,
            0,
            1024,
            "unit test",
        );
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "interleaved with unrelated interfaces")]
    fn parse_rejects_iad_interleaved_with_unrelated_interface() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iad_desc(1, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&iface_desc(1, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(9, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "overlaps interface 2")]
    fn parse_rejects_overlapping_iads() {
        let mut desc = Vec::new();
        desc.extend_from_slice(&iad_desc(1, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&iface_desc(1, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iface_desc(2, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        desc.extend_from_slice(&iad_desc(2, 2, USB_CLASS_COMM, USB_SUBCLASS_CDC_ETHERNET, 0, 0));
        desc.extend_from_slice(&iface_desc(3, 0, 0, USB_CLASS_VENDOR, 0, 0, 0));
        let _ = parse_usb_descriptors(&desc);
    }
}
