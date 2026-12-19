// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#![warn(missing_docs, unsafe_op_in_unsafe_fn)]
//! A transport-agnostic library for implementing a vsock bridge over a usb bulk device.

mod connection;
mod packet;
/// In-memory byte transport implementations.
pub mod transport;

pub use connection::*;
pub use packet::*;
pub use transport::MpscTransport;

/// Default USB transfer MTU (in bytes) used by protocol versions V0 through V2 and as the minimum
/// negotiable MTU in protocol version V3.
pub const DEFAULT_MTU: usize = 1024;

/// Maximum negotiable USB transfer MTU (in bytes) in protocol version V3.
pub const MAX_MTU: usize = 256 * 1024;

/// Protocol version. This determines what features a connection supports.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum ProtocolVersion {
    /// Protocol version 0
    V0,
    /// Protocol version 1
    V1,
    /// Protocol version 2
    V2,
    /// Protocol version 3 (adds MTU negotiation in the sync handshake)
    V3,
}

impl ProtocolVersion {
    /// The latest protocol version.
    pub const LATEST: ProtocolVersion = ProtocolVersion::V3;

    /// Whether we support the pause protocol message.
    pub(crate) fn has_pause_packets(&self) -> bool {
        !matches!(self, ProtocolVersion::V0)
    }

    fn as_u32(&self) -> u32 {
        match self {
            ProtocolVersion::V0 => 0,
            ProtocolVersion::V1 => 1,
            ProtocolVersion::V2 => 2,
            ProtocolVersion::V3 => 3,
        }
    }
}

impl std::fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_u32())
    }
}

/// Magic payload of a sync packet, encoding a known protocol version, an
/// optional 32-bit nonce, and (for version 3) a negotiated USB transfer MTU.
///
/// Wire formats:
/// - Version 0: `vsock:0`
/// - Version 1: `vsock:1`
/// - Version 2: `vsock:2:<nonce>` (hexadecimal 32-bit nonce; `vsock:2:0` is a reset)
/// - Version 3: `vsock:3:<nonce>:<mtu>` (hexadecimal non-zero 32-bit nonce and decimal MTU in
///   bytes within `DEFAULT_MTU..=MAX_MTU`; `vsock:3:0` is a reset)
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct SyncMagic {
    version: ProtocolVersion,
    nonce: Option<u32>,
    mtu: Option<u32>,
}

impl SyncMagic {
    /// Construct a [`SyncMagic`] for protocol version 0 (`vsock:0`).
    pub fn v0() -> Self {
        Self { version: ProtocolVersion::V0, nonce: None, mtu: None }
    }

    /// Construct a [`SyncMagic`] for protocol version 1 (`vsock:1`).
    pub fn v1() -> Self {
        Self { version: ProtocolVersion::V1, nonce: None, mtu: None }
    }

    /// Construct a [`SyncMagic`] for protocol version 2 with a non-zero
    /// session nonce (`vsock:2:<nonce>`).
    pub fn v2(nonce: std::num::NonZeroU32) -> Self {
        Self { version: ProtocolVersion::V2, nonce: Some(nonce.get()), mtu: None }
    }

    /// Construct a reset [`SyncMagic`] for protocol version 2 (`vsock:2:0`).
    pub fn v2_reset() -> Self {
        Self { version: ProtocolVersion::V2, nonce: Some(0), mtu: None }
    }

    /// Construct a [`SyncMagic`] for protocol version 3 with a non-zero
    /// session nonce and a USB transfer MTU in `DEFAULT_MTU..=MAX_MTU` (`vsock:3:<nonce>:<mtu>`).
    ///
    /// # Panics
    ///
    /// Panics if `mtu` is outside `DEFAULT_MTU..=MAX_MTU`.
    pub fn v3(nonce: std::num::NonZeroU32, mtu: u32) -> Self {
        assert!(
            (DEFAULT_MTU..=MAX_MTU).contains(&(mtu as usize)),
            "v3 MTU {mtu} must be in {DEFAULT_MTU}..={MAX_MTU}"
        );
        Self { version: ProtocolVersion::V3, nonce: Some(nonce.get()), mtu: Some(mtu) }
    }

    /// Construct a reset [`SyncMagic`] for protocol version 3 (`vsock:3:0`).
    pub fn v3_reset() -> Self {
        Self { version: ProtocolVersion::V3, nonce: Some(0), mtu: None }
    }

    /// Construct a [`SyncMagic`] for [`ProtocolVersion::LATEST`] with a
    /// non-zero session nonce and proposed MTU.
    pub fn latest(nonce: std::num::NonZeroU32, mtu: u32) -> Self {
        Self::v3(nonce, mtu)
    }

    /// Construct a reset [`SyncMagic`] for [`ProtocolVersion::LATEST`].
    pub fn latest_reset() -> Self {
        Self::v3_reset()
    }

    /// Returns `true` if this sync magic requests a reset (i.e. has a nonce of `0`).
    pub fn is_reset(&self) -> bool {
        self.nonce == Some(0)
    }

    /// Encode this sync magic into its wire byte representation.
    pub fn magic(&self) -> Vec<u8> {
        match (self.nonce, self.mtu) {
            (Some(nonce), Some(mtu)) => {
                format!("vsock:{}:{nonce:x}:{mtu}", self.version).into_bytes()
            }
            (Some(nonce), None) => format!("vsock:{}:{nonce:x}", self.version).into_bytes(),
            (None, _) => format!("vsock:{}", self.version).into_bytes(),
        }
    }

    /// Derive a [`SyncMagic`] from the magic bytes sent in a sync packet.
    ///
    /// Returns `None` if the magic is malformed or for an unknown protocol
    /// version.
    pub fn from_magic(magic: &[u8]) -> Option<Self> {
        if magic == b"vsock:0" {
            Some(Self::v0())
        } else if magic == b"vsock:1" {
            Some(Self::v1())
        } else if let Some(rest) = magic.strip_prefix(b"vsock:2:") {
            let s = std::str::from_utf8(rest).ok()?;
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            let nonce = u32::from_str_radix(s, 16).ok()?;
            Some(Self { version: ProtocolVersion::V2, nonce: Some(nonce), mtu: None })
        } else if magic == b"vsock:3:0" {
            Some(Self::v3_reset())
        } else if let Some(rest) = magic.strip_prefix(b"vsock:3:") {
            let s = std::str::from_utf8(rest).ok()?;
            let (nonce_str, mtu_str) = s.split_once(':')?;
            if nonce_str.is_empty()
                || !nonce_str.bytes().all(|b| b.is_ascii_hexdigit())
                || mtu_str.is_empty()
                || !mtu_str.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            let nonce = std::num::NonZeroU32::new(u32::from_str_radix(nonce_str, 16).ok()?)?;
            let mtu = mtu_str.parse::<u32>().ok()?;
            if !(DEFAULT_MTU..=MAX_MTU).contains(&(mtu as usize)) {
                return None;
            }
            Some(Self::v3(nonce, mtu))
        } else {
            None
        }
    }

    /// Returns the [`ProtocolVersion`] encoded in this sync magic.
    pub fn version(&self) -> ProtocolVersion {
        self.version
    }

    /// Returns the non-zero session nonce carried in this sync magic, or `None`
    /// if the version does not use nonces or this is a reset magic.
    pub fn nonce(&self) -> Option<std::num::NonZeroU32> {
        self.nonce.and_then(std::num::NonZeroU32::new)
    }

    /// Returns the USB transfer MTU carried by this sync magic, defaulting to [`DEFAULT_MTU`] for
    /// protocol versions prior to V3 or reset magics.
    pub fn mtu(&self) -> usize {
        self.mtu.map(|m| m as usize).unwrap_or(DEFAULT_MTU)
    }

    /// Given `self` is a non-reset magic sent by the host as it connects,
    /// `supported` is the highest [`ProtocolVersion`] the target supports, and
    /// `max_mtu` is the maximum USB transfer MTU supported by the target,
    /// return the negotiated [`ProtocolVersion`] and the [`SyncMagic`] to send
    /// in reply (preserving the host's nonce and capping the MTU to `max_mtu`
    /// when applicable).
    ///
    /// Returns `None` if `self` is a reset magic (`is_reset()`).
    pub fn negotiate(
        &self,
        supported: ProtocolVersion,
        max_mtu: usize,
    ) -> Option<(ProtocolVersion, SyncMagic)> {
        if self.is_reset() {
            return None;
        }
        if self.version == ProtocolVersion::V0 || supported == ProtocolVersion::V0 {
            Some((ProtocolVersion::V0, SyncMagic::v0()))
        } else if self.version == ProtocolVersion::V1 || supported == ProtocolVersion::V1 {
            Some((ProtocolVersion::V1, SyncMagic::v1()))
        } else if self.version == ProtocolVersion::V2 || supported == ProtocolVersion::V2 {
            let nonce = self.nonce()?;
            Some((ProtocolVersion::V2, SyncMagic::v2(nonce)))
        } else {
            let nonce = self.nonce()?;
            let clamped_max = max_mtu.clamp(DEFAULT_MTU, MAX_MTU);
            let negotiated_mtu = self.mtu().min(clamped_max) as u32;
            Some((ProtocolVersion::V3, SyncMagic::v3(nonce, negotiated_mtu)))
        }
    }
}

impl std::fmt::Display for SyncMagic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.nonce, self.mtu) {
            (Some(nonce), Some(mtu)) => write!(f, "{}:{nonce:x}:{mtu}", self.version),
            (Some(nonce), None) => write!(f, "{}:{nonce:x}", self.version),
            (None, _) => write!(f, "{}", self.version),
        }
    }
}

/// A placeholder CID indicating "any" CID is acceptable.
pub const CID_ANY: u32 = u32::MAX;

/// CID of the host.
pub const CID_HOST: u32 = 2;

/// The loopback CID.
pub const CID_LOOPBACK: u32 = 1;

/// An address for a vsock packet transmitted over USB. Since this library does not implement
/// policy decisions, it includes all four components of a vsock address pair even though some
/// may not be appropriate for some situations.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct Address {
    /// For Connect, Reset, Accept, and Data packets this represents the device side's address.
    /// Usually this will be a special value representing either that it is simply "the device",
    /// or zero along with the rest of the cid and port fields to indicate that it's a control stream
    /// packet. Must be zero for any other packet type.
    pub device_cid: u32,
    /// For Connect, Reset, Accept, and Data packets this represents the host side's address.
    /// Usually this will be a special value representing either that it is simply "the host",
    /// or zero along with the rest of the cid and port fields to indicate that it's a control stream
    /// packet. Must be zero for any other packet type.
    pub host_cid: u32,
    /// For Connect, Reset, Accept, and Data packets this represents the device side's port.
    /// This must be a valid positive value for any of those packet types, unless all of the cid and
    /// port fields are also zero, in which case it is a control stream packet. Must be zero for any
    /// other packet type.
    pub device_port: u32,
    /// For Connect, Reset, Accept, and Data packets this represents the host side's port.
    /// This must be a valid positive value for any of those packet types, unless all of the cid and
    /// port fields are also zero, in which case it is a control stream packet. Must be zero for any
    /// other packet type.
    pub host_port: u32,
}

impl Address {
    /// Returns true if all the fields of this address are zero (which usually means it's a control
    /// packet of some sort).
    pub fn is_zeros(&self) -> bool {
        *self == Self::default()
    }
}

impl From<&Header> for Address {
    fn from(header: &Header) -> Self {
        Self {
            device_cid: header.device_cid.get(),
            host_cid: header.host_cid.get(),
            device_port: header.device_port.get(),
            host_port: header.host_port.get(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_protocol_version_magic_roundtrip() {
        let nz = |n| std::num::NonZeroU32::new(n).unwrap();

        let v0 = SyncMagic::v0();
        assert_eq!(v0.magic(), b"vsock:0");
        assert_eq!(SyncMagic::from_magic(b"vsock:0"), Some(v0));
        assert_eq!(v0.version(), ProtocolVersion::V0);
        assert_eq!(v0.nonce(), None);
        assert!(!v0.is_reset());

        let v1 = SyncMagic::v1();
        assert_eq!(v1.magic(), b"vsock:1");
        assert_eq!(SyncMagic::from_magic(b"vsock:1"), Some(v1));
        assert_eq!(v1.version(), ProtocolVersion::V1);
        assert_eq!(v1.nonce(), None);
        assert!(!v1.is_reset());

        let v2_zero = SyncMagic::v2_reset();
        assert_eq!(v2_zero.magic(), b"vsock:2:0");
        assert_eq!(SyncMagic::from_magic(b"vsock:2:0"), Some(v2_zero));
        assert_eq!(v2_zero.version(), ProtocolVersion::V2);
        assert_eq!(v2_zero.nonce(), None);
        assert!(v2_zero.is_reset());

        let v2 = SyncMagic::v2(nz(0xdeadbeef));
        assert_eq!(v2.magic(), b"vsock:2:deadbeef");
        assert_eq!(SyncMagic::from_magic(b"vsock:2:deadbeef"), Some(v2));
        assert_eq!(v2.nonce(), Some(nz(0xdeadbeef)));
        assert!(!v2.is_reset());

        let v3_zero = SyncMagic::v3_reset();
        assert_eq!(v3_zero.magic(), b"vsock:3:0");
        assert_eq!(SyncMagic::from_magic(b"vsock:3:0"), Some(v3_zero));
        assert_eq!(v3_zero.version(), ProtocolVersion::V3);
        assert_eq!(v3_zero.nonce(), None);
        assert_eq!(v3_zero.mtu(), DEFAULT_MTU);
        assert!(v3_zero.is_reset());

        let v3 = SyncMagic::v3(nz(0xdeadbeef), 32768);
        assert_eq!(v3.magic(), b"vsock:3:deadbeef:32768");
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef:32768"), Some(v3));
        assert_eq!(v3.version(), ProtocolVersion::V3);
        assert_eq!(v3.nonce(), Some(nz(0xdeadbeef)));
        assert_eq!(v3.mtu(), 32768);
        assert!(!v3.is_reset());

        // Also test parsing with upper case / padded hex
        assert_eq!(SyncMagic::from_magic(b"vsock:2:DEADBEEF"), Some(SyncMagic::v2(nz(0xdeadbeef))));
        assert_eq!(SyncMagic::from_magic(b"vsock:2:00000001"), Some(SyncMagic::v2(nz(1))));
        assert_eq!(
            SyncMagic::from_magic(b"vsock:3:DEADBEEF:4096"),
            Some(SyncMagic::v3(nz(0xdeadbeef), 4096))
        );

        // Invalid or unknown magics
        assert_eq!(SyncMagic::from_magic(b""), None);
        assert_eq!(SyncMagic::from_magic(b"vsock"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef:"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:0:4096"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef:512"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef:524288"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:3:deadbeef:1000:extra"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:4:1234abcd"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:9999:1234abcd"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:0:1"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:1:1"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:2"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:2:"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:2:invalid"), None);
        assert_eq!(SyncMagic::from_magic(b"vsock:2:+1"), None);
    }

    #[test]
    fn test_protocol_version_negotiate() {
        let nz = |n| std::num::NonZeroU32::new(n).unwrap();
        let host_v3 = SyncMagic::v3(nz(0x12345678), 65536);
        let host_v3_reset = SyncMagic::v3_reset();
        let host_v2 = SyncMagic::v2(nz(0x12345678));
        let host_v2_reset = SyncMagic::v2_reset();
        let host_v1 = SyncMagic::v1();
        let host_v0 = SyncMagic::v0();

        assert_eq!(host_v3_reset.negotiate(ProtocolVersion::V3, 32768), None);
        assert_eq!(host_v2_reset.negotiate(ProtocolVersion::V3, 32768), None);
        assert_eq!(
            host_v3.negotiate(ProtocolVersion::V3, 32768),
            Some((ProtocolVersion::V3, SyncMagic::v3(nz(0x12345678), 32768)))
        );
        assert_eq!(
            host_v3.negotiate(ProtocolVersion::V3, 4096),
            Some((ProtocolVersion::V3, SyncMagic::v3(nz(0x12345678), 4096)))
        );
        assert_eq!(
            host_v3.negotiate(ProtocolVersion::V3, 131072),
            Some((ProtocolVersion::V3, SyncMagic::v3(nz(0x12345678), 65536)))
        );
        assert_eq!(
            host_v2.negotiate(ProtocolVersion::V3, 32768),
            Some((ProtocolVersion::V2, SyncMagic::v2(nz(0x12345678))))
        );
        assert_eq!(
            host_v1.negotiate(ProtocolVersion::V3, 32768),
            Some((ProtocolVersion::V1, host_v1))
        );
        assert_eq!(
            host_v0.negotiate(ProtocolVersion::V3, 32768),
            Some((ProtocolVersion::V0, host_v0))
        );

        assert_eq!(
            host_v3.negotiate(ProtocolVersion::V2, 32768),
            Some((ProtocolVersion::V2, SyncMagic::v2(nz(0x12345678))))
        );
        assert_eq!(
            host_v2.negotiate(ProtocolVersion::V2, 1024),
            Some((ProtocolVersion::V2, SyncMagic::v2(nz(0x12345678))))
        );
        assert_eq!(
            host_v1.negotiate(ProtocolVersion::V2, 1024),
            Some((ProtocolVersion::V1, host_v1))
        );
        assert_eq!(
            host_v0.negotiate(ProtocolVersion::V2, 1024),
            Some((ProtocolVersion::V0, host_v0))
        );

        assert_eq!(
            host_v2.negotiate(ProtocolVersion::V1, 1024),
            Some((ProtocolVersion::V1, host_v1))
        );
        assert_eq!(
            host_v1.negotiate(ProtocolVersion::V1, 1024),
            Some((ProtocolVersion::V1, host_v1))
        );
        assert_eq!(
            host_v0.negotiate(ProtocolVersion::V1, 1024),
            Some((ProtocolVersion::V0, host_v0))
        );

        assert_eq!(
            host_v2.negotiate(ProtocolVersion::V0, 1024),
            Some((ProtocolVersion::V0, host_v0))
        );
        assert_eq!(
            host_v1.negotiate(ProtocolVersion::V0, 1024),
            Some((ProtocolVersion::V0, host_v0))
        );
        assert_eq!(
            host_v0.negotiate(ProtocolVersion::V0, 1024),
            Some((ProtocolVersion::V0, host_v0))
        );
    }

    #[test]
    fn test_protocol_version_features() {
        assert!(!ProtocolVersion::V0.has_pause_packets());
        assert!(ProtocolVersion::V1.has_pause_packets());
        assert!(ProtocolVersion::V2.has_pause_packets());
        assert!(ProtocolVersion::V3.has_pause_packets());
    }

    #[test]
    fn test_protocol_version_display() {
        let nz = |n| std::num::NonZeroU32::new(n).unwrap();
        assert_eq!(format!("{}", ProtocolVersion::V0), "0");
        assert_eq!(format!("{}", ProtocolVersion::V1), "1");
        assert_eq!(format!("{}", ProtocolVersion::V2), "2");
        assert_eq!(format!("{}", ProtocolVersion::V3), "3");
        assert_eq!(format!("{}", SyncMagic::v2(nz(0x1a2b))), "2:1a2b");
        assert_eq!(format!("{}", SyncMagic::v3(nz(0x1a2b), 16384)), "3:1a2b:16384");
    }
}
