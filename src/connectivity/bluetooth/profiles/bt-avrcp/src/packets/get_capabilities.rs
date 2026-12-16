// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use packet_encoding::{Decodable, Encodable, decodable_enum};

use crate::packets::{
    AvcCommandType, Error, PacketResult, PduId, VendorCommand, VendorDependentPdu,
};

decodable_enum! {
    /// AVRCP 1.6.1 section 6.4.1 Table 6.5
    pub enum GetCapabilitiesCapabilityId <u8, Error, InvalidParameter> {
        CompanyId = 0x02,
        EventsId = 0x03,
    }
}

#[derive(Debug)]
/// AVRCP 1.6.1 section 6.4 Capabilities PDUs - GetCapabilities
pub struct GetCapabilitiesCommand {
    capability_id: GetCapabilitiesCapabilityId,
}

impl GetCapabilitiesCommand {
    pub fn new(capability_id: GetCapabilitiesCapabilityId) -> GetCapabilitiesCommand {
        GetCapabilitiesCommand { capability_id }
    }

    pub fn capability_id(&self) -> GetCapabilitiesCapabilityId {
        self.capability_id
    }
}

/// Packet PDU ID for vendor dependent packet encoding.
impl VendorDependentPdu for GetCapabilitiesCommand {
    fn pdu_id(&self) -> PduId {
        PduId::GetCapabilities
    }
}

/// Specifies the AVC command type for this AVC command packet
impl VendorCommand for GetCapabilitiesCommand {
    fn command_type(&self) -> AvcCommandType {
        AvcCommandType::Status
    }
}

impl Decodable for GetCapabilitiesCommand {
    type Error = Error;

    fn decode(buf: &[u8]) -> PacketResult<Self> {
        if buf.len() < 1 {
            return Err(Error::InvalidMessageLength);
        }

        let capability_id = GetCapabilitiesCapabilityId::try_from(buf[0])?;

        Ok(Self { capability_id })
    }
}

impl Encodable for GetCapabilitiesCommand {
    type Error = Error;

    fn encoded_len(&self) -> usize {
        1
    }

    fn encode(&self, buf: &mut [u8]) -> PacketResult<()> {
        if buf.len() < 1 {
            return Err(Error::BufferLengthOutOfRange);
        }
        buf[0] = u8::from(&self.capability_id);
        Ok(())
    }
}

const BT_SIG_COMPANY_ID: [u8; 3] = [0x00, 0x19, 0x58];

/// AVRCP 1.6.1 section 6.4 Capabilities PDUs - GetCapabilities.
#[derive(Debug, PartialEq)]
pub enum GetCapabilitiesResponse {
    /// 3-byte company IDs supported by the target.
    CompanyIds(Vec<[u8; 3]>),
    /// Notification event IDs supported by the target.
    EventIds(Vec<u8>),
}

impl GetCapabilitiesResponse {
    /// Returns the generic BT SIG company ID response.
    pub fn new_btsig_company() -> GetCapabilitiesResponse {
        Self::CompanyIds(vec![BT_SIG_COMPANY_ID])
    }

    /// Returns an events response containing `event_ids`.
    pub fn new_events(event_ids: &[u8]) -> GetCapabilitiesResponse {
        Self::EventIds(event_ids.to_vec())
    }

    /// Returns the wire capability ID matching this response variant.
    pub fn capability_id(&self) -> GetCapabilitiesCapabilityId {
        match self {
            Self::CompanyIds(_) => GetCapabilitiesCapabilityId::CompanyId,
            Self::EventIds(_) => GetCapabilitiesCapabilityId::EventsId,
        }
    }
}

/// Packet PDU ID for vendor dependent packet encoding.
impl VendorDependentPdu for GetCapabilitiesResponse {
    fn pdu_id(&self) -> PduId {
        PduId::GetCapabilities
    }
}

impl Decodable for GetCapabilitiesResponse {
    type Error = Error;

    fn decode(buf: &[u8]) -> PacketResult<Self> {
        if buf.len() < 2 {
            return Err(Error::InvalidMessageLength);
        }
        let capability_id = GetCapabilitiesCapabilityId::try_from(buf[0])?;
        let capability_count = usize::from(buf[1]);
        let payload = &buf[2..];
        if capability_count > 0 && payload.is_empty() {
            return Err(Error::InvalidMessageLength);
        }
        match capability_id {
            GetCapabilitiesCapabilityId::CompanyId => {
                let (company_ids, remainder) = payload.as_chunks::<3>();
                if !remainder.is_empty() || company_ids.len() != capability_count {
                    return Err(Error::InvalidMessage);
                }
                Ok(Self::CompanyIds(company_ids.to_vec()))
            }
            GetCapabilitiesCapabilityId::EventsId => {
                if payload.len() != capability_count {
                    return Err(Error::InvalidMessage);
                }
                Ok(Self::EventIds(payload.to_vec()))
            }
        }
    }
}

impl Encodable for GetCapabilitiesResponse {
    type Error = Error;

    fn encoded_len(&self) -> usize {
        const PREFIX_LENGTH: usize = 2; // capability_id + count
        match self {
            Self::CompanyIds(ids) => PREFIX_LENGTH + (ids.len() * 3),
            Self::EventIds(ids) => PREFIX_LENGTH + ids.len(),
        }
    }

    fn encode(&self, buf: &mut [u8]) -> PacketResult<()> {
        if buf.len() < self.encoded_len() {
            return Err(Error::BufferLengthOutOfRange);
        }

        let count = match self {
            Self::CompanyIds(ids) => ids.len(),
            Self::EventIds(ids) => ids.len(),
        };
        let count = u8::try_from(count).map_err(|_| Error::ParameterEncodingError)?;

        buf[0] = u8::from(&self.capability_id());
        buf[1] = count;
        match self {
            Self::CompanyIds(ids) => {
                let bytes = ids.as_flattened();
                buf[2..2 + bytes.len()].copy_from_slice(bytes);
            }
            Self::EventIds(ids) => {
                buf[2..2 + ids.len()].copy_from_slice(ids);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packets::{NotificationEventId, VendorDependentRawPdu};

    #[test]
    /// Test GetCapabilitiesResponse company encoding
    fn test_get_capabilities_response_company_encode() {
        let b = GetCapabilitiesResponse::new_btsig_company();
        assert_eq!(b, GetCapabilitiesResponse::CompanyIds(vec![BT_SIG_COMPANY_ID]));
        assert_eq!(b.raw_pdu_id(), u8::from(&PduId::GetCapabilities));
        assert_eq!(b.capability_id(), GetCapabilitiesCapabilityId::CompanyId);
        assert_eq!(b.encoded_len(), 5); // 1 company + len + capability id
        let mut buf = vec![0; b.encoded_len()];
        assert!(b.encode(&mut buf[..]).is_ok());
        assert_eq!(
            buf,
            &[
                0x02, // company_id
                0x01, // len
                0x00, 0x19, 0x58 // BT_SIG Company ID
            ]
        );
    }

    #[test]
    /// Test GetCapabilitiesResponse company decoding
    fn test_get_capabilities_response_company_decode() {
        let resp = GetCapabilitiesResponse::decode(&[
            0x02, // company_id
            0x02, // len
            0x00, 0x19, 0x58, // BT_SIG Company ID
            0xff, 0xff, 0xff, // random
        ]);
        assert_eq!(
            resp,
            Ok(GetCapabilitiesResponse::CompanyIds(vec![BT_SIG_COMPANY_ID, [0xff, 0xff, 0xff]]))
        );
    }

    #[test]
    /// Test GetCapabilitiesResponse empty company list decoding
    fn test_get_capabilities_response_company_decode_empty() {
        let resp = GetCapabilitiesResponse::decode(&[
            0x02, // company_id
            0x00, // len
        ]);
        assert_eq!(resp, Ok(GetCapabilitiesResponse::CompanyIds(vec![])));
    }

    #[test]
    /// Test GetCapabilitiesResponse bad company decoding
    fn test_get_capabilities_response_company_decode_bad() {
        assert!(
            GetCapabilitiesResponse::decode(&[
                0x02, // company_id
                0x02, // len
                0x00, 0x19,
            ])
            .is_err()
        );
        assert!(
            GetCapabilitiesResponse::decode(&[
                0x02, // company_id
                0x02, // len
                0x00, 0x19, 0x58, // only 1 company id when count is 2
            ])
            .is_err()
        );
        assert!(
            GetCapabilitiesResponse::decode(&[
                0x02, // company_id
                0x01, // len > 0 with empty payload
            ])
            .is_err()
        );
    }

    #[test]
    /// Test GetCapabilitiesResponse decode error too short
    fn test_get_capabilities_response_decode_bad_short() {
        assert!(GetCapabilitiesResponse::decode(&[]).is_err());
    }

    #[test]
    /// Test GetCapabilitiesResponse event encoding (all events)
    fn test_get_capabilities_response_event_encode_all() {
        let b = GetCapabilitiesResponse::new_events(NotificationEventId::VALUES);
        assert_eq!(b.raw_pdu_id(), u8::from(&PduId::GetCapabilities));
        assert_eq!(b.capability_id(), GetCapabilitiesCapabilityId::EventsId);
        assert_eq!(b.encoded_len(), 2 + NotificationEventId::VALUES.len()); // all the events + len + capability id
        let mut buf = vec![0; b.encoded_len()];
        assert!(b.encode(&mut buf[..]).is_ok());
    }

    #[test]
    /// Test GetCapabilitiesResponse event encoding (two events)
    fn test_get_capabilities_response_event_encode_two() {
        let b = GetCapabilitiesResponse::new_events(&[0x01, 0x02]);
        let mut buf = vec![0; b.encoded_len()];
        assert!(b.encode(&mut buf[..]).is_ok());
        assert_eq!(
            buf,
            &[
                0x03, // event id
                0x02, // len
                0x01, 0x02, // two events
            ]
        );
    }

    #[test]
    /// Test GetCapabilitiesResponse parsing of events
    fn test_get_capabilities_response_event_decode() {
        let resp = GetCapabilitiesResponse::decode(&[
            0x03, // event id
            0x02, // len
            0x01, 0x02, // two events
        ]);
        assert_eq!(resp, Ok(GetCapabilitiesResponse::EventIds(vec![0x01, 0x02])));
    }

    #[test]
    /// Test GetCapabilitiesResponse empty event list decoding
    fn test_get_capabilities_response_event_decode_empty() {
        let resp = GetCapabilitiesResponse::decode(&[
            0x03, // event id
            0x00, // len
        ]);
        assert_eq!(resp, Ok(GetCapabilitiesResponse::EventIds(vec![])));
    }

    #[test]
    /// Test GetCapabilitiesResponse bad decode
    fn test_get_capabilities_response_decode_bad() {
        assert!(
            GetCapabilitiesResponse::decode(&[
                0x01, // bad id
                0xff, // bad len
                0x01, 0x02, // two params
            ])
            .is_err()
        );
    }

    #[test]
    /// Test GetCapabilitiesCommand decode error too short
    fn test_get_capabilities_command_decode_bad_short() {
        assert!(GetCapabilitiesCommand::decode(&[]).is_err());
    }

    #[test]
    /// Test GetCapabilitiesCommand company encoding
    fn test_get_capabilities_command_company_encode() {
        let b = GetCapabilitiesCommand::new(GetCapabilitiesCapabilityId::CompanyId);
        assert_eq!(b.raw_pdu_id(), u8::from(&PduId::GetCapabilities));
        assert_eq!(b.command_type(), AvcCommandType::Status);
        assert_eq!(b.capability_id(), GetCapabilitiesCapabilityId::CompanyId);
        assert_eq!(b.encoded_len(), 1); // capability id
        let mut buf = vec![0; b.encoded_len()];
        assert!(b.encode(&mut buf[..]).is_ok());
        assert_eq!(
            buf,
            &[
                0x02, // company id
            ]
        );
    }

    #[test]
    /// Test GetCapabilitiesCommand event encoding
    fn test_get_capabilities_command_event_encode() {
        let b = GetCapabilitiesCommand::new(GetCapabilitiesCapabilityId::EventsId);
        assert_eq!(b.raw_pdu_id(), u8::from(&PduId::GetCapabilities));
        assert_eq!(b.command_type(), AvcCommandType::Status);
        assert_eq!(b.capability_id(), GetCapabilitiesCapabilityId::EventsId);
        assert_eq!(b.encoded_len(), 1); // capability id
        let mut buf = vec![0; b.encoded_len()];
        assert!(b.encode(&mut buf[..]).is_ok());
        assert_eq!(
            buf,
            &[
                0x03, // event id
            ]
        );
    }

    #[test]
    /// Test GetCapabilitiesResponse parsing of events
    fn test_get_capabilities_command_event_decode() {
        let result = GetCapabilitiesCommand::decode(&[
            0x03, // event id
        ]);
        assert!(result.is_ok());
        assert_eq!(result.unwrap().capability_id(), GetCapabilitiesCapabilityId::EventsId);
    }
}
