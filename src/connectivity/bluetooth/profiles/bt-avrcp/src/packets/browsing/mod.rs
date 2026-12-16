// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use packet_encoding::{Decodable, Encodable, decodable_enum};

mod change_path;
mod get_folder_items;
mod get_item_attributes;
mod get_total_items;
mod set_addressed_player;
mod set_browsed_player;

pub use self::change_path::*;
pub use self::get_folder_items::*;
pub use self::get_item_attributes::*;
pub use self::get_total_items::*;
pub use self::set_addressed_player::*;
pub use self::set_browsed_player::*;
use crate::packets::{AdvancedDecodable, Error, PacketResult, PduId, StatusCode, adjust_byte_size};

decodable_enum! {
    pub enum Scope <u8, Error, OutOfRange> {
        MediaPlayerList = 0x00,
        MediaPlayerVirtualFilesystem = 0x01,
        Search = 0x02,
        NowPlaying = 0x03,
    }
}

/// The packet structure of a Browse channel command.
pub struct BrowsePreamble {
    pub pdu_id: u8,
    pub parameter_length: u16,
    pub body: Vec<u8>,
}

impl BrowsePreamble {
    pub fn new(pdu_id: u8, body: Vec<u8>) -> Self {
        Self { pdu_id, parameter_length: body.len() as u16, body }
    }

    /// General reject packet. AVRCP 1.6, Table 4.5 and Section 6.15.2.1.1.
    pub fn general_reject(status_code: StatusCode) -> Self {
        let general_reject_pdu_id = u8::from(&PduId::GeneralReject);
        let parameter_length = 1;
        let body = [u8::from(&status_code)].to_vec();

        Self { pdu_id: general_reject_pdu_id, parameter_length, body }
    }

    /// Validates the browse preamble header without copying the payload and returns
    /// `(pdu_id, parameter_length)`.
    fn try_decode_header(buf: &[u8], should_adjust: bool) -> PacketResult<(u8, u16)> {
        if buf.len() < 3 {
            return Err(Error::InvalidMessage);
        }

        let pdu_id = buf[0];
        let mut parameter_length = u16::from_be_bytes([buf[1], buf[2]]);
        if should_adjust {
            parameter_length = adjust_byte_size(parameter_length as usize).map(|v| v as u16)?;
        }

        if parameter_length as usize != buf.len() - 3 {
            return Err(Error::InvalidMessage);
        }

        Ok((pdu_id, parameter_length))
    }

    /// Validates a browse packet preamble without allocating and returns its raw PDU ID.
    pub fn decode_pdu_id(buf: &[u8]) -> PacketResult<u8> {
        Self::try_decode_header(buf, false)
            .or_else(|_| Self::try_decode_header(buf, true))
            .map(|(pdu_id, _)| pdu_id)
    }
}

impl Decodable for BrowsePreamble {
    type Error = Error;

    /// First tries to decode the packet using no adjustments
    /// then if it fails tries to decode the packet using adjustments.
    fn decode(buf: &[u8]) -> core::result::Result<Self, Self::Error> {
        let res = Self::try_decode(buf, false);
        if let Ok(decoded) = res {
            return Ok(decoded.0);
        }
        Self::try_decode(buf, true).map(|decoded| decoded.0)
    }
}

impl AdvancedDecodable for BrowsePreamble {
    type Error = Error;

    fn try_decode(buf: &[u8], should_adjust: bool) -> Result<(Self, usize), Error> {
        let (pdu_id, parameter_length) = Self::try_decode_header(buf, should_adjust)?;
        Ok((Self { pdu_id, parameter_length, body: buf[3..].to_vec() }, buf.len()))
    }
}

impl Encodable for BrowsePreamble {
    type Error = Error;

    fn encoded_len(&self) -> usize {
        3 + self.parameter_length as usize
    }

    fn encode(&self, buf: &mut [u8]) -> PacketResult<()> {
        if buf.len() < self.encoded_len() {
            return Err(Error::InvalidMessage);
        }

        buf[0] = self.pdu_id;
        buf[1..3].copy_from_slice(&self.parameter_length.to_be_bytes());

        if self.body.len() < self.parameter_length as usize {
            return Err(Error::InvalidMessage);
        }

        buf[3..].copy_from_slice(&self.body);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// Tests encoding an AVCTP packet works as expected.
    fn test_avctp_packet_encode_success() {
        let packet = BrowsePreamble::new(10, vec![0x1, 0x2]);

        // 3 bytes for header, 2 bytes for payload.
        assert_eq!(packet.encoded_len(), 5);
        let mut buf = vec![0; packet.encoded_len()];
        assert_eq!(packet.encode(&mut buf[..]).map_err(|e| format!("{:?}", e)), Ok(()));
        assert_eq!(buf, &[10, 0x00, 0x02, 0x01, 0x02]);
    }

    #[test]
    fn test_avctp_packet_decode_success() {
        let packet = [0x74, 0x00, 0x05, 0x01, 0x02, 0x03, 0x04, 0x05];
        let avctp = BrowsePreamble::decode(&packet[..]);
        assert!(avctp.is_ok());
        let avctp = avctp.expect("Just checked");

        assert_eq!(avctp.pdu_id, 0x74);
        assert_eq!(avctp.parameter_length, 5);
        assert_eq!(avctp.body, vec![0x01, 0x02, 0x03, 0x04, 0x05]);
    }

    #[test]
    fn test_malformed_avctp_packet_decode_success() {
        let packet = [
            0x74, 0x00, /* parameter length overcalculated by 2 bytes */ 0x07, 0x01, 0x02,
            0x03, 0x04, 0x05,
        ];
        let avctp = BrowsePreamble::decode(&packet[..]).expect("should have expected");
        assert_eq!(avctp.pdu_id, 0x74);
        assert_eq!(avctp.parameter_length, 5);
        assert_eq!(avctp.body, vec![0x01, 0x02, 0x03, 0x04, 0x05]);
    }

    #[test]
    fn test_decode_pdu_id() {
        assert_eq!(
            BrowsePreamble::decode_pdu_id(&[0x74, 0x00, 0x05, 0x01, 0x02, 0x03, 0x04, 0x05]),
            Ok(0x74)
        );
        // Accepts length adjusted for known 2-byte overcount quirk.
        assert_eq!(BrowsePreamble::decode_pdu_id(&[0x71, 0x00, 0x04, 0xaa, 0xbb]), Ok(0x71));
        // Rejects truncated preamble and mismatched length.
        assert_eq!(BrowsePreamble::decode_pdu_id(&[0x74, 0x00]), Err(Error::InvalidMessage));
        assert_eq!(BrowsePreamble::decode_pdu_id(&[0x00, 0x01, 0x02]), Err(Error::InvalidMessage));
    }
}
