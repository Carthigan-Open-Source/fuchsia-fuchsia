// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-copy USB 2.0 standard wire descriptor types and builders.
//!
//! Each standard descriptor is represented as a pair of types:
//! - A raw wire type (`RawInterfaceDescriptor`, `RawEndpointDescriptor`,
//!   `RawInterfaceAssocDescriptor`) that derives [`zerocopy::FromBytes`] for unvalidated zero-copy
//!   overlay parsing from untrusted byte slices.
//! - A validated `#[repr(transparent)]` wrapper (`InterfaceDescriptor`, `EndpointDescriptor`,
//!   `InterfaceAssocDescriptor`) that does **not** derive [`zerocopy::FromBytes`] and enforces
//!   header and bitfield invariants on construction (via its builder, `try_from_raw`, `TryFrom`,
//!   or `try_from_bytes`), while still deriving [`zerocopy::IntoBytes`] for zero-copy
//!   serialization.

use crate::{
    AlternateSetting, EndpointAddress, InterfaceNumber, InvalidEndpointAddress,
    InvalidMaxPacketSize, MaxPacketSize, PollingInterval, StringDescriptorIndex,
};
use fidl_fuchsia_hardware_usb_descriptor_common as fusb_descriptor;
use zerocopy::byteorder::little_endian::U16;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Error returned when raw wire bytes do not form a valid standard USB 2.0 descriptor.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidDescriptor {
    /// Input slice length did not match the descriptor's fixed wire size.
    #[error("invalid USB descriptor slice length {actual} (expected {expected})")]
    WrongSliceLength {
        /// Expected fixed descriptor size in bytes.
        expected: usize,
        /// Actual byte length of the input slice.
        actual: usize,
    },
    /// `bLength` header byte did not match the descriptor's fixed wire size.
    #[error("invalid USB descriptor bLength {actual} (expected {expected})")]
    InvalidLength {
        /// Expected `bLength` value.
        expected: u8,
        /// Observed `bLength` byte.
        actual: u8,
    },
    /// `bDescriptorType` header byte did not match the expected descriptor type.
    #[error("invalid USB descriptor bDescriptorType {actual:#04x} (expected {expected:#04x})")]
    InvalidDescriptorType {
        /// Expected `bDescriptorType` value.
        expected: u8,
        /// Observed `bDescriptorType` byte.
        actual: u8,
    },
    /// Endpoint descriptor contained an invalid `bEndpointAddress` byte.
    #[error(transparent)]
    InvalidEndpointAddress(#[from] InvalidEndpointAddress),
    /// Endpoint descriptor contained an invalid `wMaxPacketSize` value.
    #[error(transparent)]
    InvalidMaxPacketSize(#[from] InvalidMaxPacketSize),
}

/// A USB wire descriptor that can be viewed as its serialized bytes.
pub trait Descriptor {
    /// Returns the raw wire bytes of this descriptor.
    fn as_descriptor_bytes(&self) -> &[u8];
}

impl<T: Descriptor + ?Sized> Descriptor for &T {
    fn as_descriptor_bytes(&self) -> &[u8] {
        (**self).as_descriptor_bytes()
    }
}

/// Serializes a sequence of USB descriptors into a single contiguous wire byte buffer.
///
/// Precomputes the exact total byte length from the descriptors before allocating, so callers do
/// not need to compute `size_of::<...>()` manually.
pub fn serialize_descriptors<D: Descriptor>(
    descriptors: impl IntoIterator<Item = D, IntoIter: Clone>,
) -> Vec<u8> {
    let iter = descriptors.into_iter();
    let total_len = iter.clone().map(|d| d.as_descriptor_bytes().len()).sum();
    let mut buf = Vec::with_capacity(total_len);
    for d in iter {
        buf.extend_from_slice(d.as_descriptor_bytes());
    }
    buf
}

/// Unvalidated USB 2.0 Standard Interface Descriptor wire layout (9 bytes, USB 2.0 Table 9-12).
///
/// Use [`InterfaceDescriptor::try_from`] or [`InterfaceDescriptor::try_from_bytes`] to validate
/// `bLength` and `bDescriptorType`.
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct RawInterfaceDescriptor {
    /// 8-bit descriptor length in bytes (`bLength`).
    length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit interface number (`bInterfaceNumber`).
    interface_number: InterfaceNumber,
    /// 8-bit alternate setting index (`bAlternateSetting`).
    alternate_setting: AlternateSetting,
    /// 8-bit number of endpoints (`bNumEndpoints`).
    num_endpoints: u8,
    /// 8-bit USB interface class (`bInterfaceClass`).
    interface_class: u8,
    /// 8-bit USB interface subclass (`bInterfaceSubClass`).
    interface_subclass: u8,
    /// 8-bit USB interface protocol (`bInterfaceProtocol`).
    interface_protocol: u8,
    /// 8-bit string descriptor index (`iInterface`).
    interface_str_idx: StringDescriptorIndex,
}

impl RawInterfaceDescriptor {
    /// Returns the raw wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.descriptor_type
    }

    /// Returns the interface number (`bInterfaceNumber`).
    pub const fn interface_number(&self) -> InterfaceNumber {
        self.interface_number
    }

    /// Returns the alternate setting index (`bAlternateSetting`).
    pub const fn alternate_setting(&self) -> AlternateSetting {
        self.alternate_setting
    }

    /// Returns the number of endpoints (`bNumEndpoints`).
    pub const fn num_endpoints(&self) -> u8 {
        self.num_endpoints
    }

    /// Returns the raw interface class code (`bInterfaceClass`).
    pub const fn interface_class(&self) -> u8 {
        self.interface_class
    }

    /// Returns the raw interface subclass code (`bInterfaceSubClass`).
    pub const fn interface_subclass(&self) -> u8 {
        self.interface_subclass
    }

    /// Returns the raw interface protocol code (`bInterfaceProtocol`).
    pub const fn interface_protocol(&self) -> u8 {
        self.interface_protocol
    }

    /// Returns the interface string descriptor index (`iInterface`).
    pub const fn interface_str_idx(&self) -> StringDescriptorIndex {
        self.interface_str_idx
    }
}

/// Validated USB 2.0 Standard Interface Descriptor (9 bytes, USB 2.0 Table 9-12).
///
/// Guaranteed to have `bLength == 9` and `bDescriptorType == DescriptorType::Interface`.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, IntoBytes, Immutable, KnownLayout, Unaligned)]
pub struct InterfaceDescriptor(RawInterfaceDescriptor);

impl InterfaceDescriptor {
    /// Validates a [`RawInterfaceDescriptor`] into an [`InterfaceDescriptor`].
    pub const fn try_from_raw(raw: RawInterfaceDescriptor) -> Result<Self, InvalidDescriptor> {
        const EXPECTED_LEN: u8 = size_of::<RawInterfaceDescriptor>() as u8;
        const EXPECTED_TYPE: u8 = fusb_descriptor::DescriptorType::Interface.into_primitive();
        if raw.length != EXPECTED_LEN {
            return Err(InvalidDescriptor::InvalidLength {
                expected: EXPECTED_LEN,
                actual: raw.length,
            });
        }
        if raw.descriptor_type != EXPECTED_TYPE {
            return Err(InvalidDescriptor::InvalidDescriptorType {
                expected: EXPECTED_TYPE,
                actual: raw.descriptor_type,
            });
        }
        Ok(Self(raw))
    }

    /// Parses and validates an [`InterfaceDescriptor`] from an exact 9-byte wire slice.
    pub fn try_from_bytes(bytes: &[u8]) -> Result<Self, InvalidDescriptor> {
        let raw = RawInterfaceDescriptor::read_from_bytes(bytes).map_err(|_| {
            InvalidDescriptor::WrongSliceLength {
                expected: size_of::<RawInterfaceDescriptor>(),
                actual: bytes.len(),
            }
        })?;
        Self::try_from_raw(raw)
    }

    /// Returns the underlying raw wire descriptor view.
    pub const fn as_raw(&self) -> &RawInterfaceDescriptor {
        &self.0
    }

    /// Returns the wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.0.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.0.descriptor_type
    }

    /// Returns the interface number (`bInterfaceNumber`).
    pub const fn interface_number(&self) -> InterfaceNumber {
        self.0.interface_number
    }

    /// Returns the alternate setting index (`bAlternateSetting`).
    pub const fn alternate_setting(&self) -> AlternateSetting {
        self.0.alternate_setting
    }

    /// Returns the number of endpoints used by this interface (`bNumEndpoints`).
    pub const fn num_endpoints(&self) -> u8 {
        self.0.num_endpoints
    }

    /// Returns the USB interface class (`bInterfaceClass`).
    pub fn interface_class(&self) -> fusb_descriptor::UsbClass {
        fusb_descriptor::UsbClass::from_primitive_allow_unknown(self.0.interface_class)
    }

    /// Returns the raw interface subclass code (`bInterfaceSubClass`).
    pub const fn interface_subclass(&self) -> u8 {
        self.0.interface_subclass
    }

    /// Returns the raw interface protocol code (`bInterfaceProtocol`).
    pub const fn interface_protocol(&self) -> u8 {
        self.0.interface_protocol
    }

    /// Returns the interface string descriptor index (`iInterface`).
    pub const fn interface_str_idx(&self) -> StringDescriptorIndex {
        self.0.interface_str_idx
    }
}

impl TryFrom<RawInterfaceDescriptor> for InterfaceDescriptor {
    type Error = InvalidDescriptor;

    fn try_from(raw: RawInterfaceDescriptor) -> Result<Self, Self::Error> {
        Self::try_from_raw(raw)
    }
}

impl From<InterfaceDescriptor> for RawInterfaceDescriptor {
    fn from(desc: InterfaceDescriptor) -> Self {
        desc.0
    }
}

impl Descriptor for InterfaceDescriptor {
    fn as_descriptor_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Parameters for constructing a USB 2.0 [`InterfaceDescriptor`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct InterfaceDescriptorBuilder {
    /// Interface number (`bInterfaceNumber`).
    pub interface_number: InterfaceNumber,
    /// Alternate setting index (`bAlternateSetting`).
    pub alternate_setting: AlternateSetting,
    /// Number of endpoints used by this interface (`bNumEndpoints`).
    pub num_endpoints: u8,
    /// USB interface class (`bInterfaceClass`).
    pub interface_class: fusb_descriptor::UsbClass,
    /// USB interface subclass (`bInterfaceSubClass`).
    pub interface_subclass: u8,
    /// USB interface protocol (`bInterfaceProtocol`).
    pub interface_protocol: u8,
    /// String descriptor index (`iInterface`).
    pub interface_str_idx: StringDescriptorIndex,
}

impl InterfaceDescriptorBuilder {
    /// Builds an [`InterfaceDescriptor`] with standard `bLength` and `bDescriptorType`.
    pub const fn build(self) -> InterfaceDescriptor {
        InterfaceDescriptor(RawInterfaceDescriptor {
            length: size_of::<RawInterfaceDescriptor>() as u8,
            descriptor_type: fusb_descriptor::DescriptorType::Interface.into_primitive(),
            interface_number: self.interface_number,
            alternate_setting: self.alternate_setting,
            num_endpoints: self.num_endpoints,
            interface_class: self.interface_class.into_primitive(),
            interface_subclass: self.interface_subclass,
            interface_protocol: self.interface_protocol,
            interface_str_idx: self.interface_str_idx,
        })
    }
}

/// Unvalidated USB 2.0 Standard Endpoint Descriptor wire layout (7 bytes, USB 2.0 Table 9-13).
///
/// Use [`EndpointDescriptor::try_from`] or [`EndpointDescriptor::try_from_bytes`] to validate
/// `bLength`, `bDescriptorType`, `bEndpointAddress`, and `wMaxPacketSize`.
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct RawEndpointDescriptor {
    /// 8-bit descriptor length in bytes (`bLength`).
    length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit endpoint address and direction (`bEndpointAddress`).
    endpoint_address: u8,
    /// 8-bit transfer type attributes (`bmAttributes`).
    attributes: u8,
    /// 16-bit maximum packet size bitfield (`wMaxPacketSize`).
    max_packet_size: U16,
    /// 8-bit polling interval (`bInterval`).
    interval: PollingInterval,
}

impl RawEndpointDescriptor {
    /// Returns the raw wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.descriptor_type
    }

    /// Returns the raw `bEndpointAddress` byte without validating reserved bits.
    pub const fn endpoint_address(&self) -> u8 {
        self.endpoint_address
    }

    /// Returns the raw endpoint attribute bits (`bmAttributes`).
    pub const fn attributes(&self) -> u8 {
        self.attributes
    }

    /// Returns the raw 16-bit `wMaxPacketSize` value without validating bitfield bounds.
    pub const fn max_packet_size(&self) -> u16 {
        self.max_packet_size.get()
    }

    /// Returns the polling interval (`bInterval`).
    pub const fn interval(&self) -> PollingInterval {
        self.interval
    }
}

/// Validated USB 2.0 Standard Endpoint Descriptor (7 bytes, USB 2.0 Table 9-13).
///
/// Guaranteed to have `bLength == 7`, `bDescriptorType == DescriptorType::Endpoint`, a valid
/// [`EndpointAddress`], and a valid [`MaxPacketSize`].
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, IntoBytes, Immutable, KnownLayout, Unaligned)]
pub struct EndpointDescriptor(RawEndpointDescriptor);

impl EndpointDescriptor {
    /// Validates a [`RawEndpointDescriptor`] into an [`EndpointDescriptor`].
    pub const fn try_from_raw(raw: RawEndpointDescriptor) -> Result<Self, InvalidDescriptor> {
        const EXPECTED_LEN: u8 = size_of::<RawEndpointDescriptor>() as u8;
        const EXPECTED_TYPE: u8 = fusb_descriptor::DescriptorType::Endpoint.into_primitive();
        if raw.length != EXPECTED_LEN {
            return Err(InvalidDescriptor::InvalidLength {
                expected: EXPECTED_LEN,
                actual: raw.length,
            });
        }
        if raw.descriptor_type != EXPECTED_TYPE {
            return Err(InvalidDescriptor::InvalidDescriptorType {
                expected: EXPECTED_TYPE,
                actual: raw.descriptor_type,
            });
        }
        if let Err(err) = EndpointAddress::try_from_u8(raw.endpoint_address) {
            return Err(InvalidDescriptor::InvalidEndpointAddress(err));
        }
        if let Err(err) = MaxPacketSize::try_from_u16(raw.max_packet_size.get()) {
            return Err(InvalidDescriptor::InvalidMaxPacketSize(err));
        }
        Ok(Self(raw))
    }

    /// Parses and validates an [`EndpointDescriptor`] from an exact 7-byte wire slice.
    pub fn try_from_bytes(bytes: &[u8]) -> Result<Self, InvalidDescriptor> {
        let raw = RawEndpointDescriptor::read_from_bytes(bytes).map_err(|_| {
            InvalidDescriptor::WrongSliceLength {
                expected: size_of::<RawEndpointDescriptor>(),
                actual: bytes.len(),
            }
        })?;
        Self::try_from_raw(raw)
    }

    /// Returns the underlying raw wire descriptor view.
    pub const fn as_raw(&self) -> &RawEndpointDescriptor {
        &self.0
    }

    /// Returns the wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.0.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.0.descriptor_type
    }

    /// Returns the validated endpoint address including direction bit (`bEndpointAddress`).
    pub const fn endpoint_address(&self) -> EndpointAddress {
        EndpointAddress::from_u8(self.0.endpoint_address)
            .expect("endpoint_address is validated when constructing EndpointDescriptor")
    }

    /// Returns the raw endpoint attribute bits (`bmAttributes`).
    pub const fn attributes(&self) -> u8 {
        self.0.attributes
    }

    /// Returns the endpoint transfer type encoded in `bmAttributes` bits `[1:0]`.
    pub const fn transfer_type(&self) -> fusb_descriptor::EndpointType {
        const CONTROL: u8 = fusb_descriptor::EndpointType::Control.into_primitive();
        const ISOCHRONOUS: u8 = fusb_descriptor::EndpointType::Isochronous.into_primitive();
        const BULK: u8 = fusb_descriptor::EndpointType::Bulk.into_primitive();
        const INTERRUPT: u8 = fusb_descriptor::EndpointType::Interrupt.into_primitive();
        match self.0.attributes & fusb_descriptor::ENDPOINT_TYPE_MASK {
            CONTROL => fusb_descriptor::EndpointType::Control,
            ISOCHRONOUS => fusb_descriptor::EndpointType::Isochronous,
            BULK => fusb_descriptor::EndpointType::Bulk,
            INTERRUPT => fusb_descriptor::EndpointType::Interrupt,
            _ => panic!("ENDPOINT_TYPE_MASK only permits values 0..=3"),
        }
    }

    /// Returns the validated maximum packet size bitfield (`wMaxPacketSize`).
    pub const fn max_packet_size(&self) -> MaxPacketSize {
        MaxPacketSize::from_u16(self.0.max_packet_size.get())
            .expect("max_packet_size is validated when constructing EndpointDescriptor")
    }

    /// Returns the polling interval (`bInterval`).
    pub const fn interval(&self) -> PollingInterval {
        self.0.interval
    }
}

impl TryFrom<RawEndpointDescriptor> for EndpointDescriptor {
    type Error = InvalidDescriptor;

    fn try_from(raw: RawEndpointDescriptor) -> Result<Self, Self::Error> {
        Self::try_from_raw(raw)
    }
}

impl From<EndpointDescriptor> for RawEndpointDescriptor {
    fn from(desc: EndpointDescriptor) -> Self {
        desc.0
    }
}

impl Descriptor for EndpointDescriptor {
    fn as_descriptor_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Parameters for constructing a USB 2.0 [`EndpointDescriptor`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EndpointDescriptorBuilder {
    /// Endpoint address including direction bit (`bEndpointAddress`).
    pub endpoint_address: EndpointAddress,
    /// Endpoint transfer type encoded in `bmAttributes` bits `[1:0]`.
    pub transfer_type: fusb_descriptor::EndpointType,
    /// Maximum packet size bitfield (`wMaxPacketSize`).
    pub max_packet_size: MaxPacketSize,
    /// Polling interval (`bInterval`).
    pub interval: PollingInterval,
}

impl EndpointDescriptorBuilder {
    /// Builds an [`EndpointDescriptor`] with standard `bLength` and `bDescriptorType`.
    pub const fn build(self) -> EndpointDescriptor {
        EndpointDescriptor(RawEndpointDescriptor {
            length: size_of::<RawEndpointDescriptor>() as u8,
            descriptor_type: fusb_descriptor::DescriptorType::Endpoint.into_primitive(),
            endpoint_address: self.endpoint_address.get(),
            attributes: self.transfer_type.into_primitive(),
            max_packet_size: U16::new(self.max_packet_size.get()),
            interval: self.interval,
        })
    }
}

/// Unvalidated USB 2.0 Interface Association Descriptor wire layout (8 bytes, IAD ECN Table 9-Z).
///
/// Use [`InterfaceAssocDescriptor::try_from`] or [`InterfaceAssocDescriptor::try_from_bytes`] to
/// validate `bLength` and `bDescriptorType`.
#[repr(C)]
#[derive(
    Copy, Clone, Debug, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout, Unaligned,
)]
pub struct RawInterfaceAssocDescriptor {
    /// 8-bit descriptor length in bytes (`bLength`).
    length: u8,
    /// 8-bit descriptor type (`bDescriptorType`).
    descriptor_type: u8,
    /// 8-bit first associated interface number (`bFirstInterface`).
    first_interface: InterfaceNumber,
    /// 8-bit number of contiguous interfaces (`bInterfaceCount`).
    interface_count: u8,
    /// 8-bit function class code (`bFunctionClass`).
    function_class: u8,
    /// 8-bit function subclass code (`bFunctionSubClass`).
    function_subclass: u8,
    /// 8-bit function protocol code (`bFunctionProtocol`).
    function_protocol: u8,
    /// 8-bit function string descriptor index (`iFunction`).
    function_str_idx: StringDescriptorIndex,
}

impl RawInterfaceAssocDescriptor {
    /// Returns the raw wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.descriptor_type
    }

    /// Returns the first associated interface number (`bFirstInterface`).
    pub const fn first_interface(&self) -> InterfaceNumber {
        self.first_interface
    }

    /// Returns the number of contiguous associated interfaces (`bInterfaceCount`).
    pub const fn interface_count(&self) -> u8 {
        self.interface_count
    }

    /// Returns the raw function class code (`bFunctionClass`).
    pub const fn function_class(&self) -> u8 {
        self.function_class
    }

    /// Returns the raw function subclass code (`bFunctionSubClass`).
    pub const fn function_subclass(&self) -> u8 {
        self.function_subclass
    }

    /// Returns the raw function protocol code (`bFunctionProtocol`).
    pub const fn function_protocol(&self) -> u8 {
        self.function_protocol
    }

    /// Returns the function string descriptor index (`iFunction`).
    pub const fn function_str_idx(&self) -> StringDescriptorIndex {
        self.function_str_idx
    }
}

/// Validated USB 2.0 Interface Association Descriptor (8 bytes, IAD ECN Table 9-Z).
///
/// Guaranteed to have `bLength == 8` and
/// `bDescriptorType == DescriptorType::InterfaceAssociation`.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq, IntoBytes, Immutable, KnownLayout, Unaligned)]
pub struct InterfaceAssocDescriptor(RawInterfaceAssocDescriptor);

impl InterfaceAssocDescriptor {
    /// Validates a [`RawInterfaceAssocDescriptor`] into an [`InterfaceAssocDescriptor`].
    pub const fn try_from_raw(raw: RawInterfaceAssocDescriptor) -> Result<Self, InvalidDescriptor> {
        const EXPECTED_LEN: u8 = size_of::<RawInterfaceAssocDescriptor>() as u8;
        const EXPECTED_TYPE: u8 =
            fusb_descriptor::DescriptorType::InterfaceAssociation.into_primitive();
        if raw.length != EXPECTED_LEN {
            return Err(InvalidDescriptor::InvalidLength {
                expected: EXPECTED_LEN,
                actual: raw.length,
            });
        }
        if raw.descriptor_type != EXPECTED_TYPE {
            return Err(InvalidDescriptor::InvalidDescriptorType {
                expected: EXPECTED_TYPE,
                actual: raw.descriptor_type,
            });
        }
        Ok(Self(raw))
    }

    /// Parses and validates an [`InterfaceAssocDescriptor`] from an exact 8-byte wire slice.
    pub fn try_from_bytes(bytes: &[u8]) -> Result<Self, InvalidDescriptor> {
        let raw = RawInterfaceAssocDescriptor::read_from_bytes(bytes).map_err(|_| {
            InvalidDescriptor::WrongSliceLength {
                expected: size_of::<RawInterfaceAssocDescriptor>(),
                actual: bytes.len(),
            }
        })?;
        Self::try_from_raw(raw)
    }

    /// Returns the underlying raw wire descriptor view.
    pub const fn as_raw(&self) -> &RawInterfaceAssocDescriptor {
        &self.0
    }

    /// Returns the wire byte length (`bLength`).
    pub const fn length(&self) -> u8 {
        self.0.length
    }

    /// Returns the raw descriptor type (`bDescriptorType`).
    pub const fn descriptor_type(&self) -> u8 {
        self.0.descriptor_type
    }

    /// Returns the first associated interface number (`bFirstInterface`).
    pub const fn first_interface(&self) -> InterfaceNumber {
        self.0.first_interface
    }

    /// Returns the number of contiguous associated interfaces (`bInterfaceCount`).
    pub const fn interface_count(&self) -> u8 {
        self.0.interface_count
    }

    /// Returns the USB function class (`bFunctionClass`).
    pub fn function_class(&self) -> fusb_descriptor::UsbClass {
        fusb_descriptor::UsbClass::from_primitive_allow_unknown(self.0.function_class)
    }

    /// Returns the raw function subclass code (`bFunctionSubClass`).
    pub const fn function_subclass(&self) -> u8 {
        self.0.function_subclass
    }

    /// Returns the raw function protocol code (`bFunctionProtocol`).
    pub const fn function_protocol(&self) -> u8 {
        self.0.function_protocol
    }

    /// Returns the function string descriptor index (`iFunction`).
    pub const fn function_str_idx(&self) -> StringDescriptorIndex {
        self.0.function_str_idx
    }
}

impl TryFrom<RawInterfaceAssocDescriptor> for InterfaceAssocDescriptor {
    type Error = InvalidDescriptor;

    fn try_from(raw: RawInterfaceAssocDescriptor) -> Result<Self, Self::Error> {
        Self::try_from_raw(raw)
    }
}

impl From<InterfaceAssocDescriptor> for RawInterfaceAssocDescriptor {
    fn from(desc: InterfaceAssocDescriptor) -> Self {
        desc.0
    }
}

impl Descriptor for InterfaceAssocDescriptor {
    fn as_descriptor_bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Parameters for constructing a USB 2.0 [`InterfaceAssocDescriptor`].
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct InterfaceAssocDescriptorBuilder {
    /// First associated interface number (`bFirstInterface`).
    pub first_interface: InterfaceNumber,
    /// Number of contiguous interfaces (`bInterfaceCount`).
    pub interface_count: u8,
    /// Function class code (`bFunctionClass`).
    pub function_class: fusb_descriptor::UsbClass,
    /// Function subclass code (`bFunctionSubClass`).
    pub function_subclass: u8,
    /// Function protocol code (`bFunctionProtocol`).
    pub function_protocol: u8,
    /// Function string descriptor index (`iFunction`).
    pub function_str_idx: StringDescriptorIndex,
}

impl InterfaceAssocDescriptorBuilder {
    /// Builds an [`InterfaceAssocDescriptor`] with standard `bLength` and `bDescriptorType`.
    pub const fn build(self) -> InterfaceAssocDescriptor {
        InterfaceAssocDescriptor(RawInterfaceAssocDescriptor {
            length: size_of::<RawInterfaceAssocDescriptor>() as u8,
            descriptor_type: fusb_descriptor::DescriptorType::InterfaceAssociation.into_primitive(),
            first_interface: self.first_interface,
            interface_count: self.interface_count,
            function_class: self.function_class.into_primitive(),
            function_subclass: self.function_subclass,
            function_protocol: self.function_protocol,
            function_str_idx: self.function_str_idx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EndpointNumber;
    use std::time::Duration;

    const CONST_INTF: InterfaceDescriptor = InterfaceDescriptorBuilder {
        interface_number: InterfaceNumber::new(2),
        alternate_setting: AlternateSetting::new(1),
        num_endpoints: 2,
        interface_class: fusb_descriptor::UsbClass::Cdc,
        interface_subclass: 0x0d,
        interface_protocol: 0x01,
        interface_str_idx: StringDescriptorIndex::new(4),
    }
    .build();

    const CONST_EP: EndpointDescriptor = EndpointDescriptorBuilder {
        endpoint_address: EndpointAddress::new_in(EndpointNumber::new(1).unwrap()),
        transfer_type: fusb_descriptor::EndpointType::Bulk,
        max_packet_size: MaxPacketSize::HIGH_SPEED_BULK,
        interval: PollingInterval::from_hs_duration(Duration::from_millis(16)).unwrap(),
    }
    .build();

    const CONST_IAD: InterfaceAssocDescriptor = InterfaceAssocDescriptorBuilder {
        first_interface: InterfaceNumber::new(3),
        interface_count: 2,
        function_class: fusb_descriptor::UsbClass::Comm,
        function_subclass: 0x0d,
        function_protocol: 0x00,
        function_str_idx: StringDescriptorIndex::NONE,
    }
    .build();

    #[test]
    fn test_interface_descriptor_wire_layout() {
        assert_eq!(size_of::<RawInterfaceDescriptor>(), 9);
        assert_eq!(size_of::<InterfaceDescriptor>(), 9);
        assert_eq!(CONST_INTF.as_bytes(), &[9, 4, 2, 1, 2, 0x0a, 0x0d, 0x01, 4]);

        let raw = RawInterfaceDescriptor::read_from_bytes(CONST_INTF.as_bytes()).expect("raw");
        assert_eq!(&raw, CONST_INTF.as_raw());
        assert_eq!(raw.interface_class(), 0x0a);
        assert_eq!(InterfaceDescriptor::try_from(raw), Ok(CONST_INTF));
        assert_eq!(RawInterfaceDescriptor::from(CONST_INTF), raw);

        let parsed = InterfaceDescriptor::try_from_bytes(CONST_INTF.as_bytes()).expect("parse");
        assert_eq!(parsed, CONST_INTF);
        assert_eq!(parsed.length(), 9);
        assert_eq!(parsed.descriptor_type(), 4);
        assert_eq!(parsed.interface_number(), InterfaceNumber::new(2));
        assert_eq!(parsed.alternate_setting(), AlternateSetting::new(1));
        assert_eq!(parsed.num_endpoints(), 2);
        assert_eq!(parsed.interface_class(), fusb_descriptor::UsbClass::Cdc);
        assert_eq!(parsed.interface_subclass(), 0x0d);
        assert_eq!(parsed.interface_protocol(), 0x01);
        assert_eq!(parsed.interface_str_idx(), StringDescriptorIndex::new(4));

        // Unknown class codes preserve their wire value via `from_primitive_allow_unknown`.
        let unknown_class = InterfaceDescriptor::try_from_bytes(&[9, 4, 0, 0, 0, 0xaa, 0, 0, 0])
            .expect("unknown class valid");
        assert!(unknown_class.interface_class().is_unknown());
        assert_eq!(unknown_class.interface_class().into_primitive(), 0xaa);
    }

    #[test]
    fn test_endpoint_descriptor_wire_layout() {
        assert_eq!(size_of::<RawEndpointDescriptor>(), 7);
        assert_eq!(size_of::<EndpointDescriptor>(), 7);
        let interval = PollingInterval::from_hs_duration(Duration::from_millis(16)).unwrap();
        let ep_addr = EndpointAddress::new_in(EndpointNumber::new(1).unwrap());

        assert_eq!(CONST_EP.as_bytes(), &[7, 5, 0x81, 0x02, 0x00, 0x02, 8]);
        assert_eq!(const { CONST_EP.max_packet_size() }, MaxPacketSize::HIGH_SPEED_BULK);
        assert_eq!(const { CONST_EP.endpoint_address() }, ep_addr);
        assert_eq!(const { CONST_EP.transfer_type() }, fusb_descriptor::EndpointType::Bulk);

        let raw = RawEndpointDescriptor::read_from_bytes(CONST_EP.as_bytes()).expect("raw");
        assert_eq!(&raw, CONST_EP.as_raw());
        assert_eq!(raw.endpoint_address(), 0x81);
        assert_eq!(raw.max_packet_size(), 512);
        assert_eq!(EndpointDescriptor::try_from(raw), Ok(CONST_EP));
        assert_eq!(RawEndpointDescriptor::from(CONST_EP), raw);

        let parsed = EndpointDescriptor::try_from_bytes(CONST_EP.as_bytes()).expect("parse");
        assert_eq!(parsed, CONST_EP);
        assert_eq!(parsed.length(), 7);
        assert_eq!(parsed.descriptor_type(), 5);
        assert_eq!(parsed.endpoint_address(), ep_addr);
        assert_eq!(parsed.attributes(), 0x02);
        assert_eq!(parsed.transfer_type(), fusb_descriptor::EndpointType::Bulk);
        assert_eq!(parsed.max_packet_size(), MaxPacketSize::HIGH_SPEED_BULK);
        assert_eq!(parsed.interval(), interval);
    }

    #[test]
    fn test_endpoint_descriptor_high_bandwidth_and_transfer_types() {
        // Non-zero low byte (0x55) + high byte with 2 additional transactions (0x13) => 0x1355.
        let mps = MaxPacketSize::with_additional_transactions(0x0355, 2).unwrap();
        let ep_addr = EndpointAddress::new_out(EndpointNumber::new(4).unwrap());
        let desc = EndpointDescriptorBuilder {
            endpoint_address: ep_addr,
            transfer_type: fusb_descriptor::EndpointType::Isochronous,
            max_packet_size: mps,
            interval: PollingInterval::from_hs_microframes(1).unwrap(),
        }
        .build();

        assert_eq!(desc.as_bytes(), &[7, 5, 0x04, 0x01, 0x55, 0x13, 1]);
        let parsed = EndpointDescriptor::try_from_bytes(desc.as_bytes()).expect("parse hb");
        assert_eq!(parsed, desc);
        assert_eq!(parsed.endpoint_address(), ep_addr);
        assert_eq!(parsed.transfer_type(), fusb_descriptor::EndpointType::Isochronous);
        let parsed_mps = parsed.max_packet_size();
        assert_eq!(parsed_mps, mps);
        assert_eq!(parsed_mps.max_packet_bytes(), 0x0355);
        assert_eq!(parsed_mps.additional_transactions(), 2);
        assert_eq!(parsed_mps.transactions_per_microframe(), 3);

        // Verify transfer_type() masks upper bmAttributes bits (sync/usage).
        let isoc_sync = EndpointDescriptor::try_from_bytes(&[7, 5, 0x82, 0x15, 0x40, 0x00, 1])
            .expect("isoc with sync/usage bits");
        assert_eq!(isoc_sync.transfer_type(), fusb_descriptor::EndpointType::Isochronous);
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x00, 0x00, 0x40, 0x00, 0])
                .expect("control")
                .transfer_type(),
            fusb_descriptor::EndpointType::Control
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81, 0x03, 0x10, 0x00, 4])
                .expect("interrupt")
                .transfer_type(),
            fusb_descriptor::EndpointType::Interrupt
        );
    }

    #[test]
    fn test_interface_assoc_descriptor_wire_layout() {
        assert_eq!(size_of::<RawInterfaceAssocDescriptor>(), 8);
        assert_eq!(size_of::<InterfaceAssocDescriptor>(), 8);
        assert_eq!(CONST_IAD.as_bytes(), &[8, 11, 3, 2, 0x02, 0x0d, 0x00, 0]);

        let raw =
            RawInterfaceAssocDescriptor::read_from_bytes(CONST_IAD.as_bytes()).expect("raw iad");
        assert_eq!(&raw, CONST_IAD.as_raw());
        assert_eq!(raw.function_class(), 0x02);
        assert_eq!(InterfaceAssocDescriptor::try_from(raw), Ok(CONST_IAD));
        assert_eq!(RawInterfaceAssocDescriptor::from(CONST_IAD), raw);

        let parsed = InterfaceAssocDescriptor::try_from_bytes(CONST_IAD.as_bytes()).expect("parse");
        assert_eq!(parsed, CONST_IAD);
        assert_eq!(parsed.length(), 8);
        assert_eq!(parsed.descriptor_type(), 11);
        assert_eq!(parsed.first_interface(), InterfaceNumber::new(3));
        assert_eq!(parsed.interface_count(), 2);
        assert_eq!(parsed.function_class(), fusb_descriptor::UsbClass::Comm);
        assert_eq!(parsed.function_subclass(), 0x0d);
        assert_eq!(parsed.function_protocol(), 0x00);
        assert_eq!(parsed.function_str_idx(), StringDescriptorIndex::NONE);
    }

    #[test]
    fn test_descriptor_parse_and_validation_errors() {
        // Short and oversized slices fail both `Raw*::read_from_bytes` and `try_from_bytes`.
        assert!(RawInterfaceDescriptor::read_from_bytes(&[9, 4, 0, 0, 0, 0, 0, 0]).is_err());
        assert!(RawInterfaceDescriptor::read_from_bytes(&[9, 4, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
        assert_eq!(
            InterfaceDescriptor::try_from_bytes(&[9, 4, 0]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 9, actual: 3 })
        );
        assert_eq!(
            InterfaceDescriptor::try_from_bytes(&[0; 10]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 9, actual: 10 })
        );
        assert_eq!(
            InterfaceDescriptor::try_from_bytes(&[8, 4, 0, 0, 0, 0, 0, 0, 0]),
            Err(InvalidDescriptor::InvalidLength { expected: 9, actual: 8 })
        );
        assert_eq!(
            InterfaceDescriptor::try_from_bytes(&[9, 5, 0, 0, 0, 0, 0, 0, 0]),
            Err(InvalidDescriptor::InvalidDescriptorType { expected: 4, actual: 5 })
        );

        assert!(RawEndpointDescriptor::read_from_bytes(&[7, 5, 0x81, 2, 0, 2]).is_err());
        assert!(RawEndpointDescriptor::read_from_bytes(&[7, 5, 0x81, 2, 0, 2, 0, 0]).is_err());
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 7, actual: 3 })
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81, 2, 0, 2, 0, 0]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 7, actual: 8 })
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[6, 5, 0x81, 2, 0, 2, 0]),
            Err(InvalidDescriptor::InvalidLength { expected: 7, actual: 6 })
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 4, 0x81, 2, 0, 2, 0]),
            Err(InvalidDescriptor::InvalidDescriptorType { expected: 5, actual: 4 })
        );
        // RawEndpointDescriptor can inspect bogus wire bytes while EndpointDescriptor rejects them.
        let bad_ep =
            RawEndpointDescriptor::read_from_bytes(&[7, 5, 0x91, 2, 0, 2, 0]).expect("raw ep");
        assert_eq!(bad_ep.endpoint_address(), 0x91);
        assert_eq!(
            EndpointDescriptor::try_from(bad_ep),
            Err(InvalidDescriptor::InvalidEndpointAddress(InvalidEndpointAddress(0x91)))
        );
        // Invalid wMaxPacketSize (>1024, 4x/uframe, reserved bits).
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81, 2, 0x01, 0x04, 0]),
            Err(InvalidDescriptor::InvalidMaxPacketSize(InvalidMaxPacketSize(1025)))
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81, 2, 0x00, 0x1a, 0]),
            Err(InvalidDescriptor::InvalidMaxPacketSize(InvalidMaxPacketSize(0x1a00)))
        );
        assert_eq!(
            EndpointDescriptor::try_from_bytes(&[7, 5, 0x81, 2, 0x00, 0x22, 0]),
            Err(InvalidDescriptor::InvalidMaxPacketSize(InvalidMaxPacketSize(0x2200)))
        );

        assert!(RawInterfaceAssocDescriptor::read_from_bytes(&[8, 11, 0, 2, 2, 0, 0]).is_err());
        assert!(
            RawInterfaceAssocDescriptor::read_from_bytes(&[8, 11, 0, 2, 2, 0, 0, 0, 0]).is_err()
        );
        assert_eq!(
            InterfaceAssocDescriptor::try_from_bytes(&[8, 11]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 8, actual: 2 })
        );
        assert_eq!(
            InterfaceAssocDescriptor::try_from_bytes(&[0; 9]),
            Err(InvalidDescriptor::WrongSliceLength { expected: 8, actual: 9 })
        );
        assert_eq!(
            InterfaceAssocDescriptor::try_from_bytes(&[9, 11, 0, 2, 2, 0, 0, 0]),
            Err(InvalidDescriptor::InvalidLength { expected: 8, actual: 9 })
        );
        assert_eq!(
            InterfaceAssocDescriptor::try_from_bytes(&[8, 4, 0, 2, 2, 0, 0, 0]),
            Err(InvalidDescriptor::InvalidDescriptorType { expected: 11, actual: 4 })
        );
    }

    #[test]
    fn test_serialize_descriptors() {
        let intf = InterfaceDescriptorBuilder {
            interface_number: InterfaceNumber::new(0),
            alternate_setting: AlternateSetting::DEFAULT,
            num_endpoints: 2,
            interface_class: fusb_descriptor::UsbClass::Vendor,
            interface_subclass: 0,
            interface_protocol: 1,
            interface_str_idx: StringDescriptorIndex::NONE,
        }
        .build();
        let ep_in = EndpointDescriptorBuilder {
            endpoint_address: EndpointAddress::new_in(EndpointNumber::new(1).unwrap()),
            transfer_type: fusb_descriptor::EndpointType::Bulk,
            max_packet_size: MaxPacketSize::HIGH_SPEED_BULK,
            interval: PollingInterval::UNUSED,
        }
        .build();
        let ep_out = EndpointDescriptorBuilder {
            endpoint_address: EndpointAddress::new_out(EndpointNumber::new(1).unwrap()),
            transfer_type: fusb_descriptor::EndpointType::Bulk,
            max_packet_size: MaxPacketSize::HIGH_SPEED_BULK,
            interval: PollingInterval::UNUSED,
        }
        .build();

        let expected: Vec<u8> = [intf.as_bytes(), ep_in.as_bytes(), ep_out.as_bytes()].concat();

        let from_array = serialize_descriptors([&intf as &dyn Descriptor, &ep_in, &ep_out]);
        assert_eq!(from_array, expected);

        let eps = [ep_in, ep_out];
        let from_chained = serialize_descriptors(
            std::iter::once(&intf as &dyn Descriptor)
                .chain(eps.iter().map(|ep| ep as &dyn Descriptor)),
        );
        assert_eq!(from_chained, expected);
        assert_eq!(
            serialize_descriptors(eps.as_slice()),
            [ep_in.as_bytes(), ep_out.as_bytes()].concat()
        );
        assert_eq!(serialize_descriptors(eps), [ep_in.as_bytes(), ep_out.as_bytes()].concat());
        assert_eq!(serialize_descriptors(std::iter::empty::<&dyn Descriptor>()), Vec::<u8>::new());
    }
}
