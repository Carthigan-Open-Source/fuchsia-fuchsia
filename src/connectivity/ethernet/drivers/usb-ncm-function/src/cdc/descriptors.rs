// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::protocol::UsbCdcSpeedChangeNotification;
use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use fidl_fuchsia_hardware_usb_function as fusb_function;
use std::time::Duration;
use usb::descriptors::{
    EndpointDescriptor, EndpointDescriptorBuilder, InterfaceAssocDescriptor,
    InterfaceAssocDescriptorBuilder, InterfaceDescriptor, InterfaceDescriptorBuilder,
};
use usb::{
    AlternateSetting, EndpointAddress, InterfaceNumber, MaxPacketSize, PollingInterval,
    StringDescriptorIndex,
};
use zerocopy::byteorder::little_endian::{U16, U32};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Minimum untagged Ethernet header size (`6` B dst + `6` B src + `2` B ethertype).
pub const MIN_ETHERNET_FRAME_SIZE: u16 = 6 + 6 + 2;

/// Standard untagged Ethernet frame size (`14` B header + `1500` B payload).
pub const MAX_ETHERNET_FRAME_SIZE: u16 = MIN_ETHERNET_FRAME_SIZE + 1500;

/// Interrupt IN max packet size (`16` B), sized to the largest CDC NCM notification
/// (`CONNECTION_SPEED_CHANGE`, matching `usb-cdc-function` and Linux `f_ncm`) so controllers
/// with dedicated 16-byte interrupt IN FIFOs (e.g. `dwc2` in 3-function composite configs) do
/// not consume a 512-byte bulk IN FIFO.
pub const USB_INTR_MAX_PACKET_SIZE: MaxPacketSize =
    MaxPacketSize::new(size_of::<UsbCdcSpeedChangeNotification>() as u16).unwrap();

/// Interrupt IN polling interval (16 ms = 128 High-Speed microframes, `bInterval = 8`), matching
/// `usb-cdc-function` since link notifications only fire on configuration or
/// alternate-setting transitions.
const USB_INTR_INTERVAL: PollingInterval =
    PollingInterval::from_hs_duration(Duration::from_millis(16)).unwrap();

/// CDC NCM 1.0 Table 5-2 bit 0: `SetEthernetPacketFilter` supported.
const USB_CDC_NCM_CAP_SET_ETHERNET_PACKET_FILTER: u8 = 1 << 0;

/// CDC NCM 1.0 Table 5-2 bit 5: 8-byte `GetNtbInputSize` and `SetNtbInputSize` supported.
const USB_CDC_NCM_CAP_NTB_INPUT_SIZE_8BYTE: u8 = 1 << 5;

/// CDC specification version 1.10 in BCD (`bcdCDC`).
const USB_CDC_VERSION_1_10: u16 = 0x0110;
/// CDC NCM specification version 1.00 in BCD (`bcdNcmVersion`).
const USB_CDC_NCM_VERSION_1_00: u16 = 0x0100;

/// USB CDC protocol code for no class-specific protocol.
const USB_CDC_PROTOCOL_NONE: u8 = 0x00;
/// USB CDC Data interface protocol code for Network Transfer Block (NTB).
const USB_CDC_PROTOCOL_NTB: u8 = 0x01;

/// CDC Header Functional Descriptor (5 bytes, CDC 1.2 Table 15).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
struct CdcHeaderDescriptor {
    /// 8-bit descriptor length in bytes (`bFunctionLength`).
    function_length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit functional descriptor subtype (`bDescriptorSubType`).
    descriptor_subtype: u8,
    /// 16-bit BCD CDC specification release (`bcdCDC`, 0x0110 = 1.10).
    cdc_version: U16,
}

/// CDC Union Functional Descriptor (5 bytes, CDC 1.2 Table 16).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
struct CdcUnionDescriptor {
    /// 8-bit descriptor length in bytes (`bFunctionLength`).
    function_length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit functional descriptor subtype (`bDescriptorSubType`).
    descriptor_subtype: u8,
    /// 8-bit communications interface number (`bControlInterface`).
    control_interface: InterfaceNumber,
    /// 8-bit first subordinate data interface number (`bSubordinateInterface0`).
    subordinate_interface0: InterfaceNumber,
}

/// CDC Ethernet Networking Functional Descriptor (13 bytes, CDC ECM 1.2 Table 3).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
struct CdcEthernetDescriptor {
    /// 8-bit descriptor length in bytes (`bFunctionLength`).
    function_length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit functional descriptor subtype (`bDescriptorSubType`).
    descriptor_subtype: u8,
    /// 8-bit MAC address string descriptor index (`iMACAddress`).
    mac_address_str_idx: StringDescriptorIndex,
    /// 32-bit supported Ethernet statistics bitmask (`bmEthernetStatistics`).
    ethernet_statistics: U32,
    /// 16-bit maximum Ethernet segment size in bytes (`wMaxSegmentSize`).
    max_segment_size: U16,
    /// 16-bit number of multicast filters (`wNumberMCFilters`).
    number_mc_filters: U16,
    /// 8-bit number of wake-up pattern filters (`bNumberPowerFilters`).
    number_power_filters: u8,
}

/// CDC NCM Functional Descriptor (6 bytes, CDC NCM 1.0 Table 5-2).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
struct CdcNcmDescriptor {
    /// 8-bit descriptor length in bytes (`bFunctionLength`).
    function_length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit functional descriptor subtype (`bDescriptorSubType`).
    descriptor_subtype: u8,
    /// 16-bit BCD NCM specification release (`bcdNcmVersion`, 0x0100 = 1.00).
    ncm_version: U16,
    /// 8-bit supported NCM request capabilities bitmask (`bmNetworkCapabilities`).
    network_capabilities: u8,
}

/// Complete 85-byte USB CDC-NCM descriptor bundle (with leading 8-byte IAD).
#[repr(C)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, IntoBytes, Immutable, KnownLayout, Unaligned)]
struct NcmDescriptorBundle {
    iad: InterfaceAssocDescriptor,
    comm_if: InterfaceDescriptor,
    cdc_header: CdcHeaderDescriptor,
    cdc_union: CdcUnionDescriptor,
    cdc_ethernet: CdcEthernetDescriptor,
    cdc_ncm: CdcNcmDescriptor,
    int_ep: EndpointDescriptor,
    data_if_alt0: InterfaceDescriptor,
    data_if_alt1: InterfaceDescriptor,
    bulk_out_ep: EndpointDescriptor,
    bulk_in_ep: EndpointDescriptor,
}

/// Builder for the 85-byte USB CDC-NCM descriptor bundle.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DescriptorBuilder {
    /// Communications class interface number (`bFirstInterface` / `bControlInterface`).
    pub comm_intf: InterfaceNumber,
    /// CDC Data class interface number (`bSubordinateInterface0`).
    pub data_intf: InterfaceNumber,
    /// Interrupt IN endpoint address (`bEndpointAddress`).
    pub int_ep_addr: EndpointAddress,
    /// Bulk OUT endpoint address (`bEndpointAddress`).
    pub bulk_out_ep_addr: EndpointAddress,
    /// Bulk IN endpoint address (`bEndpointAddress`).
    pub bulk_in_ep_addr: EndpointAddress,
    /// String descriptor index for the Ethernet MAC address (`iMACAddress`).
    pub mac_str_idx: StringDescriptorIndex,
}

impl DescriptorBuilder {
    /// Number of USB interfaces in a CDC-NCM function (Communications + Data).
    pub const INTERFACE_COUNT: u8 = 2;

    /// Builds the 85-byte USB CDC-NCM descriptor bundle with dynamically allocated resource IDs.
    ///
    /// # Panics
    ///
    /// Panics if `self.data_intf` is not immediately contiguous after `self.comm_intf`
    /// (`self.comm_intf.checked_next() != Some(self.data_intf)`), as required by USB IAD.
    pub fn build(self) -> Vec<u8> {
        let Self {
            comm_intf,
            data_intf,
            int_ep_addr,
            bulk_out_ep_addr,
            bulk_in_ep_addr,
            mac_str_idx,
        } = self;
        assert_eq!(
            comm_intf.checked_next(),
            Some(data_intf),
            "USB IAD requires contiguous interface numbers",
        );
        let bundle = NcmDescriptorBundle {
            iad: InterfaceAssocDescriptorBuilder {
                first_interface: comm_intf,
                interface_count: Self::INTERFACE_COUNT,
                function_class: fusb_descriptor::UsbClass::Comm,
                function_subclass: fusb_descriptor::CdcSubclass::NetworkCtrl.into_primitive(),
                function_protocol: USB_CDC_PROTOCOL_NONE,
                function_str_idx: StringDescriptorIndex::NONE,
            }
            .build(),
            comm_if: InterfaceDescriptorBuilder {
                interface_number: comm_intf,
                alternate_setting: AlternateSetting::DEFAULT,
                num_endpoints: 1,
                interface_class: fusb_descriptor::UsbClass::Comm,
                interface_subclass: fusb_descriptor::CdcSubclass::NetworkCtrl.into_primitive(),
                interface_protocol: USB_CDC_PROTOCOL_NONE,
                interface_str_idx: StringDescriptorIndex::NONE,
            }
            .build(),
            cdc_header: CdcHeaderDescriptor {
                function_length: const { size_of::<CdcHeaderDescriptor>() as u8 },
                descriptor_type: fusb_descriptor::DescriptorType::CsInterface.into_primitive(),
                descriptor_subtype: fusb_descriptor::CdcDescriptorSubtype::Header.into_primitive(),
                cdc_version: U16::new(USB_CDC_VERSION_1_10),
            },
            cdc_union: CdcUnionDescriptor {
                function_length: const { size_of::<CdcUnionDescriptor>() as u8 },
                descriptor_type: fusb_descriptor::DescriptorType::CsInterface.into_primitive(),
                descriptor_subtype: fusb_descriptor::CdcDescriptorSubtype::Union.into_primitive(),
                control_interface: comm_intf,
                subordinate_interface0: data_intf,
            },
            cdc_ethernet: CdcEthernetDescriptor {
                function_length: const { size_of::<CdcEthernetDescriptor>() as u8 },
                descriptor_type: fusb_descriptor::DescriptorType::CsInterface.into_primitive(),
                descriptor_subtype: fusb_descriptor::CdcDescriptorSubtype::Ethernet
                    .into_primitive(),
                mac_address_str_idx: mac_str_idx,
                ethernet_statistics: U32::ZERO,
                max_segment_size: U16::new(MAX_ETHERNET_FRAME_SIZE),
                number_mc_filters: U16::ZERO,
                number_power_filters: 0,
            },
            cdc_ncm: CdcNcmDescriptor {
                function_length: const { size_of::<CdcNcmDescriptor>() as u8 },
                descriptor_type: fusb_descriptor::DescriptorType::CsInterface.into_primitive(),
                descriptor_subtype: fusb_descriptor::CdcDescriptorSubtype::Ncm.into_primitive(),
                ncm_version: U16::new(USB_CDC_NCM_VERSION_1_00),
                network_capabilities: USB_CDC_NCM_CAP_SET_ETHERNET_PACKET_FILTER
                    | USB_CDC_NCM_CAP_NTB_INPUT_SIZE_8BYTE,
            },
            int_ep: EndpointDescriptorBuilder {
                endpoint_address: int_ep_addr,
                transfer_type: fusb_descriptor::EndpointType::Interrupt,
                max_packet_size: USB_INTR_MAX_PACKET_SIZE,
                interval: USB_INTR_INTERVAL,
            }
            .build(),
            data_if_alt0: InterfaceDescriptorBuilder {
                interface_number: data_intf,
                alternate_setting: AlternateSetting::DEFAULT,
                num_endpoints: 0,
                interface_class: fusb_descriptor::UsbClass::Cdc,
                interface_subclass: 0x00,
                interface_protocol: USB_CDC_PROTOCOL_NTB,
                interface_str_idx: StringDescriptorIndex::NONE,
            }
            .build(),
            data_if_alt1: InterfaceDescriptorBuilder {
                interface_number: data_intf,
                alternate_setting: AlternateSetting::new(1),
                num_endpoints: 2,
                interface_class: fusb_descriptor::UsbClass::Cdc,
                interface_subclass: 0x00,
                interface_protocol: USB_CDC_PROTOCOL_NTB,
                interface_str_idx: StringDescriptorIndex::NONE,
            }
            .build(),
            // TODO(https://fxbug.dev/550482896): Select bulk max packet size and per-speed
            // descriptors dynamically once `usb-peripheral` supports multi-speed / USB 3.0
            // descriptors.
            bulk_out_ep: EndpointDescriptorBuilder {
                endpoint_address: bulk_out_ep_addr,
                transfer_type: fusb_descriptor::EndpointType::Bulk,
                max_packet_size: MaxPacketSize::HIGH_SPEED_BULK,
                interval: PollingInterval::UNUSED,
            }
            .build(),
            bulk_in_ep: EndpointDescriptorBuilder {
                endpoint_address: bulk_in_ep_addr,
                transfer_type: fusb_descriptor::EndpointType::Bulk,
                max_packet_size: MaxPacketSize::HIGH_SPEED_BULK,
                interval: PollingInterval::UNUSED,
            }
            .build(),
        };
        bundle.as_bytes().to_vec()
    }
}

/// Returns the USB 2.0 High-Speed Interrupt IN `EndpointConfiguration` (without a SuperSpeed
/// companion descriptor).
pub fn int_endpoint_config() -> fusb_function::EndpointConfiguration {
    fusb_function::EndpointConfiguration {
        descriptor: Some(fusb_function::EndpointDescriptor {
            bm_attributes: fusb_descriptor::EndpointType::Interrupt.into_primitive(),
            w_max_packet_size: USB_INTR_MAX_PACKET_SIZE.get(),
            b_interval: USB_INTR_INTERVAL.get(),
        }),
        super_speed_companion: None,
        ..Default::default()
    }
}

/// Returns the USB 2.0 High-Speed Bulk IN/OUT `EndpointConfiguration` (without a SuperSpeed
/// companion descriptor).
pub fn bulk_endpoint_config() -> fusb_function::EndpointConfiguration {
    fusb_function::EndpointConfiguration {
        descriptor: Some(fusb_function::EndpointDescriptor {
            bm_attributes: fusb_descriptor::EndpointType::Bulk.into_primitive(),
            w_max_packet_size: MaxPacketSize::HIGH_SPEED_BULK.get(),
            b_interval: PollingInterval::UNUSED.get(),
        }),
        super_speed_companion: None,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usb::EndpointNumber;
    use usb::descriptors::{
        RawEndpointDescriptor, RawInterfaceAssocDescriptor, RawInterfaceDescriptor,
    };

    #[repr(C)]
    #[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
    struct RawNcmDescriptorBundle {
        iad: RawInterfaceAssocDescriptor,
        comm_if: RawInterfaceDescriptor,
        cdc_header: CdcHeaderDescriptor,
        cdc_union: CdcUnionDescriptor,
        cdc_ethernet: CdcEthernetDescriptor,
        cdc_ncm: CdcNcmDescriptor,
        int_ep: RawEndpointDescriptor,
        data_if_alt0: RawInterfaceDescriptor,
        data_if_alt1: RawInterfaceDescriptor,
        bulk_out_ep: RawEndpointDescriptor,
        bulk_in_ep: RawEndpointDescriptor,
    }

    const TEST_INT_EP: EndpointAddress = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());
    const TEST_BULK_OUT_EP: EndpointAddress =
        EndpointAddress::new_out(EndpointNumber::new(2).unwrap());
    const TEST_BULK_IN_EP: EndpointAddress =
        EndpointAddress::new_in(EndpointNumber::new(3).unwrap());

    #[fuchsia::test]
    fn test_build_descriptors_layout() {
        let bytes = DescriptorBuilder {
            comm_intf: InterfaceNumber::new(2),
            data_intf: InterfaceNumber::new(3),
            int_ep_addr: TEST_INT_EP,
            bulk_out_ep_addr: TEST_BULK_OUT_EP,
            bulk_in_ep_addr: TEST_BULK_IN_EP,
            mac_str_idx: StringDescriptorIndex::new(5),
        }
        .build();
        assert_eq!(bytes.len(), 85);

        // Walk the raw descriptor stream by `(bLength, bDescriptorType)` to verify framing.
        let mut cursor = 0;
        let mut observed_headers = Vec::new();
        while cursor < bytes.len() {
            let len = usize::from(bytes[cursor]);
            assert!(
                len >= 2 && cursor + len <= bytes.len(),
                "invalid descriptor length at {cursor}"
            );
            observed_headers.push((len, bytes[cursor + 1]));
            cursor += len;
        }
        assert_eq!(cursor, bytes.len());
        let iad_type = fusb_descriptor::DescriptorType::InterfaceAssociation.into_primitive();
        let if_type = fusb_descriptor::DescriptorType::Interface.into_primitive();
        let cs_if_type = fusb_descriptor::DescriptorType::CsInterface.into_primitive();
        let ep_type = fusb_descriptor::DescriptorType::Endpoint.into_primitive();
        assert_eq!(
            observed_headers,
            vec![
                (8, iad_type),
                (9, if_type),
                (5, cs_if_type),
                (5, cs_if_type),
                (13, cs_if_type),
                (6, cs_if_type),
                (7, ep_type),
                (9, if_type),
                (9, if_type),
                (7, ep_type),
                (7, ep_type),
            ]
        );

        let (raw, rest) = RawNcmDescriptorBundle::read_from_prefix(&bytes).expect("parse bundle");
        assert!(rest.is_empty());
        let iad = InterfaceAssocDescriptor::try_from(raw.iad).expect("valid iad");
        let comm_if = InterfaceDescriptor::try_from(raw.comm_if).expect("valid comm_if");
        let int_ep = EndpointDescriptor::try_from(raw.int_ep).expect("valid int_ep");
        let data_if_alt0 =
            InterfaceDescriptor::try_from(raw.data_if_alt0).expect("valid data_if_alt0");
        let data_if_alt1 =
            InterfaceDescriptor::try_from(raw.data_if_alt1).expect("valid data_if_alt1");
        let bulk_out_ep = EndpointDescriptor::try_from(raw.bulk_out_ep).expect("valid bulk_out_ep");
        let bulk_in_ep = EndpointDescriptor::try_from(raw.bulk_in_ep).expect("valid bulk_in_ep");

        assert_eq!(iad.first_interface(), InterfaceNumber::new(2));
        assert_eq!(iad.interface_count(), DescriptorBuilder::INTERFACE_COUNT);
        assert_eq!(iad.function_class(), fusb_descriptor::UsbClass::Comm);
        assert_eq!(
            iad.function_subclass(),
            fusb_descriptor::CdcSubclass::NetworkCtrl.into_primitive()
        );
        assert_eq!(iad.function_protocol(), USB_CDC_PROTOCOL_NONE);

        assert_eq!(comm_if.interface_number(), InterfaceNumber::new(2));
        assert_eq!(comm_if.alternate_setting(), AlternateSetting::DEFAULT);
        assert_eq!(comm_if.num_endpoints(), 1);
        assert_eq!(comm_if.interface_class(), fusb_descriptor::UsbClass::Comm);
        assert_eq!(
            comm_if.interface_subclass(),
            fusb_descriptor::CdcSubclass::NetworkCtrl.into_primitive()
        );
        assert_eq!(comm_if.interface_protocol(), USB_CDC_PROTOCOL_NONE);

        assert_eq!(
            raw.cdc_header.descriptor_subtype,
            fusb_descriptor::CdcDescriptorSubtype::Header.into_primitive()
        );
        assert_eq!(raw.cdc_header.cdc_version.get(), USB_CDC_VERSION_1_10);

        assert_eq!(
            raw.cdc_union.descriptor_subtype,
            fusb_descriptor::CdcDescriptorSubtype::Union.into_primitive()
        );
        assert_eq!(raw.cdc_union.control_interface, InterfaceNumber::new(2));
        assert_eq!(raw.cdc_union.subordinate_interface0, InterfaceNumber::new(3));

        assert_eq!(
            raw.cdc_ethernet.descriptor_subtype,
            fusb_descriptor::CdcDescriptorSubtype::Ethernet.into_primitive()
        );
        assert_eq!(raw.cdc_ethernet.mac_address_str_idx, StringDescriptorIndex::new(5));
        assert_eq!(raw.cdc_ethernet.ethernet_statistics.get(), 0);
        assert_eq!(raw.cdc_ethernet.max_segment_size.get(), 1514);
        assert_eq!(raw.cdc_ethernet.number_mc_filters.get(), 0);
        assert_eq!(raw.cdc_ethernet.number_power_filters, 0);

        assert_eq!(
            raw.cdc_ncm.descriptor_subtype,
            fusb_descriptor::CdcDescriptorSubtype::Ncm.into_primitive()
        );
        assert_eq!(raw.cdc_ncm.ncm_version.get(), USB_CDC_NCM_VERSION_1_00);
        assert_eq!(
            raw.cdc_ncm.network_capabilities,
            USB_CDC_NCM_CAP_SET_ETHERNET_PACKET_FILTER | USB_CDC_NCM_CAP_NTB_INPUT_SIZE_8BYTE
        );

        assert_eq!(int_ep.endpoint_address(), TEST_INT_EP);
        assert_eq!(int_ep.transfer_type(), fusb_descriptor::EndpointType::Interrupt);
        assert_eq!(int_ep.max_packet_size(), USB_INTR_MAX_PACKET_SIZE);
        assert_eq!(int_ep.interval(), USB_INTR_INTERVAL);

        assert_eq!(data_if_alt0.interface_number(), InterfaceNumber::new(3));
        assert_eq!(data_if_alt0.alternate_setting(), AlternateSetting::DEFAULT);
        assert_eq!(data_if_alt0.num_endpoints(), 0);
        assert_eq!(data_if_alt0.interface_class(), fusb_descriptor::UsbClass::Cdc);
        assert_eq!(data_if_alt0.interface_subclass(), 0x00);
        assert_eq!(data_if_alt0.interface_protocol(), USB_CDC_PROTOCOL_NTB);

        assert_eq!(data_if_alt1.interface_number(), InterfaceNumber::new(3));
        assert_eq!(data_if_alt1.alternate_setting(), AlternateSetting::new(1));
        assert_eq!(data_if_alt1.num_endpoints(), 2);
        assert_eq!(data_if_alt1.interface_class(), fusb_descriptor::UsbClass::Cdc);
        assert_eq!(data_if_alt1.interface_subclass(), 0x00);
        assert_eq!(data_if_alt1.interface_protocol(), USB_CDC_PROTOCOL_NTB);

        assert_eq!(bulk_out_ep.endpoint_address(), TEST_BULK_OUT_EP);
        assert_eq!(bulk_out_ep.transfer_type(), fusb_descriptor::EndpointType::Bulk);
        assert_eq!(bulk_out_ep.max_packet_size(), MaxPacketSize::HIGH_SPEED_BULK);
        assert_eq!(bulk_out_ep.interval(), PollingInterval::UNUSED);

        assert_eq!(bulk_in_ep.endpoint_address(), TEST_BULK_IN_EP);
        assert_eq!(bulk_in_ep.transfer_type(), fusb_descriptor::EndpointType::Bulk);
        assert_eq!(bulk_in_ep.max_packet_size(), MaxPacketSize::HIGH_SPEED_BULK);
        assert_eq!(bulk_in_ep.interval(), PollingInterval::UNUSED);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "USB IAD requires contiguous interface numbers")]
    fn test_descriptor_builder_panics_on_non_contiguous_interfaces() {
        let _ = DescriptorBuilder {
            comm_intf: InterfaceNumber::new(2),
            data_intf: InterfaceNumber::new(4),
            int_ep_addr: TEST_INT_EP,
            bulk_out_ep_addr: TEST_BULK_OUT_EP,
            bulk_in_ep_addr: TEST_BULK_IN_EP,
            mac_str_idx: StringDescriptorIndex::new(5),
        }
        .build();
    }

    #[fuchsia::test]
    fn test_endpoint_config_helpers() {
        let int_cfg = int_endpoint_config();
        let int_desc = int_cfg.descriptor.expect("interrupt descriptor");
        assert_eq!(
            int_desc.bm_attributes,
            fusb_descriptor::EndpointType::Interrupt.into_primitive()
        );
        assert_eq!(int_desc.w_max_packet_size, USB_INTR_MAX_PACKET_SIZE.get());
        assert_eq!(int_desc.b_interval, USB_INTR_INTERVAL.get());

        let bulk_cfg = bulk_endpoint_config();
        let bulk_desc = bulk_cfg.descriptor.expect("bulk descriptor");
        assert_eq!(bulk_desc.bm_attributes, fusb_descriptor::EndpointType::Bulk.into_primitive());
        assert_eq!(bulk_desc.w_max_packet_size, MaxPacketSize::HIGH_SPEED_BULK.get());
        assert_eq!(bulk_desc.b_interval, PollingInterval::UNUSED.get());
    }
}
