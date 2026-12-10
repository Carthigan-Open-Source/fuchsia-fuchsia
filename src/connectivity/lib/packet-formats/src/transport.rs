// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared transport-layer definitions and checksum helpers.

use core::num::TryFromIntError;

use byteorder::{ByteOrder, NetworkEndian};
use internet_checksum::Checksum;
use net_types::ip::{Ip, IpAddress, IpInvariant as IpInv};
use packet::{FragmentedBytesMut, SerializeTarget};

/// The maximum size of a transport-level header.
pub const TRANSPORT_HEADER_MAX_SIZE: usize = crate::tcp::MAX_HDR_LEN;

/// The checksumming action that should be performed during serialization based
/// on available checksum offloading capabilities.
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum TransportChecksumAction {
    /// A full checksum should be computed.
    ComputeFull,
    /// A partial checksum over the IP pseudo-header should be computed.
    ComputePartial,
}

/// Calls `f` with the serialized IP pseudo-header bytes for IP version `I`.
fn with_pseudo_header_bytes<I: Ip, R>(
    src_ip: I::Addr,
    dst_ip: I::Addr,
    proto: u8,
    transport_len: usize,
    f: impl FnOnce(&[u8]) -> R,
) -> Result<R, TryFromIntError> {
    I::map_ip_in(
        (src_ip, dst_ip, IpInv(proto), IpInv(transport_len), IpInv(f)),
        |(src_ip, dst_ip, IpInv(proto), IpInv(transport_len), IpInv(f))| {
            // 4 bytes for src_ip + 4 bytes for dst_ip + 1 byte of zeros + 1
            // byte for protocol + 2 bytes for total_len
            let mut pseudo_header = [0u8; 12];
            (&mut pseudo_header[..4]).copy_from_slice(src_ip.bytes());
            (&mut pseudo_header[4..8]).copy_from_slice(dst_ip.bytes());
            pseudo_header[9] = proto;
            NetworkEndian::write_u16(&mut pseudo_header[10..12], transport_len.try_into()?);
            Ok(f(&pseudo_header))
        },
        |(src_ip, dst_ip, IpInv(proto), IpInv(transport_len), IpInv(f))| {
            // 16 bytes for src_ip + 16 bytes for dst_ip + 4 bytes for
            // total_len + 3 bytes of zeroes + 1 byte for next header
            let mut pseudo_header = [0u8; 40];
            (&mut pseudo_header[..16]).copy_from_slice(src_ip.bytes());
            (&mut pseudo_header[16..32]).copy_from_slice(dst_ip.bytes());
            NetworkEndian::write_u32(&mut pseudo_header[32..36], transport_len.try_into()?);
            pseudo_header[39] = proto;
            Ok(f(&pseudo_header))
        },
    )
}

/// Updates `checksum` with the transport pseudo-header for IP version `I`.
pub fn add_transport_pseudo_header_checksum<I: Ip>(
    checksum: &mut Checksum,
    src_ip: I::Addr,
    dst_ip: I::Addr,
    proto: u8,
    transport_len: usize,
) -> Result<(), TryFromIntError> {
    with_pseudo_header_bytes::<I, _>(src_ip, dst_ip, proto, transport_len, |pseudo_header| {
        // add_bytes contains some branching logic at the beginning which is
        // a bit more expensive than the main loop of the algorithm. In
        // order to make sure we go through that logic as few times as
        // possible, we construct the entire pseudo-header first, and then
        // add it to the checksum all at once.
        checksum.add_bytes(pseudo_header)
    })
}

/// Returns `checksum` with the transport pseudo-header for IP version `I`
/// subtracted out.
pub fn remove_transport_pseudo_header_checksum<I: Ip>(
    checksum: [u8; 2],
    src_ip: I::Addr,
    dst_ip: I::Addr,
    proto: u8,
    transport_len: usize,
) -> Result<[u8; 2], TryFromIntError> {
    with_pseudo_header_bytes::<I, _>(src_ip, dst_ip, proto, transport_len, |pseudo_header| {
        // add_bytes contains some branching logic at the beginning which is
        // a bit more expensive than the main loop of the algorithm. In
        // order to make sure we go through that logic as few times as
        // possible, we construct the entire pseudo-header first, and then
        // add it to the checksum all at once.
        internet_checksum::remove(checksum, pseudo_header)
    })
}

/// Recovers the 1's complement partial sum of a TCP or UDP payload without
/// hashing the payload bytes.
///
/// Each slice in `header_slices` must be even-length (both TCP and UDP wire
/// headers are multiples of 4 bytes) and together they must cover the wire
/// transport header containing `checksum`.
pub(crate) fn recover_transport_payload_partial_sum<I: Ip>(
    checksum: [u8; 2],
    src_ip: I::Addr,
    dst_ip: I::Addr,
    proto: u8,
    transport_len: usize,
    header_slices: &[&[u8]],
) -> Result<[u8; 2], TryFromIntError> {
    let mut csum = remove_transport_pseudo_header_checksum::<I>(
        checksum,
        src_ip,
        dst_ip,
        proto,
        transport_len,
    )?;
    for slice in header_slices {
        debug_assert_eq!(slice.len() % 2, 0, "transport header slices must be even-length");
        csum = internet_checksum::remove(csum, slice);
    }
    let csum = internet_checksum::add(csum, &checksum);
    Ok([!csum[0], !csum[1]])
}

/// Compute the checksum used by TCP and UDP.
///
/// `compute_transport_checksum` computes the checksum used by TCP and UDP. For
/// IPv4, the total packet length `transport_len` must fit in a `u16`, and for
/// IPv6, a `u32`. If the provided packet is too big,
/// `compute_transport_checksum` returns `None`.
pub(crate) fn compute_transport_checksum_parts<'a, A: IpAddress, P>(
    src_ip: A,
    dst_ip: A,
    proto: u8,
    parts: P,
) -> Option<[u8; 2]>
where
    P: Iterator<Item = &'a &'a [u8]> + Clone,
{
    // See for details:
    // https://en.wikipedia.org/wiki/Transmission_Control_Protocol#Checksum_computation
    let mut checksum = Checksum::new();
    let transport_len = parts.clone().map(|b| b.len()).sum();
    add_transport_pseudo_header_checksum::<A::Version>(
        &mut checksum,
        src_ip,
        dst_ip,
        proto,
        transport_len,
    )
    .ok()?;
    for p in parts {
        checksum.add_bytes(p);
    }
    Some(checksum.checksum())
}

/// Compute the checksum used by TCP and UDP.
///
/// Same as [`compute_transport_checksum_parts`] but gets the parts from a
/// `SerializeTarget`.
pub(crate) fn compute_transport_checksum_serialize<A: IpAddress>(
    src_ip: A,
    dst_ip: A,
    proto: u8,
    target: &SerializeTarget<'_>,
    body: FragmentedBytesMut<'_, '_>,
) -> Option<[u8; 2]> {
    // See for details:
    // https://en.wikipedia.org/wiki/Transmission_Control_Protocol#Checksum_computation
    let mut checksum = Checksum::new();
    let transport_len = target.header.len() + body.len() + target.footer.len();
    add_transport_pseudo_header_checksum::<A::Version>(
        &mut checksum,
        src_ip,
        dst_ip,
        proto,
        transport_len,
    )
    .ok()?;

    checksum.add_bytes(target.header);
    for p in body.iter_fragments() {
        checksum.add_bytes(p);
    }
    checksum.add_bytes(target.footer);
    Some(checksum.checksum())
}

/// Computes just the pseudo-header portion of a TCP or UDP checksum.
///
/// Returns the one's complement sum, as expected by hardware offloading engines.
pub(crate) fn compute_transport_pseudo_header_partial_checksum<A: IpAddress>(
    src_ip: A,
    dst_ip: A,
    proto: u8,
    target: &SerializeTarget<'_>,
    body: FragmentedBytesMut<'_, '_>,
) -> Option<[u8; 2]> {
    // See for details:
    // https://en.wikipedia.org/wiki/Transmission_Control_Protocol#Checksum_computation
    let mut checksum = Checksum::new();
    let transport_len = target.header.len() + body.len() + target.footer.len();
    add_transport_pseudo_header_checksum::<A::Version>(
        &mut checksum,
        src_ip,
        dst_ip,
        proto,
        transport_len,
    )
    .ok()?;
    checksum.partial_checksum()
}
