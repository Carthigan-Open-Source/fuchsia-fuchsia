// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_descriptor as fusb_descriptor;
use std::num::{NonZeroU16, NonZeroU32};
use usb::{InterfaceNumber, SetupRequestType};
use usb_ncm_ntb::NTB_ALIGNMENT;
use zerocopy::byteorder::little_endian::{U16, U32};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Link bitrate in bits per second (`DLBitRate` / `ULBitRate` in `CONNECTION_SPEED_CHANGE`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BitsPerSec(pub u32);

/// Link state reported in a CDC `NETWORK_CONNECTION` notification.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NetworkConnectionState {
    Disconnected,
    Connected,
}

/// Default max NTB-16 size (16 KiB) for both IN and OUT directions.
///
/// CDC NCM 1.0 requires `>= 2048` B and NTB-16 caps blocks below 64 KiB. 16 KiB matches Linux
/// `f_ncm`/`cdc_ncm` defaults and aggregates ~10 full-MTU (1,514 B) frames per transfer (~90%
/// fewer TRBs/completions than ECM) with ~260 us High-Speed wire latency and modest DMA memory.
pub const DEFAULT_NTB_MAX_SIZE: NonZeroU32 = NonZeroU32::new(16384).unwrap();

/// Minimum `NTB` input size a host may negotiate via `SetNtbInputSize` (CDC NCM 1.0 Section 6.2.7).
pub const MIN_NTB_INPUT_SIZE: NonZeroU32 = NonZeroU32::new(2048).unwrap();

/// Informational USB 2.0 High-Speed wire rate (480 Mbps) reported in
/// `CONNECTION_SPEED_CHANGE`.
pub const NCM_SPEED: BitsPerSec = BitsPerSec(480_000_000);

/// Supported NTB formats bitmask: bit 0 indicates 16-bit NTB support only (CDC NCM 1.0 Table 6-3).
const NCM_FORMAT_NTB16_SUPPORTED: u16 = 0x0001;

/// NTB format selector for 16-bit NTB (CDC NCM 1.0 Section 6.2.4).
pub const NTB_FORMAT_16: u16 = 0x0000;

/// USB class-specific interface IN request type (`Device-to-Host | Class | Interface`).
pub const USB_TYPE_CLASS_INTERFACE_IN: SetupRequestType = SetupRequestType::new(
    fusb_descriptor::EndpointDirection::In,
    fusb_descriptor::RequestType::Class,
    fusb_descriptor::RequestRecipient::Interface,
);

/// USB class-specific interface OUT request type (`Host-to-Device | Class | Interface`).
pub const USB_TYPE_CLASS_INTERFACE_OUT: SetupRequestType = SetupRequestType::new(
    fusb_descriptor::EndpointDirection::Out,
    fusb_descriptor::RequestType::Class,
    fusb_descriptor::RequestRecipient::Interface,
);

/// Supported CDC NCM 1.0 class-specific control request codes (CDC NCM 1.0 Table 6-2).
#[repr(u8)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, strum_macros::FromRepr)]
pub enum CdcRequest {
    SetEthernetPacketFilter = fusb_descriptor::CdcRequest::SetEthernetPacketFilter.into_primitive(),
    GetNtbParameters = 0x80,
    GetNtbFormat = 0x83,
    SetNtbFormat = 0x84,
    GetNtbInputSize = 0x85,
    SetNtbInputSize = 0x86,
}

/// CDC notification code for link state changes (`NETWORK_CONNECTION`).
const USB_CDC_NOTIFY_NETWORK_CONNECTION: u8 =
    fusb_descriptor::CdcNotification::NetworkConnection.into_primitive();

/// CDC notification code for link bitrate reports (`CONNECTION_SPEED_CHANGE`).
const USB_CDC_NOTIFY_SPEED_CHANGE: u8 =
    fusb_descriptor::CdcNotification::ConnectionSpeedChange.into_primitive();

/// NTB Parameter Structure (`GET_NTB_PARAMETERS`, CDC NCM 1.0 Table 6-3).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct NcmParameters {
    /// 16-bit byte length of this structure (`wLength`, 28 bytes).
    length: U16,
    /// 16-bit bitmask of supported NTB formats (`bmNtbFormatsSupported`).
    formats_supported: U16,
    /// 32-bit maximum IN NTB size in bytes (`dwNtbInMaxSize`).
    ntb_in_max_size: U32,
    /// 16-bit IN datagram payload divisor (`wNdpInDivisor`).
    ndp_in_divisor: U16,
    /// 16-bit IN datagram payload remainder (`wNdpInPayloadRemainder`).
    ndp_in_payload_remainder: U16,
    /// 16-bit IN NDP table alignment (`wNdpInAlignment`).
    ndp_in_alignment: U16,
    /// 16-bit reserved padding (`wPadding1`, must be 0).
    reserved: U16,
    /// 32-bit maximum OUT NTB size in bytes (`dwNtbOutMaxSize`).
    ntb_out_max_size: U32,
    /// 16-bit OUT datagram payload divisor (`wNdpOutDivisor`).
    ndp_out_divisor: U16,
    /// 16-bit OUT datagram payload remainder (`wNdpOutPayloadRemainder`).
    ndp_out_payload_remainder: U16,
    /// 16-bit OUT NDP table alignment (`wNdpOutAlignment`).
    ndp_out_alignment: U16,
    /// 16-bit maximum datagrams per OUT NTB, or 0 for unlimited (`wNtbOutMaxDatagrams`).
    ntb_out_max_datagrams: U16,
}

impl NcmParameters {
    pub fn new(ntb_in_max_size: NonZeroU32, ntb_out_max_size: NonZeroU32) -> Self {
        let align = U16::new(const { NTB_ALIGNMENT as u16 });
        Self {
            length: U16::new(const { size_of::<Self>() as u16 }),
            formats_supported: U16::new(NCM_FORMAT_NTB16_SUPPORTED),
            ntb_in_max_size: U32::new(ntb_in_max_size.get()),
            ndp_in_divisor: align,
            ndp_in_payload_remainder: U16::ZERO,
            ndp_in_alignment: align,
            reserved: U16::ZERO,
            ntb_out_max_size: U32::new(ntb_out_max_size.get()),
            ndp_out_divisor: align,
            ndp_out_payload_remainder: U16::ZERO,
            ndp_out_alignment: align,
            // 0 = no datagram-count cap beyond `ntb_out_max_size` (CDC NCM 1.0 Table 6-3).
            ntb_out_max_datagrams: U16::ZERO,
        }
    }
}

impl Default for NcmParameters {
    fn default() -> Self {
        Self::new(DEFAULT_NTB_MAX_SIZE, DEFAULT_NTB_MAX_SIZE)
    }
}

/// CDC-NCM 1.0 Table 6-4 `NTB Input Size Structure` (8 bytes).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct NcmNtbInputSize {
    /// 32-bit maximum IN NTB size in bytes (`dwNtbInMaxSize`).
    ntb_in_max_size: U32,
    /// 16-bit maximum datagrams per IN NTB, or 0 for unlimited (`wNtbInMaxDatagrams`).
    ntb_in_max_datagrams: U16,
    /// 16-bit reserved padding (`wReserved`, must be 0).
    reserved: U16,
}

impl NcmNtbInputSize {
    pub fn new(ntb_in_max_size: NonZeroU32, ntb_in_max_datagrams: Option<NonZeroU16>) -> Self {
        Self {
            ntb_in_max_size: U32::new(ntb_in_max_size.get()),
            ntb_in_max_datagrams: U16::new(ntb_in_max_datagrams.map_or(0, NonZeroU16::get)),
            reserved: U16::ZERO,
        }
    }

    pub fn ntb_in_max_size(&self) -> Option<NonZeroU32> {
        NonZeroU32::new(self.ntb_in_max_size.get())
    }

    pub fn ntb_in_max_datagrams(&self) -> Option<NonZeroU16> {
        NonZeroU16::new(self.ntb_in_max_datagrams.get())
    }
}

/// Standard CDC interrupt notification header (8 bytes).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct UsbCdcNotification {
    /// 8-bit request type (`bmRequestType`).
    request_type: SetupRequestType,
    /// 8-bit notification code (`bNotificationCode`).
    notification: u8,
    /// 16-bit notification value (`wValue`).
    value: U16,
    /// 16-bit communications interface number (`wIndex`).
    index: U16,
    /// 16-bit payload length in bytes (`wLength`).
    length: U16,
}

impl UsbCdcNotification {
    pub fn network_connection(comm_intf: InterfaceNumber, state: NetworkConnectionState) -> Self {
        let value = match state {
            NetworkConnectionState::Disconnected => 0,
            NetworkConnectionState::Connected => 1,
        };
        Self {
            request_type: USB_TYPE_CLASS_INTERFACE_IN,
            notification: USB_CDC_NOTIFY_NETWORK_CONNECTION,
            value: U16::new(value),
            index: U16::new(u16::from(comm_intf.get())),
            length: U16::ZERO,
        }
    }
}

/// CDC `CONNECTION_SPEED_CHANGE` notification (16 bytes).
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct UsbCdcSpeedChangeNotification {
    /// 8-byte CDC notification header.
    header: UsbCdcNotification,
    /// 32-bit downlink bitrate in bits per second (`DLBitRate`).
    downlink_bitrate: U32,
    /// 32-bit uplink bitrate in bits per second (`ULBitRate`).
    uplink_bitrate: U32,
}

impl UsbCdcSpeedChangeNotification {
    /// Constructs a CDC `CONNECTION_SPEED_CHANGE` notification reporting downlink and uplink
    /// bitrates (in bits per second) for `comm_intf`.
    pub fn new(
        comm_intf: InterfaceNumber,
        downlink_bitrate: BitsPerSec,
        uplink_bitrate: BitsPerSec,
    ) -> Self {
        Self {
            header: UsbCdcNotification {
                request_type: USB_TYPE_CLASS_INTERFACE_IN,
                notification: USB_CDC_NOTIFY_SPEED_CHANGE,
                value: U16::ZERO,
                index: U16::new(u16::from(comm_intf.get())),
                length: U16::new(
                    const { (size_of::<Self>() - size_of::<UsbCdcNotification>()) as u16 },
                ),
            },
            downlink_bitrate: U32::new(downlink_bitrate.0),
            uplink_bitrate: U32::new(uplink_bitrate.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_cdc_request_from_repr() {
        assert_eq!(USB_TYPE_CLASS_INTERFACE_IN.get(), 0xA1);
        assert_eq!(USB_TYPE_CLASS_INTERFACE_OUT.get(), 0x21);
        assert_eq!(CdcRequest::from_repr(0x43), Some(CdcRequest::SetEthernetPacketFilter));
        assert_eq!(CdcRequest::from_repr(0x80), Some(CdcRequest::GetNtbParameters));
        assert_eq!(CdcRequest::from_repr(0x83), Some(CdcRequest::GetNtbFormat));
        assert_eq!(CdcRequest::from_repr(0x84), Some(CdcRequest::SetNtbFormat));
        assert_eq!(CdcRequest::from_repr(0x85), Some(CdcRequest::GetNtbInputSize));
        assert_eq!(CdcRequest::from_repr(0x86), Some(CdcRequest::SetNtbInputSize));
        assert_eq!(CdcRequest::from_repr(0x00), None);
        assert_eq!(CdcRequest::from_repr(0x40), None);
        assert_eq!(CdcRequest::from_repr(0xFF), None);
    }

    #[fuchsia::test]
    fn test_ncm_parameters_wire_layout() {
        let params =
            NcmParameters::new(NonZeroU32::new(16384).unwrap(), NonZeroU32::new(8192).unwrap());
        #[rustfmt::skip]
        let expected: [u8; 28] = [
            0x1c, 0x00,             // wLength = 28
            0x01, 0x00,             // bmNtbFormatsSupported = NTB-16
            0x00, 0x40, 0x00, 0x00, // dwNtbInMaxSize = 16384
            0x04, 0x00,             // wNdpInDivisor = 4
            0x00, 0x00,             // wNdpInPayloadRemainder = 0
            0x04, 0x00,             // wNdpInAlignment = 4
            0x00, 0x00,             // wPadding1 = 0
            0x00, 0x20, 0x00, 0x00, // dwNtbOutMaxSize = 8192
            0x04, 0x00,             // wNdpOutDivisor = 4
            0x00, 0x00,             // wNdpOutPayloadRemainder = 0
            0x04, 0x00,             // wNdpOutAlignment = 4
            0x00, 0x00,             // wNtbOutMaxDatagrams = 0
        ];
        assert_eq!(params.as_bytes(), &expected);

        let default_params = NcmParameters::default();
        assert_eq!(default_params.ntb_in_max_size.get(), DEFAULT_NTB_MAX_SIZE.get());
        assert_eq!(default_params.ntb_out_max_size.get(), DEFAULT_NTB_MAX_SIZE.get());
        assert_eq!(default_params.ndp_in_payload_remainder.get(), 0);
        assert_eq!(default_params.ndp_out_payload_remainder.get(), 0);
    }

    #[fuchsia::test]
    fn test_ncm_ntb_input_size_wire_layout() {
        let input_size =
            NcmNtbInputSize::new(NonZeroU32::new(0x0000_2010).unwrap(), NonZeroU16::new(8));
        let expected: [u8; 8] = [0x10, 0x20, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00];
        assert_eq!(input_size.as_bytes(), &expected);

        // Truncated slices (< 8 B) must fail, while unaligned 8-byte slices must decode cleanly.
        assert!(NcmNtbInputSize::read_from_bytes(&expected[..7]).is_err());
        let mut unaligned = [0xAAu8; 9];
        unaligned[1..9].copy_from_slice(&expected);
        let decoded =
            NcmNtbInputSize::read_from_bytes(&unaligned[1..9]).expect("decode unaligned slice");
        assert_eq!(decoded.ntb_in_max_size(), NonZeroU32::new(0x0000_2010));
        assert_eq!(decoded.ntb_in_max_datagrams(), NonZeroU16::new(8));
        assert_eq!(decoded.reserved.get(), 0);

        let unlimited = NcmNtbInputSize::new(DEFAULT_NTB_MAX_SIZE, None);
        assert_eq!(unlimited.ntb_in_max_size(), Some(DEFAULT_NTB_MAX_SIZE));
        assert_eq!(unlimited.ntb_in_max_datagrams(), None);

        let zeroed = NcmNtbInputSize::read_from_bytes(&[0u8; 8]).expect("decode zeroed slice");
        assert_eq!(zeroed.ntb_in_max_size(), None);
        assert_eq!(zeroed.ntb_in_max_datagrams(), None);
    }

    #[fuchsia::test]
    fn test_cdc_notifications_wire_layout() {
        let conn = UsbCdcNotification::network_connection(
            InterfaceNumber::new(3),
            NetworkConnectionState::Connected,
        );
        assert_eq!(conn.as_bytes(), &[0xA1, 0x00, 0x01, 0x00, 0x03, 0x00, 0x00, 0x00]);

        let disconn = UsbCdcNotification::network_connection(
            InterfaceNumber::new(3),
            NetworkConnectionState::Disconnected,
        );
        assert_eq!(disconn.as_bytes(), &[0xA1, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00]);

        let speed = UsbCdcSpeedChangeNotification::new(
            InterfaceNumber::new(3),
            BitsPerSec(480_000_000),
            BitsPerSec(120_000_000),
        );
        #[rustfmt::skip]
        let expected_speed: [u8; 16] = [
            0xA1, 0x2A, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, // CDC SPEED_CHANGE header (len = 8)
            0x00, 0x38, 0x9C, 0x1C,                         // DLBitRate = 480_000_000
            0x00, 0x0E, 0x27, 0x07,                         // ULBitRate = 120_000_000
        ];
        assert_eq!(speed.as_bytes(), &expected_speed);
    }
}
