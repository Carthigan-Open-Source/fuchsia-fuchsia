// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Rust types and standard USB 2.0 wire descriptor definitions for Fuchsia USB drivers.

pub mod descriptors;

use fidl_fuchsia_hardware_usb_descriptor_common as fusb_descriptor;
use std::fmt::{Display, Formatter, LowerHex, Result as FmtResult};
use std::num::NonZeroU8;
use std::time::Duration;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// USB interface number (`bInterfaceNumber`).
#[repr(transparent)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
pub struct InterfaceNumber(u8);

impl InterfaceNumber {
    /// Creates an [`InterfaceNumber`] from a raw interface number byte.
    pub const fn new(number: u8) -> Self {
        Self(number)
    }

    /// Returns the raw `bInterfaceNumber` value.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns the immediately following interface number, or `None` on overflow.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

impl From<u8> for InterfaceNumber {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<InterfaceNumber> for u8 {
    fn from(value: InterfaceNumber) -> Self {
        value.0
    }
}

impl Display for InterfaceNumber {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

/// USB interface alternate setting index (`bAlternateSetting`, USB 2.0 Table 9-12).
#[repr(transparent)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
pub struct AlternateSetting(u8);

impl AlternateSetting {
    /// Default alternate setting (`0`).
    pub const DEFAULT: Self = Self(0);

    /// Creates an [`AlternateSetting`] from a raw `bAlternateSetting` byte.
    pub const fn new(setting: u8) -> Self {
        Self(setting)
    }

    /// Returns the raw `bAlternateSetting` value.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl From<u8> for AlternateSetting {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<AlternateSetting> for u8 {
    fn from(value: AlternateSetting) -> Self {
        value.0
    }
}

impl Display for AlternateSetting {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

/// Error returned when a raw value is not a valid 4-bit USB endpoint number (`0..=15`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid USB endpoint number {0} (must be 0..=15)")]
pub struct InvalidEndpointNumber(pub u8);

/// 4-bit USB endpoint number (`0..=15`, bits `[3:0]` of `bEndpointAddress`).
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EndpointNumber(u8);

impl EndpointNumber {
    /// Maximum spec-defined 4-bit endpoint number (`15`).
    pub const MAX: u8 = fusb_descriptor::ENDPOINT_NUMBER_MASK;

    /// Default Control Pipe endpoint number (`0`).
    pub const CONTROL: Self = Self(0);

    /// Constructs an [`EndpointNumber`] from `number`, returning `None` if `number > 15`.
    pub const fn new(number: u8) -> Option<Self> {
        if number > Self::MAX { None } else { Some(Self(number)) }
    }

    /// Returns the raw 4-bit endpoint number (`0..=15`).
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns whether this number refers to Default Control Pipe EP0 (`0`).
    pub const fn is_control(self) -> bool {
        self.0 == 0
    }
}

impl From<EndpointNumber> for u8 {
    fn from(value: EndpointNumber) -> Self {
        value.0
    }
}

impl TryFrom<u8> for EndpointNumber {
    type Error = InvalidEndpointNumber;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::new(value).ok_or(InvalidEndpointNumber(value))
    }
}

impl Display for EndpointNumber {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

/// Error returned when a raw byte is not a valid USB endpoint address (`bEndpointAddress`).
///
/// Valid endpoint addresses have reserved bits `[6:4]` cleared (`0`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid USB endpoint address {0:#04x} (reserved bits [6:4] must be zero)")]
pub struct InvalidEndpointAddress(pub u8);

/// USB endpoint address bitfield (`bEndpointAddress`, USB 2.0 Table 9-13).
///
/// Packs the 4-bit endpoint number in bits `[3:0]` (`0..=15`) and transfer direction in bit `7`
/// (`0` = OUT, `1` = IN); bits `[6:4]` are reserved (`0`).
///
/// Every [`EndpointAddress`] value is guaranteed to have reserved bits `[6:4]` cleared.
#[repr(transparent)]
#[derive(
    Copy,
    Clone,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
pub struct EndpointAddress(u8);

impl EndpointAddress {
    const RESERVED_MASK: u8 =
        !(fusb_descriptor::ENDPOINT_DIRECTION_MASK | fusb_descriptor::ENDPOINT_NUMBER_MASK);

    /// Constructs an [`EndpointAddress`] from a validated [`EndpointNumber`] and `direction`.
    pub const fn new(
        number: EndpointNumber,
        direction: fusb_descriptor::EndpointDirection,
    ) -> Self {
        Self(number.get() | (direction.into_primitive() & fusb_descriptor::ENDPOINT_DIRECTION_MASK))
    }

    /// Constructs an IN (device-to-host) [`EndpointAddress`] for `number`.
    pub const fn new_in(number: EndpointNumber) -> Self {
        Self::new(number, fusb_descriptor::EndpointDirection::In)
    }

    /// Constructs an OUT (host-to-device) [`EndpointAddress`] for `number`.
    pub const fn new_out(number: EndpointNumber) -> Self {
        Self::new(number, fusb_descriptor::EndpointDirection::Out)
    }

    pub(crate) const fn from_u8(value: u8) -> Option<Self> {
        if (value & Self::RESERVED_MASK) != 0 { None } else { Some(Self(value)) }
    }

    pub(crate) const fn try_from_u8(value: u8) -> Result<Self, InvalidEndpointAddress> {
        match Self::from_u8(value) {
            Some(addr) => Ok(addr),
            None => Err(InvalidEndpointAddress(value)),
        }
    }

    /// Returns the raw `bEndpointAddress` value.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns the 4-bit endpoint number (`bEndpointAddress & 0x0f`).
    pub const fn number(self) -> EndpointNumber {
        EndpointNumber(self.0 & fusb_descriptor::ENDPOINT_NUMBER_MASK)
    }

    /// Returns whether this address refers to Default Control Pipe EP0 (`number() == 0`).
    pub const fn is_control(self) -> bool {
        self.number().is_control()
    }

    /// Returns the transfer direction encoded in bit 7 of `bEndpointAddress`.
    pub const fn direction(self) -> fusb_descriptor::EndpointDirection {
        if (self.0 & fusb_descriptor::ENDPOINT_DIRECTION_MASK) != 0 {
            fusb_descriptor::EndpointDirection::In
        } else {
            fusb_descriptor::EndpointDirection::Out
        }
    }
}

impl From<EndpointAddress> for u8 {
    fn from(value: EndpointAddress) -> Self {
        value.0
    }
}

impl TryFrom<u8> for EndpointAddress {
    type Error = InvalidEndpointAddress;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl LowerHex for EndpointAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        LowerHex::fmt(&self.0, f)
    }
}

impl Display for EndpointAddress {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "0x{:02x}", self.0)
    }
}

/// USB string descriptor index (`iInterface`, `iFunction`, `iMACAddress`, etc.).
#[repr(transparent)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
pub struct StringDescriptorIndex(u8);

impl StringDescriptorIndex {
    /// Sentinel value (`0`) indicating that no string descriptor is associated.
    pub const NONE: Self = Self(0);

    /// Creates a [`StringDescriptorIndex`] from a raw string index byte.
    pub const fn new(index: u8) -> Self {
        Self(index)
    }

    /// Returns the raw string descriptor index.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl From<u8> for StringDescriptorIndex {
    fn from(value: u8) -> Self {
        Self(value)
    }
}

impl From<StringDescriptorIndex> for u8 {
    fn from(value: StringDescriptorIndex) -> Self {
        value.0
    }
}

impl Display for StringDescriptorIndex {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

/// USB control setup request characteristics byte (`bmRequestType`, USB 2.0 Table 9-2).
///
/// Packs transfer direction (bit 7), request type (bits `[6:5]`), and recipient (bits `[4:0]`).
#[repr(transparent)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, Hash, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct SetupRequestType(u8);

impl SetupRequestType {
    /// Composes a [`SetupRequestType`] from direction, request type, and recipient.
    pub const fn new(
        direction: fusb_descriptor::EndpointDirection,
        request_type: fusb_descriptor::RequestType,
        recipient: fusb_descriptor::RequestRecipient,
    ) -> Self {
        Self(
            (direction.into_primitive() & fusb_descriptor::ENDPOINT_DIRECTION_MASK)
                | (request_type.into_primitive() & fusb_descriptor::REQUEST_TYPE_MASK)
                | (recipient.into_primitive() & fusb_descriptor::REQUEST_RECIPIENT_MASK),
        )
    }

    /// Creates a [`SetupRequestType`] from a raw `bmRequestType` byte.
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the raw `bmRequestType` byte.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns the data-stage transfer direction encoded in bit 7.
    pub const fn direction(self) -> fusb_descriptor::EndpointDirection {
        if (self.0 & fusb_descriptor::ENDPOINT_DIRECTION_MASK) != 0 {
            fusb_descriptor::EndpointDirection::In
        } else {
            fusb_descriptor::EndpointDirection::Out
        }
    }

    /// Returns the request type encoded in bits `[6:5]` (Standard, Class, Vendor, or unknown).
    pub fn request_type(self) -> fusb_descriptor::RequestType {
        fusb_descriptor::RequestType::from_primitive_allow_unknown(
            self.0 & fusb_descriptor::REQUEST_TYPE_MASK,
        )
    }

    /// Returns the recipient encoded in bits `[4:0]` (Device, Interface, Endpoint, Other, or
    /// unknown).
    pub fn recipient(self) -> fusb_descriptor::RequestRecipient {
        fusb_descriptor::RequestRecipient::from_primitive_allow_unknown(
            self.0 & fusb_descriptor::REQUEST_RECIPIENT_MASK,
        )
    }
}

impl From<SetupRequestType> for u8 {
    fn from(value: SetupRequestType) -> Self {
        value.0
    }
}

impl LowerHex for SetupRequestType {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        LowerHex::fmt(&self.0, f)
    }
}

impl Display for SetupRequestType {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "0x{:02x}", self.0)
    }
}

/// USB endpoint polling interval (`bInterval`, USB 2.0 Table 9-13).
///
/// Bridges the raw wire byte and its speed-specific interpreted domain:
/// - Bulk/Control endpoints: [`PollingInterval::UNUSED`] (`0`).
/// - Low-/Full-Speed Interrupt endpoints: `1..=255` frames (1 ms per frame).
/// - High-/Super-Speed Interrupt and Isochronous endpoints: `1..=16`, representing
///   `2^(bInterval - 1)` microframes (125 µs per microframe, i.e. 125 µs to 4096 ms).
#[repr(transparent)]
#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
pub struct PollingInterval(u8);

impl PollingInterval {
    /// Sentinel value (`0`) for endpoints without a polling interval (e.g. Bulk and Control).
    pub const UNUSED: Self = Self(0);

    const HS_MICROFRAME_MICROS: u64 = 125;

    /// Creates a [`PollingInterval`] from a raw `bInterval` byte.
    pub const fn from_raw(raw: u8) -> Self {
        Self(raw)
    }

    /// Returns the raw `bInterval` byte.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Encodes a Low-/Full-Speed interrupt interval in 1 ms frames (`1..=255`).
    pub const fn from_frames(frames: NonZeroU8) -> Self {
        Self(frames.get())
    }

    /// Interprets `bInterval` as a Low-/Full-Speed frame count (`1..=255`), returning `None` if
    /// `0`.
    pub const fn as_frames(self) -> Option<NonZeroU8> {
        NonZeroU8::new(self.0)
    }

    /// Encodes a High-/Super-Speed interval from an exact power-of-two number of 125 µs
    /// microframes (`1..=32768`, mapping to `bInterval` `1..=16`).
    pub const fn from_hs_microframes(microframes: u16) -> Option<Self> {
        if microframes.is_power_of_two() {
            Some(Self(microframes.trailing_zeros() as u8 + 1))
        } else {
            None
        }
    }

    /// Interprets `bInterval` as a High-/Super-Speed microframe count (`2^(bInterval - 1)`),
    /// returning `None` if outside the valid `1..=16` range.
    pub const fn as_hs_microframes(self) -> Option<u16> {
        if self.0 >= 1 && self.0 <= 16 { Some(1u16 << (self.0 - 1)) } else { None }
    }

    /// Encodes a High-/Super-Speed interval from an exact [`Duration`] matching `2^(n - 1) * 125 µs`
    /// (`125 µs` through `4096 ms`).
    pub const fn from_hs_duration(duration: Duration) -> Option<Self> {
        if !duration.subsec_nanos().is_multiple_of(1_000) {
            return None;
        }
        let micros = duration.as_micros();
        let unit = Self::HS_MICROFRAME_MICROS as u128;
        if !micros.is_multiple_of(unit) {
            return None;
        }
        let microframes = micros / unit;
        if microframes > u16::MAX as u128 {
            return None;
        }
        Self::from_hs_microframes(microframes as u16)
    }

    /// Interprets `bInterval` as a High-/Super-Speed [`Duration`] (`2^(bInterval - 1) * 125 µs`),
    /// returning `None` if outside the valid `1..=16` range.
    pub const fn as_hs_duration(self) -> Option<Duration> {
        match self.as_hs_microframes() {
            Some(microframes) => {
                Some(Duration::from_micros(microframes as u64 * Self::HS_MICROFRAME_MICROS))
            }
            None => None,
        }
    }
}

impl From<PollingInterval> for u8 {
    fn from(value: PollingInterval) -> Self {
        value.0
    }
}

impl Display for PollingInterval {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

/// Error returned when a raw 16-bit value is not a valid USB `wMaxPacketSize` bitfield.
///
/// Valid `wMaxPacketSize` values have reserved bits `[15:13]` cleared (`0`), per-packet payload
/// size in bits `[10:0]` at most `1024`, and additional transactions per microframe in bits
/// `[12:11]` at most `2`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid USB wMaxPacketSize {0:#06x} (reserved bits [15:13] must be zero, size <= 1024, additional transactions <= 2)"
)]
pub struct InvalidMaxPacketSize(pub u16);

/// USB endpoint maximum packet size bitfield (`wMaxPacketSize`, USB 2.0 Table 9-13).
///
/// Packs the per-packet payload size in bits `[10:0]` (`0..=1024` bytes) and the High-Speed
/// additional transactions per microframe count in bits `[12:11]` (`0..=2`, corresponding to
/// `1..=3` transactions per microframe); bits `[15:13]` are reserved (`0`).
///
/// Every [`MaxPacketSize`] value is guaranteed to satisfy these USB 2.0 bitfield bounds.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct MaxPacketSize(u16);

impl MaxPacketSize {
    /// Maximum spec-defined per-packet payload size in `wMaxPacketSize` bits `[10:0]`.
    pub const MAX_PACKET_BYTES: u16 = 1024;
    /// Maximum additional transactions per microframe in `wMaxPacketSize` bits `[12:11]`.
    pub const MAX_ADDITIONAL_TRANSACTIONS: u8 = 2;

    /// Maximum packet size for Low-Speed endpoints (8 bytes).
    pub const LOW_SPEED_MAX: Self = Self(8);
    /// Maximum packet size for Full-Speed bulk/interrupt endpoints (64 bytes).
    pub const FULL_SPEED_BULK: Self = Self(64);
    /// Standard packet size for High-Speed bulk endpoints (512 bytes).
    pub const HIGH_SPEED_BULK: Self = Self(512);
    /// Standard packet size for SuperSpeed bulk endpoints (1024 bytes).
    pub const SUPER_SPEED_BULK: Self = Self(1024);

    const ADDITIONAL_TRANSACTIONS_SHIFT: u32 = 11;
    const ADDITIONAL_TRANSACTIONS_MASK: u16 = 0x03;
    const RESERVED_MASK: u16 = !(fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK
        | (Self::ADDITIONAL_TRANSACTIONS_MASK << Self::ADDITIONAL_TRANSACTIONS_SHIFT));

    /// Constructs a [`MaxPacketSize`] with 1 transaction per microframe
    /// (`additional_transactions = 0`), returning `None` if `max_packet_bytes > 1024`.
    pub const fn new(max_packet_bytes: u16) -> Option<Self> {
        Self::with_additional_transactions(max_packet_bytes, 0)
    }

    /// Constructs a [`MaxPacketSize`] with `max_packet_bytes` (`<= 1024`) and
    /// `additional_transactions` (`0..=2`, i.e. 1..=3 transactions per microframe).
    pub const fn with_additional_transactions(
        max_packet_bytes: u16,
        additional_transactions: u8,
    ) -> Option<Self> {
        if max_packet_bytes > Self::MAX_PACKET_BYTES
            || additional_transactions > Self::MAX_ADDITIONAL_TRANSACTIONS
        {
            return None;
        }
        Some(Self(
            max_packet_bytes
                | ((additional_transactions as u16) << Self::ADDITIONAL_TRANSACTIONS_SHIFT),
        ))
    }

    pub(crate) const fn from_u16(value: u16) -> Option<Self> {
        if (value & Self::RESERVED_MASK) != 0 {
            return None;
        }
        let max_packet_bytes = value & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK;
        let additional_transactions = ((value >> Self::ADDITIONAL_TRANSACTIONS_SHIFT)
            & Self::ADDITIONAL_TRANSACTIONS_MASK) as u8;
        Self::with_additional_transactions(max_packet_bytes, additional_transactions)
    }

    pub(crate) const fn try_from_u16(value: u16) -> Result<Self, InvalidMaxPacketSize> {
        match Self::from_u16(value) {
            Some(valid) => Ok(valid),
            None => Err(InvalidMaxPacketSize(value)),
        }
    }

    /// Returns the raw 16-bit `wMaxPacketSize` wire value.
    pub const fn get(self) -> u16 {
        self.0
    }

    /// Returns the per-packet payload size encoded in bits `[10:0]`.
    pub const fn max_packet_bytes(self) -> u16 {
        self.0 & fusb_descriptor::ENDPOINT_MAX_PACKET_SIZE_MASK
    }

    /// Returns the additional transactions per microframe encoded in bits `[12:11]` (`0..=2`).
    pub const fn additional_transactions(self) -> u8 {
        ((self.0 >> Self::ADDITIONAL_TRANSACTIONS_SHIFT) & Self::ADDITIONAL_TRANSACTIONS_MASK) as u8
    }

    /// Returns the total transactions per microframe (`additional_transactions() + 1`).
    pub const fn transactions_per_microframe(self) -> u8 {
        self.additional_transactions() + 1
    }
}

impl TryFrom<u16> for MaxPacketSize {
    type Error = InvalidMaxPacketSize;

    fn try_from(value: u16) -> Result<Self, Self::Error> {
        Self::try_from_u16(value)
    }
}

impl Display for MaxPacketSize {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        let bytes = self.max_packet_bytes();
        let tx = self.transactions_per_microframe();
        if tx == 1 { Display::fmt(&bytes, f) } else { write!(f, "{bytes} ({tx}x/uframe)") }
    }
}

/// Registered USB endpoint VMO identifier (`fuchsia.hardware.usb.request.Buffer::VmoId`).
///
/// Prevents mixing endpoint VMO IDs with byte offsets or transfer sizes, which are also `u64`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VmoId(u64);

impl VmoId {
    /// Creates a [`VmoId`] from a raw VMO identifier.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    /// Returns the raw `u64` VMO identifier.
    pub const fn get(self) -> u64 {
        self.0
    }

    /// Returns `self + offset`, or `None` on overflow.
    pub const fn checked_add(self, offset: u64) -> Option<Self> {
        match self.0.checked_add(offset) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Returns the offset `self - base`, or `None` if `self < base`.
    pub const fn checked_sub(self, base: Self) -> Option<u64> {
        self.0.checked_sub(base.0)
    }
}

impl From<u64> for VmoId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<VmoId> for u64 {
    fn from(value: VmoId) -> Self {
        value.0
    }
}

impl Display for VmoId {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_interface_number_helpers() {
        let intf = InterfaceNumber::new(2);
        assert_eq!(intf.get(), 2);
        assert_eq!(u8::from(intf), 2);
        assert_eq!(InterfaceNumber::from(2), intf);
        assert_eq!(intf.checked_next(), Some(InterfaceNumber::new(3)));
        assert_eq!(InterfaceNumber::new(u8::MAX).checked_next(), None);
        assert_eq!(format!("{intf}"), "2");
    }

    #[test]
    fn test_alternate_setting_helpers() {
        assert_eq!(AlternateSetting::DEFAULT, AlternateSetting::default());
        assert_eq!(AlternateSetting::DEFAULT.get(), 0);
        let alt1 = AlternateSetting::new(1);
        assert_eq!(u8::from(alt1), 1);
        assert_eq!(AlternateSetting::from(1), alt1);
        assert_eq!(format!("{alt1}"), "1");
    }

    #[test]
    fn test_endpoint_number_and_address_helpers() {
        assert!(EndpointNumber::CONTROL.is_control());
        assert_eq!(EndpointNumber::CONTROL.get(), 0);
        let ep3 = EndpointNumber::new(3).unwrap();
        assert_eq!(ep3.get(), 3);
        assert_eq!(u8::from(ep3), 3);
        assert!(!ep3.is_control());
        assert_eq!(EndpointNumber::try_from(3), Ok(ep3));
        assert_eq!(EndpointNumber::new(16), None);
        assert_eq!(EndpointNumber::try_from(16), Err(InvalidEndpointNumber(16)));
        assert_eq!(
            format!("{}", InvalidEndpointNumber(16)),
            "invalid USB endpoint number 16 (must be 0..=15)"
        );
        assert_eq!(format!("{ep3}"), "3");

        let in_ep = EndpointAddress::new_in(ep3);
        assert_eq!(in_ep, EndpointAddress::new(ep3, fusb_descriptor::EndpointDirection::In));
        assert_eq!(in_ep.get(), 0x83);
        assert_eq!(in_ep.number(), ep3);
        assert!(!in_ep.is_control());
        assert_eq!(in_ep.direction(), fusb_descriptor::EndpointDirection::In);
        assert_eq!(format!("{in_ep}"), "0x83");
        assert_eq!(format!("{in_ep:#04x}"), "0x83");

        let ep2 = EndpointNumber::new(2).unwrap();
        let out_ep = EndpointAddress::new_out(ep2);
        assert_eq!(out_ep, EndpointAddress::new(ep2, fusb_descriptor::EndpointDirection::Out));
        assert_eq!(u8::from(out_ep), 0x02);
        assert_eq!(out_ep.number(), ep2);
        assert!(!out_ep.is_control());
        assert_eq!(out_ep.direction(), fusb_descriptor::EndpointDirection::Out);
        assert_eq!(format!("{out_ep}"), "0x02");

        assert_eq!(EndpointAddress::try_from(0x83), Ok(in_ep));
        assert_eq!(EndpointAddress::try_from(0x02), Ok(out_ep));
        assert_eq!(EndpointAddress::try_from(0x10), Err(InvalidEndpointAddress(0x10)));
        assert_eq!(EndpointAddress::try_from(0x71), Err(InvalidEndpointAddress(0x71)));
        assert_eq!(EndpointAddress::try_from(0x91), Err(InvalidEndpointAddress(0x91)));
        assert_eq!(
            format!("{}", InvalidEndpointAddress(0x91)),
            "invalid USB endpoint address 0x91 (reserved bits [6:4] must be zero)"
        );

        assert!(EndpointAddress::try_from(0x00).unwrap().is_control());
        assert!(EndpointAddress::try_from(0x80).unwrap().is_control());
        assert!(EndpointAddress::new_out(EndpointNumber::CONTROL).is_control());
    }

    #[test]
    fn test_string_descriptor_index_helpers() {
        assert_eq!(StringDescriptorIndex::NONE, StringDescriptorIndex::default());
        assert_eq!(StringDescriptorIndex::NONE.get(), 0);
        let idx = StringDescriptorIndex::new(5);
        assert_eq!(u8::from(idx), 5);
        assert_eq!(StringDescriptorIndex::from(5), idx);
        assert_eq!(format!("{idx}"), "5");
    }

    #[test]
    fn test_setup_request_type_helpers() {
        let class_intf_in = SetupRequestType::new(
            fusb_descriptor::EndpointDirection::In,
            fusb_descriptor::RequestType::Class,
            fusb_descriptor::RequestRecipient::Interface,
        );
        assert_eq!(class_intf_in.get(), 0xa1);
        assert_eq!(u8::from(class_intf_in), 0xa1);
        assert_eq!(SetupRequestType::from_raw(0xa1), class_intf_in);
        assert_eq!(class_intf_in.direction(), fusb_descriptor::EndpointDirection::In);
        assert_eq!(class_intf_in.request_type(), fusb_descriptor::RequestType::Class);
        assert_eq!(class_intf_in.recipient(), fusb_descriptor::RequestRecipient::Interface);
        assert_eq!(format!("{class_intf_in}"), "0xa1");
        assert_eq!(format!("{class_intf_in:#04x}"), "0xa1");

        let vendor_dev_out = SetupRequestType::new(
            fusb_descriptor::EndpointDirection::Out,
            fusb_descriptor::RequestType::Vendor,
            fusb_descriptor::RequestRecipient::Device,
        );
        assert_eq!(vendor_dev_out.get(), 0x40);
        assert_eq!(vendor_dev_out.direction(), fusb_descriptor::EndpointDirection::Out);
        assert_eq!(vendor_dev_out.request_type(), fusb_descriptor::RequestType::Vendor);
        assert_eq!(vendor_dev_out.recipient(), fusb_descriptor::RequestRecipient::Device);

        let std_ep_out = SetupRequestType::from_raw(0x02);
        assert_eq!(std_ep_out.direction(), fusb_descriptor::EndpointDirection::Out);
        assert_eq!(std_ep_out.request_type(), fusb_descriptor::RequestType::Standard);
        assert_eq!(std_ep_out.recipient(), fusb_descriptor::RequestRecipient::Endpoint);

        let unknown = SetupRequestType::from_raw(0xff);
        assert_eq!(unknown.get(), 0xff);
        assert_eq!(unknown.direction(), fusb_descriptor::EndpointDirection::In);
        assert!(unknown.request_type().is_unknown());
        assert_eq!(unknown.request_type().into_primitive(), 0x60);
        assert!(unknown.recipient().is_unknown());
        assert_eq!(unknown.recipient().into_primitive(), 0x1f);
    }

    #[test]
    fn test_polling_interval_helpers() {
        assert_eq!(PollingInterval::UNUSED, PollingInterval::default());
        assert_eq!(PollingInterval::UNUSED.get(), 0);
        assert_eq!(PollingInterval::UNUSED.as_frames(), None);
        assert_eq!(PollingInterval::UNUSED.as_hs_microframes(), None);
        assert_eq!(PollingInterval::UNUSED.as_hs_duration(), None);

        let frames = PollingInterval::from_frames(NonZeroU8::new(10).unwrap());
        assert_eq!(frames.get(), 10);
        assert_eq!(frames.as_frames(), NonZeroU8::new(10));
        assert_eq!(format!("{frames}"), "10");

        let one_uframe = PollingInterval::from_hs_microframes(1).unwrap();
        assert_eq!(one_uframe.get(), 1);
        assert_eq!(one_uframe.as_hs_microframes(), Some(1));
        assert_eq!(one_uframe.as_hs_duration(), Some(Duration::from_micros(125)));
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_micros(125)), Some(one_uframe));

        let sixteen_ms = PollingInterval::from_hs_duration(Duration::from_millis(16)).unwrap();
        assert_eq!(sixteen_ms.get(), 8);
        assert_eq!(sixteen_ms.as_hs_microframes(), Some(128));
        assert_eq!(sixteen_ms.as_hs_duration(), Some(Duration::from_millis(16)));
        assert_eq!(PollingInterval::from_hs_microframes(128), Some(sixteen_ms));

        let max_hs = PollingInterval::from_hs_microframes(32768).unwrap();
        assert_eq!(max_hs.get(), 16);
        assert_eq!(max_hs.as_hs_microframes(), Some(32768));
        assert_eq!(max_hs.as_hs_duration(), Some(Duration::from_millis(4096)));
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_millis(4096)), Some(max_hs));

        assert_eq!(PollingInterval::from_hs_microframes(0), None);
        assert_eq!(PollingInterval::from_hs_microframes(3), None);
        assert_eq!(PollingInterval::from_hs_duration(Duration::ZERO), None);
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_micros(200)), None);
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_millis(3)), None);
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_nanos(125_001)), None);
        assert_eq!(PollingInterval::from_hs_duration(Duration::from_millis(8192)), None);
        assert_eq!(PollingInterval::from_raw(17).as_hs_microframes(), None);
        assert_eq!(PollingInterval::from_raw(17).as_hs_duration(), None);
        assert_eq!(u8::from(PollingInterval::from_raw(8)), 8);
    }

    #[test]
    fn test_max_packet_size_helpers() {
        assert_eq!(MaxPacketSize::LOW_SPEED_MAX.max_packet_bytes(), 8);
        assert_eq!(MaxPacketSize::FULL_SPEED_BULK.max_packet_bytes(), 64);
        assert_eq!(MaxPacketSize::HIGH_SPEED_BULK.max_packet_bytes(), 512);
        assert_eq!(MaxPacketSize::SUPER_SPEED_BULK.max_packet_bytes(), 1024);
        assert_eq!(MaxPacketSize::HIGH_SPEED_BULK.get(), 512);
        assert_eq!(format!("{}", MaxPacketSize::HIGH_SPEED_BULK), "512");

        let intr16 = MaxPacketSize::new(16).unwrap();
        assert_eq!(intr16.get(), 16);
        assert_eq!(intr16.max_packet_bytes(), 16);
        assert_eq!(intr16.additional_transactions(), 0);
        assert_eq!(intr16.transactions_per_microframe(), 1);
        assert_eq!(MaxPacketSize::try_from(16), Ok(intr16));

        let hs_isoc = MaxPacketSize::with_additional_transactions(1024, 2).unwrap();
        assert_eq!(hs_isoc.get(), 1024 | (2 << 11));
        assert_eq!(hs_isoc.max_packet_bytes(), 1024);
        assert_eq!(hs_isoc.additional_transactions(), 2);
        assert_eq!(hs_isoc.transactions_per_microframe(), 3);
        assert_eq!(MaxPacketSize::try_from(1024 | (2 << 11)), Ok(hs_isoc));
        assert_eq!(format!("{hs_isoc}"), "1024 (3x/uframe)");

        assert_eq!(MaxPacketSize::new(1025), None);
        assert_eq!(MaxPacketSize::with_additional_transactions(512, 3), None);

        // Payload size > 1024.
        assert_eq!(MaxPacketSize::try_from(1025), Err(InvalidMaxPacketSize(1025)));
        assert_eq!(MaxPacketSize::try_from(0x07ff), Err(InvalidMaxPacketSize(0x07ff)));
        // 4 transactions/microframe (bits [12:11] == 0b11).
        assert_eq!(
            MaxPacketSize::try_from(0x1800 | 0x0200),
            Err(InvalidMaxPacketSize(0x1800 | 0x0200))
        );
        // Reserved bits [15:13] set.
        assert_eq!(
            MaxPacketSize::try_from(0x2000 | 0x0200),
            Err(InvalidMaxPacketSize(0x2000 | 0x0200))
        );
        assert_eq!(MaxPacketSize::try_from(0xffff), Err(InvalidMaxPacketSize(0xffff)));
        assert_eq!(
            format!("{}", InvalidMaxPacketSize(0x2200)),
            "invalid USB wMaxPacketSize 0x2200 (reserved bits [15:13] must be zero, size <= 1024, additional transactions <= 2)"
        );
    }

    #[test]
    fn test_vmo_id_helpers() {
        let base = VmoId::new(100);
        assert_eq!(base.get(), 100);
        assert_eq!(u64::from(base), 100);
        assert_eq!(VmoId::from(100), base);
        assert_eq!(base.checked_add(5), Some(VmoId::new(105)));
        assert_eq!(VmoId::new(u64::MAX).checked_add(1), None);
        assert_eq!(VmoId::new(105).checked_sub(base), Some(5));
        assert_eq!(VmoId::new(99).checked_sub(base), None);
        assert_eq!(format!("{base}"), "100");
    }
}
