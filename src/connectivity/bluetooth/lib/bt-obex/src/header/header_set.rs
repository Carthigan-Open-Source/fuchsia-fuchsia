// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use packet_encoding::{Decodable, Encodable};
use std::collections::BTreeMap;

use crate::error::{Error, PacketError};
use crate::header::{
    ConnectionIdentifier, Header, HeaderIdentifier, SingleResponseMode,
    SingleResponseModeParameters, TagLengthValue,
};

/// Maintains a collection of OBEX Headers that are sent & received in an OBEX packet.
/// See OBEX 1.5 Section 3.4 for the ordering requirements and definitions of the supported Header
/// types.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HeaderSet {
    ids: BTreeMap<HeaderIdentifier, Header>,
}

impl HeaderSet {
    pub fn new() -> Self {
        Self { ids: BTreeMap::new() }
    }

    pub fn from_headers(headers: Vec<Header>) -> Result<Self, Error> {
        let mut set = Self::new();
        for header in headers {
            set.add(header)?;
        }
        Ok(set)
    }

    pub fn from_header(header: Header) -> Self {
        let mut set = Self::new();
        let _ = set.ids.insert(header.identifier(), header);
        set
    }

    /// Returns true if the provided `id` must be encoded in a particular order in the OBEX packet.
    fn is_special_encoding_id(id: &HeaderIdentifier) -> bool {
        use HeaderIdentifier::*;
        match id {
            ConnectionId
            | Target
            | SingleResponseMode
            | SingleResponseModeParameters
            | Body
            | EndOfBody => true,
            _ => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn contains_header(&self, id: &HeaderIdentifier) -> bool {
        self.ids.contains_key(id)
    }

    #[cfg(test)]
    pub(crate) fn contains_headers(&self, ids: &Vec<HeaderIdentifier>) -> bool {
        for id in ids {
            if !self.contains_header(id) {
                return false;
            }
        }
        true
    }

    pub fn get(&self, id: &HeaderIdentifier) -> Option<&Header> {
        self.ids.get(id)
    }

    /// Attempts to add `header` to the `HeaderSet`.
    ///
    /// As a local policy permitted by OBEX v1.5 Section 2.1 (which leaves repeated non-Body
    /// headers undefined), adding a header identical to the existing entry is a no-op, and adding a
    /// distinct `Header::ApplicationParameters` appends its TLVs onto the existing entry. Note that
    /// equality compares the entire accumulated `ApplicationParameters` TLV list (so `[A, B]` +
    /// `[A]` appends to `[A, B, A]`). Returns `Error::AlreadyExists` for other conflicting
    /// headers, `Error::IncompatibleHeaders` if `header` is incompatible with this set, or
    /// `Error::Packet(PacketError::DataLength)` if merged `ApplicationParameters` would exceed
    /// `TagLengthValue::MAX_ENCODED_LEN`.
    pub fn add(&mut self, header: Header) -> Result<(), Error> {
        let id = header.identifier();
        // Reject conflicting headers; by local policy permitted by OBEX v1.5 Section 2.1, identical
        // headers (including identical full accumulated ApplicationParameters TLV lists) are no-ops.
        let header = match (self.ids.get_mut(&id), header) {
            (Some(existing), incoming) if *existing == incoming => return Ok(()),
            (
                Some(Header::ApplicationParameters(existing)),
                Header::ApplicationParameters(incoming),
            ) => {
                // Local policy: append distinct ApplicationParameters TLVs up to
                // TagLengthValue::MAX_ENCODED_LEN (bounded by the 2-byte header length field).
                return existing.try_append(incoming).map_err(Into::into);
            }
            (Some(_), _) => return Err(Error::AlreadyExists(id)),
            (None, header) => header,
        };

        // Check for any incompatibilities.
        // Listed on a per-header basis in OBEX 1.5 Section 2.2.
        use HeaderIdentifier::*;
        match id {
            ConnectionId if self.contains_header(&Target) => {
                return Err(Error::IncompatibleHeaders(ConnectionId, Target));
            }
            Target if self.contains_header(&ConnectionId) => {
                return Err(Error::IncompatibleHeaders(Target, ConnectionId));
            }
            Body if self.contains_header(&EndOfBody) => {
                return Err(Error::IncompatibleHeaders(Body, EndOfBody));
            }
            EndOfBody if self.contains_header(&Body) => {
                return Err(Error::IncompatibleHeaders(EndOfBody, Body));
            }
            _ => {}
        }
        let _ = self.ids.insert(id, header);
        Ok(())
    }

    /// Combines `other` into this collection by applying [`Self::add`] for each header in `other`.
    ///
    /// Returns the same errors as [`Self::add`]. On error, headers processed earlier from `other`
    /// may remain in `self`.
    pub fn try_append(&mut self, other: HeaderSet) -> Result<(), Error> {
        for header in other.ids.into_values() {
            self.add(header)?;
        }
        Ok(())
    }

    /// Removes and returns the payload for the `Body` header if present.
    pub fn remove_body(&mut self) -> Option<Vec<u8>> {
        match self.remove(&HeaderIdentifier::Body) {
            Some(Header::Body(body)) => Some(body),
            _ => None,
        }
    }

    /// Removes and returns the payload for the `EndOfBody` header if present.
    pub fn remove_end_of_body(&mut self) -> Option<Vec<u8>> {
        match self.remove(&HeaderIdentifier::EndOfBody) {
            Some(Header::EndOfBody(end_of_body)) => Some(end_of_body),
            _ => None,
        }
    }

    /// Removes and returns the specified Header from the collection. Returns None if the Header is
    /// not present.
    pub fn remove(&mut self, id: &HeaderIdentifier) -> Option<Header> {
        self.ids.remove(id)
    }

    /// Returns the `SingleResponseModeParameters` header value if present in the set.
    pub(crate) fn srmp(&self) -> Option<SingleResponseModeParameters> {
        match self.get(&HeaderIdentifier::SingleResponseModeParameters) {
            Some(Header::SingleResponseModeParameters(srmp)) => Some(*srmp),
            _ => None,
        }
    }

    /// Returns the `ApplicationParameters` header value if present in the set.
    pub fn application_parameters(&self) -> Option<&TagLengthValue> {
        match self.get(&HeaderIdentifier::ApplicationParameters) {
            Some(Header::ApplicationParameters(tlv)) => Some(tlv),
            _ => None,
        }
    }

    /// Attempts to add the `SingleResponseMode` Header to the current `HeaderSet`.
    /// `local` is the supported mode of the local transport.
    /// Returns the SingleResponseMode value that was added to the set on success, Error if it
    /// couldn't be added or there was an incompatibility between the current set and `local`
    /// preferences.
    pub(crate) fn try_add_srm(
        &mut self,
        local: SingleResponseMode,
    ) -> Result<SingleResponseMode, Error> {
        // The current set has a preference for SRM. Verify it is compatible with the `local` mode.
        if let Some(Header::SingleResponseMode(srm)) =
            self.get(&HeaderIdentifier::SingleResponseMode)
        {
            if let SingleResponseMode::Unsupported(raw) = *srm {
                return Err(Error::other(format!("unsupported SRM value {raw:#x}")));
            }
            // Current set requests to enable SRM, but it is not supported locally.
            if *srm == SingleResponseMode::Enable && local != SingleResponseMode::Enable {
                return Err(Error::SrmNotSupported);
            }
            // Otherwise, the mode currently specified in the headers is compatible.
            return Ok(*srm);
        }

        // Current set has no preference - default to the `local` preference.
        if local == SingleResponseMode::Enable {
            self.add(SingleResponseMode::Enable.into())?;
        }
        Ok(local)
    }

    pub(crate) fn try_add_connection_id(
        &mut self,
        id: &Option<ConnectionIdentifier>,
    ) -> Result<(), Error> {
        if let Some(id) = id {
            self.add(Header::ConnectionId(*id))?;
        }
        Ok(())
    }
}

impl Encodable for HeaderSet {
    type Error = PacketError;

    fn encoded_len(&self) -> usize {
        self.ids.iter().map(|(_, h)| h.encoded_len()).sum()
    }

    fn encode(&self, buf: &mut [u8]) -> Result<(), Self::Error> {
        if buf.len() < self.encoded_len() {
            return Err(PacketError::BufferTooSmall);
        }

        let mut start_idx = 0;
        // The ConnectionId and Target headers must be the first in the packet.
        // See OBEX 1.5 Sections 2.2.7 & 2.2.11.
        if let Some(header) = self.get(&HeaderIdentifier::ConnectionId) {
            header.encode(&mut buf[start_idx..])?;
            start_idx += header.encoded_len();
        }
        if let Some(header) = self.get(&HeaderIdentifier::Target) {
            header.encode(&mut buf[start_idx..])?;
            start_idx += header.encoded_len();
        }

        // TODO(https://fxbug.dev/42076319): Encode ActionId immediately after ConnectionId when the ACTION
        // operation is supported. See OBEX 1.5 Section 2.2.20.

        // TODO(https://fxbug.dev/42076318): Encode Session Parameters before other headers when Reliable
        // Sessions are supported. See OBEX 1.5 Section 2.2.18.

        // Single Response Mode and its parameters are encoded immediately after ConnectionId /
        // Target, with SRMP following SRM. See OBEX 1.5 Sections 2.2.23, 2.2.24 and GOEP 2.1.1
        // Tables 5.8-5.11.
        if let Some(header) = self.get(&HeaderIdentifier::SingleResponseMode) {
            header.encode(&mut buf[start_idx..])?;
            start_idx += header.encoded_len();
        }
        if let Some(header) = self.get(&HeaderIdentifier::SingleResponseModeParameters) {
            header.encode(&mut buf[start_idx..])?;
            start_idx += header.encoded_len();
        }

        // All other headers can be encoded in any order.
        for (id, header) in &self.ids {
            if !Self::is_special_encoding_id(&id) {
                header.encode(&mut buf[start_idx..])?;
                start_idx += header.encoded_len();
            }
        }

        // The Body/EndOfBody header must be the last header in the packet.
        if let Some(header) = self.get(&HeaderIdentifier::Body) {
            header.encode(&mut buf[start_idx..])?;
            start_idx += header.encoded_len();
        }
        if let Some(header) = self.get(&HeaderIdentifier::EndOfBody) {
            header.encode(&mut buf[start_idx..])?;
        }

        Ok(())
    }
}

impl Decodable for HeaderSet {
    type Error = PacketError;

    fn decode(buf: &[u8]) -> Result<Self, Self::Error> {
        let mut headers = Self::new();
        let mut start_idx = 0;
        while start_idx < buf.len() {
            let (header, decoded_len) = Header::decode_with_len(&buf[start_idx..])?;
            start_idx += decoded_len;
            headers.add(header).map_err(|e| PacketError::data(format!("{e:?}")))?;
        }
        Ok(headers)
    }
}

#[cfg(test)]
#[track_caller]
pub(crate) fn expect_body(headers: &HeaderSet, expected: Vec<u8>) {
    match headers.get(&HeaderIdentifier::Body).expect("contains body") {
        Header::Body(v) => assert_eq!(v, &expected),
        x => panic!("Expected body, got: {x:?}"),
    }
}

#[cfg(test)]
#[track_caller]
pub(crate) fn expect_end_of_body(headers: &HeaderSet, expected: Vec<u8>) {
    match headers.get(&HeaderIdentifier::EndOfBody).expect("contains end of body") {
        Header::EndOfBody(v) => assert_eq!(v, &expected),
        x => panic!("Expected end of body, got: {x:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;
    use chrono::NaiveDate;

    use crate::header::Iso8601Time;

    use crate::header::{AuthenticationChallenge, NONCE_LEN};

    #[fuchsia::test]
    fn add_duplicate_header_is_ok() {
        let mut headers = HeaderSet::new();
        let header = Header::ConnectionId(ConnectionIdentifier(1));
        headers.add(header.clone()).expect("can add header");
        assert!(headers.contains_header(&HeaderIdentifier::ConnectionId));
        // Adding the same exact header (ID & Value) is OK. It's a no-op.
        assert_matches!(headers.add(header), Ok(_));
        assert!(headers.contains_header(&HeaderIdentifier::ConnectionId));
    }

    #[fuchsia::test]
    fn add_existing_header_is_error() {
        let mut headers = HeaderSet::new();
        headers.add(Header::ConnectionId(ConnectionIdentifier(2))).expect("can add header");
        assert!(headers.contains_header(&HeaderIdentifier::ConnectionId));
        // Adding the same header but with a different value is an error.
        assert_matches!(
            headers.add(Header::ConnectionId(ConnectionIdentifier(3))),
            Err(Error::AlreadyExists(HeaderIdentifier::ConnectionId))
        );
    }

    #[fuchsia::test]
    fn try_append_success() {
        let mut headers1 = HeaderSet::from_header(Header::name("foo"));
        let headers2 = HeaderSet::from_header(Header::Description("bar".into()));
        let () = headers1.try_append(headers2).expect("valid headers");
        assert!(headers1.contains_header(&HeaderIdentifier::Name));
        assert!(headers1.contains_header(&HeaderIdentifier::Description));
    }

    #[fuchsia::test]
    fn try_append_error() {
        let mut headers1 = HeaderSet::from_header(Header::name("foo"));
        let headers2 = HeaderSet::from_header(Header::name("bar"));
        assert_matches!(headers1.try_append(headers2), Err(Error::AlreadyExists(_)));
    }

    #[fuchsia::test]
    fn add_incompatible_header_is_error() {
        // Target cannot be added when ConnectionId exists.
        let mut headers = HeaderSet::from_header(Header::ConnectionId(ConnectionIdentifier(2)));
        assert_matches!(
            headers.add(Header::Target("123".into())),
            Err(Error::IncompatibleHeaders(..))
        );

        // Body cannot be added when EndOfBody exists.
        let mut headers = HeaderSet::from_header(Header::EndOfBody(vec![1]));
        assert_matches!(headers.add(Header::Body(vec![2])), Err(Error::IncompatibleHeaders(..)));

        // EndOfBody cannot be added when Body exists.
        let mut headers = HeaderSet::from_header(Header::Body(vec![1]));
        assert_matches!(
            headers.add(Header::EndOfBody(vec![2])),
            Err(Error::IncompatibleHeaders(..))
        );
    }

    #[fuchsia::test]
    fn remove_headers() {
        let mut headers =
            HeaderSet::from_headers(vec![Header::Count(123), Header::name("123")]).unwrap();
        assert!(headers.contains_header(&HeaderIdentifier::Count));
        assert!(headers.contains_header(&HeaderIdentifier::Name));
        assert!(headers.remove(&HeaderIdentifier::Count).is_some());
        assert!(!headers.contains_header(&HeaderIdentifier::Count));
        assert!(headers.remove(&HeaderIdentifier::Count).is_none());
        assert!(headers.remove(&HeaderIdentifier::Name).is_some());
        assert!(!headers.contains_header(&HeaderIdentifier::Name));
    }

    #[fuchsia::test]
    fn remove_body_headers() {
        let mut body_header = HeaderSet::from_header(Header::Body(vec![1, 2]));
        let mut end_of_body_header = HeaderSet::from_header(Header::EndOfBody(vec![7, 8, 9]));

        assert_eq!(end_of_body_header.remove_end_of_body(), Some(vec![7, 8, 9]));
        assert_eq!(end_of_body_header.remove_end_of_body(), None);

        assert_eq!(body_header.remove_body(), Some(vec![1, 2]));
        assert_eq!(body_header.remove_body(), None);

        // Body exists, but caller requests EndOfBody.
        let mut headers = HeaderSet::from_header(Header::Body(vec![1]));
        assert_eq!(headers.remove_end_of_body(), None);

        // EndOfBody exists, but caller requests Body.
        let mut headers = HeaderSet::from_header(Header::EndOfBody(vec![1]));
        assert_eq!(headers.remove_body(), None);
    }

    #[fuchsia::test]
    fn try_add_srm_success() {
        // Trying to add SRM when it is supported locally should add the SRM Header to the
        // collection.
        let mut headers = HeaderSet::new();
        let result = headers.try_add_srm(SingleResponseMode::Enable).expect("can add SRM");
        assert_eq!(result, SingleResponseMode::Enable);
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        // Trying to add SRM when it isn't supported locally shouldn't add the SRM to the
        // collection.
        let mut headers = HeaderSet::new();
        let result = headers.try_add_srm(SingleResponseMode::Disable).expect("can add SRM");
        assert_eq!(result, SingleResponseMode::Disable);
        assert_matches!(headers.get(&HeaderIdentifier::SingleResponseMode), None);
        // Trying to add SRM when it is already enabled in the collection and is supported locally
        // should be a no-op.
        let mut headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let result = headers.try_add_srm(SingleResponseMode::Enable).expect("can add SRM");
        assert_eq!(result, SingleResponseMode::Enable);
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Enable))
        );
        // Trying to add SRM when it already disabled in the collection and isn't supported locally
        // should be a no-op.
        let mut headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        let result = headers.try_add_srm(SingleResponseMode::Disable).expect("can add SRM");
        assert_eq!(result, SingleResponseMode::Disable);
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Disable))
        );
        // Trying to add SRM when it already disabled in the collection and is supported locally
        // should default to disabled.
        let mut headers = HeaderSet::from_header(SingleResponseMode::Disable.into());
        let result = headers.try_add_srm(SingleResponseMode::Enable).expect("can add SRM");
        assert_eq!(result, SingleResponseMode::Disable);
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Disable))
        );
    }

    #[fuchsia::test]
    fn try_add_srm_error() {
        // Trying to add SRM when it already enabled in the collection and isn't supported locally
        // is an Error. The collection itself is not modified.
        let mut headers = HeaderSet::from_header(SingleResponseMode::Enable.into());
        let result = headers.try_add_srm(SingleResponseMode::Disable);
        assert_matches!(result, Err(Error::SrmNotSupported));
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Enable))
        );

        let mut headers = HeaderSet::from_header(SingleResponseMode::Unsupported(0x02).into());
        let result = headers.try_add_srm(SingleResponseMode::Enable);
        assert_matches!(result, Err(Error::Other(_)));
        assert_matches!(
            headers.get(&HeaderIdentifier::SingleResponseMode),
            Some(Header::SingleResponseMode(SingleResponseMode::Unsupported(0x02)))
        );
    }

    #[fuchsia::test]
    fn try_add_connection_id_success() {
        let mut headers = HeaderSet::new();

        // No ID is a no-op.
        let () = headers.try_add_connection_id(&None).expect("success");
        assert!(!headers.contains_header(&HeaderIdentifier::ConnectionId));

        let () = headers.try_add_connection_id(&Some(ConnectionIdentifier(11))).expect("success");
        assert!(headers.contains_header(&HeaderIdentifier::ConnectionId));
    }

    #[fuchsia::test]
    fn try_add_connection_id_error() {
        // Trying to add the ID to a set that already contains one is an error.
        let mut headers = HeaderSet::from_header(Header::ConnectionId(ConnectionIdentifier(10)));
        assert_matches!(
            headers.try_add_connection_id(&Some(ConnectionIdentifier(11))),
            Err(Error::AlreadyExists(_))
        );

        // Trying to add the ID to a set with a Target header is an error.
        let mut headers = HeaderSet::from_header(Header::Target("foo".into()));
        assert_matches!(
            headers.try_add_connection_id(&Some(ConnectionIdentifier(1))),
            Err(Error::IncompatibleHeaders(..))
        );
    }

    #[fuchsia::test]
    fn encode_header_set() {
        let headers = HeaderSet::from_headers(vec![
            Header::ConnectionId(ConnectionIdentifier(1)),
            Header::EndOfBody(vec![1, 2, 3]),
        ])
        .expect("can build header set");

        // The total length should be the sum of the lengths of each Header in the set.
        assert_eq!(headers.encoded_len(), 11);
        let mut buf = vec![0; headers.encoded_len()];
        headers.encode(&mut buf[..]).expect("can encode headers");
        let expected_buf = [0xcb, 0x00, 0x00, 0x00, 0x01, 0x49, 0x00, 0x06, 0x01, 0x02, 0x03];
        assert_eq!(buf, expected_buf);
    }

    #[fuchsia::test]
    fn encode_header_set_enforces_ordering() {
        let headers = HeaderSet::from_headers(vec![
            Header::Body(vec![1, 2, 3]),
            Header::name("2"),
            Header::ConnectionId(ConnectionIdentifier(1)),
            SingleResponseModeParameters::Wait.into(),
            Header::SingleResponseMode(SingleResponseMode::Enable),
        ])
        .expect("can build header set");

        assert_eq!(headers.encoded_len(), 22);
        let mut buf = vec![0; headers.encoded_len()];
        headers.encode(&mut buf[..]).expect("can encode headers");
        // The higher priority headers will always be encoded first (ConnectionId, Target,
        // SingleResponseMode, SingleResponseModeParameters). For all others, the order is
        // arbitrary - currently based on `HeaderIdentifier` integer value to make encoding
        // deterministic. The lower priority headers will always be encoded last.
        let expected_buf = [
            0xcb, 0x00, 0x00, 0x00, 0x01, // ConnectionId
            0x97, 0x01, // SingleResponseMode
            0x98, 0x01, // SingleResponseModeParameters (Wait)
            0x01, 0x00, 0x07, 0x00, 0x32, 0x00, 0x00, // Name
            0x48, 0x00, 0x06, 0x01, 0x02, 0x03, // Body
        ];
        assert_eq!(buf, expected_buf);
    }

    #[fuchsia::test]
    fn encode_header_set_srmp_without_srm_enforces_ordering() {
        let headers = HeaderSet::from_headers(vec![
            Header::EndOfBody(vec![4, 5]),
            Header::name("2"),
            SingleResponseModeParameters::Wait.into(),
        ])
        .expect("can build header set");

        assert_eq!(headers.srmp(), Some(SingleResponseModeParameters::Wait));
        assert_eq!(headers.encoded_len(), 14);
        let mut buf = vec![0; headers.encoded_len()];
        headers.encode(&mut buf[..]).expect("can encode headers");
        let expected_buf = [
            0x98, 0x01, // SingleResponseModeParameters (Wait)
            0x01, 0x00, 0x07, 0x00, 0x32, 0x00, 0x00, // Name
            0x49, 0x00, 0x05, 0x04, 0x05, // EndOfBody
        ];
        assert_eq!(buf, expected_buf);

        let decoded = HeaderSet::decode(&buf[..]).expect("can decode headers");
        assert_eq!(decoded, headers);
        assert_eq!(HeaderSet::new().srmp(), None);
    }

    #[fuchsia::test]
    fn decode_header_set() {
        let buf = [
            0x05, 0x00, 0x09, 0x00, 0x68, 0x00, 0x65, 0x00,
            0x00, // Description = "he" (String)
            0xd6, 0x00, 0x00, 0x00, 0x05, // Permissions = 5 (u32)
            0x97, 0x01, // SRM = Enabled = 1 (u8)
        ];
        let headers = HeaderSet::decode(&buf[..]).expect("can decode into headers");
        let expected_body = Header::Description("he".into());
        let expected_permissions = Header::Permissions(5);
        let expected_srm = Header::SingleResponseMode(SingleResponseMode::Enable);
        let expected_headers =
            HeaderSet::from_headers(vec![expected_body, expected_permissions, expected_srm])
                .unwrap();
        assert_eq!(headers, expected_headers);
    }

    #[fuchsia::test]
    fn decode_partial_header_set_error() {
        // Decoding should fail if one of the headers is invalidly formatted.
        let buf = [
            0xd6, 0x00, 0x00, 0x00, 0x09, // Permissions = 9 (u32)
            0x97, 0x01, // SRM = 1 (u8)
            0xc4, 0x00, // Time4Byte but missing remaining bytes.
        ];
        let headers = HeaderSet::decode(&buf[..]);
        assert_matches!(headers, Err(PacketError::BufferTooSmall));
    }

    #[fuchsia::test]
    fn decode_and_roundtrip_header_set_with_local_time_iso8601() {
        // Local TimeIso8601 (35 bytes) followed immediately by another header.
        // SRM (`0x97`) is encoded first, followed by remaining headers in `HeaderIdentifier`
        // discriminant order (`0x44`, `0xd6`).
        let buf = [
            0x97, 0x01, // SRM = Enable
            0x44, 0x00, 0x23, // HI = TimeIso8601, total length = 35 bytes
            0x00, 0x32, 0x00, 0x30, 0x00, 0x32, 0x00, 0x33, 0x00, 0x30, 0x00, 0x32, 0x00, 0x32,
            0x00, 0x34, 0x00, 0x54, 0x00, 0x31, 0x00, 0x32, 0x00, 0x34, 0x00, 0x31, 0x00, 0x33,
            0x00, 0x30, 0x00, 0x00, // "20230224T124130\0" (local)
            0xd6, 0x00, 0x00, 0x00, 0x05, // Permissions = 5
        ];
        let naive = NaiveDate::from_ymd_opt(2023, 2, 24).unwrap().and_hms_opt(12, 41, 30).unwrap();
        let expected = HeaderSet::from_headers(vec![
            Header::TimeIso8601(Iso8601Time::Local(naive)),
            Header::SingleResponseMode(SingleResponseMode::Enable),
            Header::Permissions(5),
        ])
        .unwrap();

        let decoded = HeaderSet::decode(&buf).expect("can decode header set with local time");
        assert_eq!(decoded, expected);

        assert_eq!(decoded.encoded_len(), buf.len());
        let mut reencoded = vec![0; decoded.encoded_len()];
        decoded.encode(&mut reencoded).expect("can encode header set");
        assert_eq!(reencoded, buf);
        let roundtripped = HeaderSet::decode(&reencoded).expect("can decode re-encoded set");
        assert_eq!(roundtripped, expected);
    }

    #[fuchsia::test]
    fn decode_and_roundtrip_header_set_with_utc_time_iso8601() {
        // UTC TimeIso8601 (37 bytes) followed immediately by another header.
        // SRM (`0x97`) is encoded first, followed by remaining headers in `HeaderIdentifier`
        // discriminant order (`0x44`, `0xd6`).
        let buf = [
            0x97, 0x01, // SRM = Enable
            0x44, 0x00, 0x25, // HI = TimeIso8601, total length = 37 bytes
            0x00, 0x32, 0x00, 0x30, 0x00, 0x32, 0x00, 0x33, 0x00, 0x30, 0x00, 0x32, 0x00, 0x32,
            0x00, 0x34, 0x00, 0x54, 0x00, 0x31, 0x00, 0x32, 0x00, 0x34, 0x00, 0x31, 0x00, 0x33,
            0x00, 0x30, 0x00, 0x5a, 0x00, 0x00, // "20230224T124130Z\0" (UTC)
            0xd6, 0x00, 0x00, 0x00, 0x05, // Permissions = 5
        ];
        let naive = NaiveDate::from_ymd_opt(2023, 2, 24).unwrap().and_hms_opt(12, 41, 30).unwrap();
        let expected = HeaderSet::from_headers(vec![
            Header::TimeIso8601(Iso8601Time::Utc(naive.and_utc())),
            Header::SingleResponseMode(SingleResponseMode::Enable),
            Header::Permissions(5),
        ])
        .unwrap();

        let decoded = HeaderSet::decode(&buf).expect("can decode header set with utc time");
        assert_eq!(decoded, expected);

        assert_eq!(decoded.encoded_len(), buf.len());
        let mut reencoded = vec![0; decoded.encoded_len()];
        decoded.encode(&mut reencoded).expect("can encode header set");
        assert_eq!(reencoded, buf);
        let roundtripped = HeaderSet::decode(&reencoded).expect("can decode re-encoded set");
        assert_eq!(roundtripped, expected);
    }

    #[fuchsia::test]
    fn add_utc_time_iso8601_when_local_exists_is_error() {
        let naive = NaiveDate::from_ymd_opt(2023, 2, 24).unwrap().and_hms_opt(12, 41, 30).unwrap();
        let local = Header::TimeIso8601(Iso8601Time::Local(naive));
        let utc = Header::TimeIso8601(Iso8601Time::Utc(naive.and_utc()));

        let mut headers = HeaderSet::from_header(local.clone());
        // Adding the exact same Local header is a no-op.
        headers.add(local).expect("duplicate local time header is no-op");
        // Adding a UTC header with the same digits is a distinct value and must fail.
        assert_matches!(headers.add(utc), Err(Error::AlreadyExists(HeaderIdentifier::TimeIso8601)));
    }

    #[fuchsia::test]
    fn decode_header_set_with_unknown_auth_tlv_tag() {
        let nonce = [0xab; NONCE_LEN];
        // AuthenticationChallenge header (0x4D): total length 3 + 18 (nonce) + 4 (unknown tag 0x7f) = 25.
        let mut buf = vec![0x4d, 0x00, 0x19, 0x00, 0x10];
        buf.extend_from_slice(&nonce);
        buf.extend_from_slice(&[0x7f, 0x02, 0xde, 0xad]);
        // Immediately followed by a ConnectionId header.
        buf.extend_from_slice(&[0xcb, 0x00, 0x00, 0x00, 0x07]);

        let headers = HeaderSet::decode(&buf).expect("can decode header set");
        assert_eq!(
            headers.get(&HeaderIdentifier::AuthenticationChallenge),
            Some(&Header::AuthenticationChallenge(AuthenticationChallenge::new(nonce)))
        );
        assert_eq!(
            headers.get(&HeaderIdentifier::ConnectionId),
            Some(&Header::ConnectionId(ConnectionIdentifier(7)))
        );
    }

    #[fuchsia::test]
    fn application_parameters_lookup() {
        let mut headers = HeaderSet::from_header(Header::ConnectionId(ConnectionIdentifier(1)));
        assert_eq!(headers.application_parameters(), None);

        let expected: TagLengthValue = vec![(0x01, vec![0x0a, 0x00])].into();
        headers.add(Header::ApplicationParameters(expected.clone())).expect("add app params");
        assert_eq!(headers.application_parameters(), Some(&expected));
    }

    #[fuchsia::test]
    fn add_and_decode_merge_distinct_application_parameters_and_dedup_identical() {
        let p1 = Header::ApplicationParameters(vec![(0x01, vec![0x00, 0x0a])].into());
        let p2 = Header::ApplicationParameters(vec![(0x02, vec![0x00, 0x05])].into());
        let mut set = HeaderSet::from_header(p1.clone());
        // Adding identical ApplicationParameters is a no-op (does not duplicate TLVs).
        set.add(p1).expect("identical application parameters is no-op");
        set.add(p2).expect("distinct application parameters merges");
        let expected = Header::ApplicationParameters(
            vec![(0x01, vec![0x00, 0x0a]), (0x02, vec![0x00, 0x05])].into(),
        );
        assert_eq!(set.get(&HeaderIdentifier::ApplicationParameters), Some(&expected));

        // Single-packet wire decode uses the same merge rule across multiple 0x4C headers.
        let wire = [
            0x4c, 0x00, 0x07, 0x01, 0x02, 0x00, 0x0a, // ApplicationParameters (tag 0x01)
            0x4c, 0x00, 0x07, 0x02, 0x02, 0x00, 0x05, // ApplicationParameters (tag 0x02)
        ];
        let decoded = HeaderSet::decode(&wire).expect("multiple 0x4c headers merge on decode");
        assert_eq!(decoded.get(&HeaderIdentifier::ApplicationParameters), Some(&expected));
    }

    #[fuchsia::test]
    fn try_append_merges_application_parameters_and_dedups_identical() {
        let p1 = Header::ApplicationParameters(vec![(0x01, vec![0x00, 0x0a])].into());
        let mut headers1 = HeaderSet::from_header(p1.clone());
        // Repeating identical ApplicationParameters across packets must not duplicate TLVs.
        headers1.try_append(HeaderSet::from_header(p1)).expect("identical append is no-op");
        let headers2 = HeaderSet::from_header(Header::ApplicationParameters(
            vec![(0x02, vec![0x00, 0x05])].into(),
        ));
        headers1.try_append(headers2).expect("merge application parameters");
        assert_eq!(
            headers1.get(&HeaderIdentifier::ApplicationParameters),
            Some(&Header::ApplicationParameters(
                vec![(0x01, vec![0x00, 0x0a]), (0x02, vec![0x00, 0x05])].into(),
            ))
        );
    }

    #[fuchsia::test]
    fn try_append_rejects_oversized_application_parameters() {
        let existing = Header::ApplicationParameters(vec![(0x01, vec![0; 255]); 200].into());
        let mut headers1 = HeaderSet::from_header(existing.clone());
        let headers2 = HeaderSet::from_header(Header::ApplicationParameters(
            vec![(0x02, vec![0; 255]); 100].into(),
        ));
        assert_matches!(headers1.try_append(headers2), Err(Error::Packet(PacketError::DataLength)));
        assert_eq!(headers1.get(&HeaderIdentifier::ApplicationParameters), Some(&existing));
    }
}
