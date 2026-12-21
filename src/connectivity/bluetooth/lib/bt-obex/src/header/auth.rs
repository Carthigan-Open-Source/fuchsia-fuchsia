// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitflags::bitflags;
use log::trace;
use md5::{Digest, Md5};
use packet_encoding::Encodable;

use crate::error::{Error, PacketError};
use crate::header::Header;

/// Length, in bytes, of an OBEX authentication nonce (`0x00` in challenge, `0x02` in response).
/// Defined in OBEX 1.5 Sections 2.2.13 and 2.2.14.
pub const NONCE_LEN: usize = 16;

/// Length, in bytes, of an OBEX authentication MD5 request-digest (`0x00` in response).
/// Defined in OBEX 1.5 Section 2.2.14.
pub const DIGEST_LEN: usize = 16;

/// Maximum length, in bytes, of the optional User ID (`0x01` in response).
/// Defined in OBEX 1.5 Section 2.2.14.
pub const MAX_USER_ID_LEN: usize = 20;

/// Maximum length, in bytes, of the encoded realm text excluding the 1-byte character set prefix.
/// The entire Realm TLV value (`1 + data.len()`) must fit in a single TLV length byte (`u8::MAX`).
pub const MAX_REALM_DATA_LEN: usize = (u8::MAX as usize) - 1;

/// Minimum length of a TLV record: 1-byte tag + 1-byte length.
const TLV_HEADER_LEN: usize = 2;

/// `AuthenticationChallenge` TLV tag values (OBEX 1.5 Section 2.2.13).
const CHALLENGE_TAG_NONCE: u8 = 0x00;
const CHALLENGE_TAG_OPTIONS: u8 = 0x01;
const CHALLENGE_TAG_REALM: u8 = 0x02;

/// Expected byte length of the `Options` TLV value in `AuthenticationChallenge`.
const OPTIONS_LEN: usize = 1;

/// `AuthenticationResponse` TLV tag values (OBEX 1.5 Section 2.2.14).
const RESPONSE_TAG_DIGEST: u8 = 0x00;
const RESPONSE_TAG_USER_ID: u8 = 0x01;
const RESPONSE_TAG_NONCE: u8 = 0x02;

/// Separator byte placed between the raw nonce and password in the OBEX 1.5 MD5 digest input.
const DIGEST_SEPARATOR: u8 = b':';

bitflags! {
    /// Option flags for an OBEX `AuthenticationChallenge` header (tag `0x01`).
    /// Defined in OBEX 1.5 Section 2.2.13.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct ChallengeOptions: u8 {
        /// The responder must include a User ID (tag `0x01`) in the authentication response.
        const USER_ID_REQUIRED = 0b0000_0001;
        /// Access mode is read-only. When unset, full access is granted.
        const READ_ONLY = 0b0000_0010;
    }
}

/// Character set encoding identifier used as the first byte of an OBEX authentication `Realm`.
/// Defined in OBEX 1.5 Section 2.2.13 (referencing IrLMP).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RealmCharset {
    Ascii,
    Iso8859_1,
    Iso8859_2,
    Iso8859_3,
    Iso8859_4,
    Iso8859_5,
    Iso8859_6,
    Iso8859_7,
    Iso8859_8,
    Iso8859_9,
    Unicode,
    /// An unrecognized or vendor-specific character set code.
    Other(u8),
}

impl From<u8> for RealmCharset {
    fn from(value: u8) -> Self {
        match value {
            0x00 => Self::Ascii,
            0x01 => Self::Iso8859_1,
            0x02 => Self::Iso8859_2,
            0x03 => Self::Iso8859_3,
            0x04 => Self::Iso8859_4,
            0x05 => Self::Iso8859_5,
            0x06 => Self::Iso8859_6,
            0x07 => Self::Iso8859_7,
            0x08 => Self::Iso8859_8,
            0x09 => Self::Iso8859_9,
            0xFF => Self::Unicode,
            other => Self::Other(other),
        }
    }
}

impl From<RealmCharset> for u8 {
    fn from(charset: RealmCharset) -> Self {
        match charset {
            RealmCharset::Ascii => 0x00,
            RealmCharset::Iso8859_1 => 0x01,
            RealmCharset::Iso8859_2 => 0x02,
            RealmCharset::Iso8859_3 => 0x03,
            RealmCharset::Iso8859_4 => 0x04,
            RealmCharset::Iso8859_5 => 0x05,
            RealmCharset::Iso8859_6 => 0x06,
            RealmCharset::Iso8859_7 => 0x07,
            RealmCharset::Iso8859_8 => 0x08,
            RealmCharset::Iso8859_9 => 0x09,
            RealmCharset::Unicode => 0xFF,
            RealmCharset::Other(other) => other,
        }
    }
}

/// Human-readable display realm included in an OBEX `AuthenticationChallenge` (tag `0x02`).
///
/// The first byte on the wire encodes `charset`, and the remaining bytes encode the text in that
/// character set. Total TLV value length (`1 + data.len()`) is bounded by `u8::MAX` (`255`).
/// Defined in OBEX 1.5 Section 2.2.13.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Realm {
    charset: RealmCharset,
    data: Vec<u8>,
}

impl Realm {
    /// Creates a new `Realm` with the given character set and raw byte payload.
    /// Returns [`PacketError::DataLength`] if `1 + data.len() > u8::MAX`.
    pub fn new(charset: RealmCharset, data: Vec<u8>) -> Result<Self, PacketError> {
        if data.len() > MAX_REALM_DATA_LEN {
            return Err(PacketError::DataLength);
        }
        Ok(Self { charset, data })
    }

    /// Creates an ASCII `Realm` from `text`.
    /// Returns an error if `text` contains non-ASCII characters or exceeds [`MAX_REALM_DATA_LEN`].
    pub fn from_ascii(text: &str) -> Result<Self, PacketError> {
        if !text.is_ascii() {
            return Err(PacketError::data("realm text is not ASCII"));
        }
        Self::new(RealmCharset::Ascii, text.as_bytes().to_vec())
    }

    /// Creates a UTF-16BE (`RealmCharset::Unicode`) `Realm` from `text`.
    /// Returns [`PacketError::DataLength`] if the encoded byte length exceeds
    /// [`MAX_REALM_DATA_LEN`].
    pub fn from_unicode(text: &str) -> Result<Self, PacketError> {
        let data: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        Self::new(RealmCharset::Unicode, data)
    }

    pub fn charset(&self) -> RealmCharset {
        self.charset
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Attempts to decode the realm payload as a Rust `String` for supported character sets
    /// (`Ascii`, `Iso8859_1`, and big-endian UTF-16 `Unicode`). Returns `None` for other character
    /// sets or malformed byte payloads.
    pub fn text(&self) -> Option<String> {
        match self.charset {
            RealmCharset::Ascii => {
                if !self.data.is_ascii() {
                    return None;
                }
                String::from_utf8(self.data.clone()).ok()
            }
            RealmCharset::Iso8859_1 => Some(self.data.iter().map(|&b| char::from(b)).collect()),
            RealmCharset::Unicode => {
                if self.data.len() % 2 != 0 {
                    return None;
                }
                let units: Vec<u16> = self
                    .data
                    .chunks_exact(2)
                    .map(|chunk| u16::from_be_bytes([chunk[0], chunk[1]]))
                    .collect();
                String::from_utf16(&units).ok()
            }
            _ => None,
        }
    }

    /// Length of the encoded TLV value (`1` charset byte + payload bytes).
    fn value_len(&self) -> usize {
        1 + self.data.len()
    }
}

impl TryFrom<&[u8]> for Realm {
    type Error = PacketError;

    fn try_from(src: &[u8]) -> Result<Self, Self::Error> {
        if src.is_empty() || src.len() > u8::MAX as usize {
            return Err(PacketError::DataLength);
        }
        let charset = RealmCharset::from(src[0]);
        Ok(Self { charset, data: src[1..].to_vec() })
    }
}

/// Iterator over TLV triplets (`tag: u8, length: u8, value: [u8; length]`).
struct TlvIter<'a> {
    remaining: &'a [u8],
}

impl<'a> TlvIter<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { remaining: buf }
    }
}

impl<'a> Iterator for TlvIter<'a> {
    type Item = Result<(u8, &'a [u8]), PacketError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining.is_empty() {
            return None;
        }
        if self.remaining.len() < TLV_HEADER_LEN {
            self.remaining = &[];
            return Some(Err(PacketError::DataLength));
        }
        let tag = self.remaining[0];
        let value_len = usize::from(self.remaining[1]);
        let rest = &self.remaining[TLV_HEADER_LEN..];
        if rest.len() < value_len {
            self.remaining = &[];
            return Some(Err(PacketError::DataLength));
        }
        let (value, tail) = rest.split_at(value_len);
        self.remaining = tail;
        Some(Ok((tag, value)))
    }
}

/// Writes a TLV record `(tag, value.len() as u8, value)` into `buf`, returning bytes written.
fn write_tlv(buf: &mut [u8], tag: u8, value: &[u8]) -> Result<usize, PacketError> {
    let value_len = u8::try_from(value.len()).map_err(|_| PacketError::DataLength)?;
    let total_len = TLV_HEADER_LEN.checked_add(value.len()).ok_or(PacketError::DataLength)?;
    if buf.len() < total_len {
        return Err(PacketError::BufferTooSmall);
    }
    buf[0] = tag;
    buf[1] = value_len;
    buf[TLV_HEADER_LEN..total_len].copy_from_slice(value);
    Ok(total_len)
}

/// Compares two digest arrays in constant time without short-circuiting.
fn constant_time_eq(left: &[u8; DIGEST_LEN], right: &[u8; DIGEST_LEN]) -> bool {
    let mut diff: u8 = 0;
    for (lhs, rhs) in left.iter().zip(right.iter()) {
        diff |= lhs ^ rhs;
    }
    std::hint::black_box(diff) == 0
}

/// OBEX Authentication Challenge header (`0x4D`).
///
/// Carries a mandatory 16-byte nonce and optional option flags and display realm.
/// Defined in OBEX 1.5 Sections 2.2.13 and 3.6.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AuthenticationChallenge {
    nonce: [u8; NONCE_LEN],
    options: Option<ChallengeOptions>,
    realm: Option<Realm>,
}

impl AuthenticationChallenge {
    /// Creates a new challenge with the given 16-byte `nonce` and no optional fields.
    pub fn new(nonce: [u8; NONCE_LEN]) -> Self {
        Self { nonce, options: None, realm: None }
    }

    /// Sets the optional [`ChallengeOptions`] flags on this challenge.
    pub fn with_options(mut self, options: ChallengeOptions) -> Self {
        self.options = Some(options);
        self
    }

    /// Sets the optional display [`Realm`] on this challenge.
    pub fn with_realm(mut self, realm: Realm) -> Self {
        self.realm = Some(realm);
        self
    }

    pub fn nonce(&self) -> &[u8; NONCE_LEN] {
        &self.nonce
    }

    pub fn options(&self) -> Option<ChallengeOptions> {
        self.options
    }

    pub fn realm(&self) -> Option<&Realm> {
        self.realm.as_ref()
    }

    /// Returns `true` if the challenge requires the responder to include a User ID.
    pub fn is_user_id_required(&self) -> bool {
        self.options.is_some_and(|opts| opts.contains(ChallengeOptions::USER_ID_REQUIRED))
    }

    /// Returns `true` if the challenge advertises read-only access mode.
    pub fn is_read_only(&self) -> bool {
        self.options.is_some_and(|opts| opts.contains(ChallengeOptions::READ_ONLY))
    }

    /// Computes the OBEX 1.5 MD5 request-digest: `MD5(nonce || ":" || password)`.
    ///
    /// Both `nonce` and `password` are hashed as raw bytes without null terminators.
    /// MD5 is mandated for wire compatibility by the legacy IrDA OBEX 1.5 specification.
    pub fn compute_digest(nonce: &[u8; NONCE_LEN], password: &[u8]) -> [u8; DIGEST_LEN] {
        let mut hasher = Md5::new();
        hasher.update(nonce);
        hasher.update([DIGEST_SEPARATOR]);
        hasher.update(password);
        hasher.finalize().into()
    }

    /// Builds an [`AuthenticationResponse`] answering this challenge using `password` and the
    /// optional `user_id`.
    ///
    /// Returns [`Error::AuthenticationFailed`] if this challenge requires a User ID and `user_id`
    /// is `None`, or if `user_id` exceeds [`MAX_USER_ID_LEN`] bytes.
    pub fn respond(
        &self,
        password: &[u8],
        user_id: Option<Vec<u8>>,
    ) -> Result<AuthenticationResponse, Error> {
        if self.is_user_id_required() && user_id.is_none() {
            return Err(Error::authentication_failed(
                "user ID is required by authentication challenge",
            ));
        }
        let digest = Self::compute_digest(&self.nonce, password);
        let mut response = AuthenticationResponse::new(digest).with_nonce(self.nonce);
        if let Some(id) = user_id {
            response = response.with_user_id(id).map_err(|_| {
                Error::authentication_failed(format!(
                    "user ID exceeds maximum length of {MAX_USER_ID_LEN} bytes"
                ))
            })?;
        }
        Ok(response)
    }

    /// Verifies that `response` matches this challenge and the given `password`.
    ///
    /// Checks:
    /// - If `response` echoes a nonce (tag `0x02`), it must match `self.nonce`.
    /// - If this challenge sets `USER_ID_REQUIRED`, `response` must include a User ID.
    /// - `response.request_digest()` matches `MD5(self.nonce || ":" || password)` using
    ///   constant-time comparison.
    pub fn verify_response(&self, response: &AuthenticationResponse, password: &[u8]) -> bool {
        if let Some(resp_nonce) = response.nonce() {
            if resp_nonce != &self.nonce {
                return false;
            }
        }
        if self.is_user_id_required() && response.user_id().is_none() {
            return false;
        }
        let expected = Self::compute_digest(&self.nonce, password);
        constant_time_eq(response.request_digest(), &expected)
    }
}

impl From<AuthenticationChallenge> for Header {
    fn from(challenge: AuthenticationChallenge) -> Self {
        Header::AuthenticationChallenge(challenge)
    }
}

impl Encodable for AuthenticationChallenge {
    type Error = PacketError;

    fn encoded_len(&self) -> usize {
        let mut len = TLV_HEADER_LEN + NONCE_LEN;
        if self.options.is_some() {
            len += TLV_HEADER_LEN + OPTIONS_LEN;
        }
        if let Some(realm) = &self.realm {
            len += TLV_HEADER_LEN + realm.value_len();
        }
        len
    }

    fn encode(&self, buf: &mut [u8]) -> Result<(), Self::Error> {
        let total = self.encoded_len();
        if buf.len() < total {
            return Err(PacketError::BufferTooSmall);
        }

        let mut offset = write_tlv(buf, CHALLENGE_TAG_NONCE, &self.nonce)?;
        if let Some(options) = self.options {
            offset += write_tlv(&mut buf[offset..], CHALLENGE_TAG_OPTIONS, &[options.bits()])?;
        }
        if let Some(realm) = &self.realm {
            let value_len = u8::try_from(realm.value_len()).map_err(|_| PacketError::DataLength)?;
            buf[offset] = CHALLENGE_TAG_REALM;
            buf[offset + 1] = value_len;
            buf[offset + TLV_HEADER_LEN] = u8::from(realm.charset);
            let data_start = offset + TLV_HEADER_LEN + 1;
            buf[data_start..data_start + realm.data.len()].copy_from_slice(&realm.data);
        }
        Ok(())
    }
}

impl TryFrom<&[u8]> for AuthenticationChallenge {
    type Error = PacketError;

    fn try_from(raw_data: &[u8]) -> Result<Self, Self::Error> {
        let mut nonce: Option<[u8; NONCE_LEN]> = None;
        let mut options: Option<ChallengeOptions> = None;
        let mut realm: Option<Realm> = None;

        for record in TlvIter::new(raw_data) {
            let (tag, value) = record?;
            match tag {
                CHALLENGE_TAG_NONCE => {
                    if nonce.is_some() {
                        return Err(PacketError::data(
                            "duplicate nonce tag in authentication challenge",
                        ));
                    }
                    let bytes: [u8; NONCE_LEN] =
                        value.try_into().map_err(|_| PacketError::DataLength)?;
                    nonce = Some(bytes);
                }
                CHALLENGE_TAG_OPTIONS => {
                    if options.is_some() {
                        return Err(PacketError::data(
                            "duplicate options tag in authentication challenge",
                        ));
                    }
                    if value.len() != OPTIONS_LEN {
                        return Err(PacketError::DataLength);
                    }
                    let raw_bits = value[0];
                    let unknown_bits = raw_bits & !ChallengeOptions::all().bits();
                    if unknown_bits != 0 {
                        trace!(
                            raw_bits,
                            unknown_bits;
                            "Ignoring reserved option bits in authentication challenge"
                        );
                    }
                    options = Some(ChallengeOptions::from_bits_truncate(raw_bits));
                }
                CHALLENGE_TAG_REALM => {
                    if realm.is_some() {
                        return Err(PacketError::data(
                            "duplicate realm tag in authentication challenge",
                        ));
                    }
                    realm = Some(Realm::try_from(value)?);
                }
                unknown => {
                    trace!(
                        tag = unknown,
                        len = value.len();
                        "Skipping unknown tag in authentication challenge"
                    );
                }
            }
        }

        let nonce = nonce.ok_or_else(|| {
            PacketError::data("missing mandatory nonce tag in authentication challenge")
        })?;
        Ok(Self { nonce, options, realm })
    }
}

/// OBEX Authentication Response header (`0x4E`).
///
/// Carries a mandatory 16-byte MD5 request-digest and optional User ID (`0..=20` bytes) and
/// echoed 16-byte challenge nonce. Defined in OBEX 1.5 Sections 2.2.14 and 3.6.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct AuthenticationResponse {
    request_digest: [u8; DIGEST_LEN],
    user_id: Option<Vec<u8>>,
    nonce: Option<[u8; NONCE_LEN]>,
}

impl AuthenticationResponse {
    /// Creates a new response containing the mandatory 16-byte `request_digest`.
    pub fn new(request_digest: [u8; DIGEST_LEN]) -> Self {
        Self { request_digest, user_id: None, nonce: None }
    }

    /// Sets the optional User ID.
    /// Returns [`PacketError::DataLength`] if `user_id.len() > MAX_USER_ID_LEN` (`20`).
    pub fn with_user_id(mut self, user_id: Vec<u8>) -> Result<Self, PacketError> {
        if user_id.len() > MAX_USER_ID_LEN {
            return Err(PacketError::DataLength);
        }
        self.user_id = Some(user_id);
        Ok(self)
    }

    /// Sets the optional 16-byte echoed challenge nonce.
    pub fn with_nonce(mut self, nonce: [u8; NONCE_LEN]) -> Self {
        self.nonce = Some(nonce);
        self
    }

    pub fn request_digest(&self) -> &[u8; DIGEST_LEN] {
        &self.request_digest
    }

    pub fn user_id(&self) -> Option<&[u8]> {
        self.user_id.as_deref()
    }

    pub fn nonce(&self) -> Option<&[u8; NONCE_LEN]> {
        self.nonce.as_ref()
    }
}

impl From<AuthenticationResponse> for Header {
    fn from(response: AuthenticationResponse) -> Self {
        Header::AuthenticationResponse(response)
    }
}

impl Encodable for AuthenticationResponse {
    type Error = PacketError;

    fn encoded_len(&self) -> usize {
        let mut len = TLV_HEADER_LEN + DIGEST_LEN;
        if let Some(user_id) = &self.user_id {
            len += TLV_HEADER_LEN + user_id.len();
        }
        if self.nonce.is_some() {
            len += TLV_HEADER_LEN + NONCE_LEN;
        }
        len
    }

    fn encode(&self, buf: &mut [u8]) -> Result<(), Self::Error> {
        if let Some(user_id) = &self.user_id {
            if user_id.len() > MAX_USER_ID_LEN {
                return Err(PacketError::DataLength);
            }
        }
        let total = self.encoded_len();
        if buf.len() < total {
            return Err(PacketError::BufferTooSmall);
        }

        let mut offset = write_tlv(buf, RESPONSE_TAG_DIGEST, &self.request_digest)?;
        if let Some(user_id) = &self.user_id {
            offset += write_tlv(&mut buf[offset..], RESPONSE_TAG_USER_ID, user_id)?;
        }
        if let Some(nonce) = &self.nonce {
            let _ = write_tlv(&mut buf[offset..], RESPONSE_TAG_NONCE, nonce)?;
        }
        Ok(())
    }
}

impl TryFrom<&[u8]> for AuthenticationResponse {
    type Error = PacketError;

    fn try_from(raw_data: &[u8]) -> Result<Self, Self::Error> {
        let mut request_digest: Option<[u8; DIGEST_LEN]> = None;
        let mut user_id: Option<Vec<u8>> = None;
        let mut nonce: Option<[u8; NONCE_LEN]> = None;

        for record in TlvIter::new(raw_data) {
            let (tag, value) = record?;
            match tag {
                RESPONSE_TAG_DIGEST => {
                    if request_digest.is_some() {
                        return Err(PacketError::data(
                            "duplicate request-digest tag in authentication response",
                        ));
                    }
                    let bytes: [u8; DIGEST_LEN] =
                        value.try_into().map_err(|_| PacketError::DataLength)?;
                    request_digest = Some(bytes);
                }
                RESPONSE_TAG_USER_ID => {
                    if user_id.is_some() {
                        return Err(PacketError::data(
                            "duplicate user ID tag in authentication response",
                        ));
                    }
                    if value.len() > MAX_USER_ID_LEN {
                        return Err(PacketError::DataLength);
                    }
                    user_id = Some(value.to_vec());
                }
                RESPONSE_TAG_NONCE => {
                    if nonce.is_some() {
                        return Err(PacketError::data(
                            "duplicate nonce tag in authentication response",
                        ));
                    }
                    let bytes: [u8; NONCE_LEN] =
                        value.try_into().map_err(|_| PacketError::DataLength)?;
                    nonce = Some(bytes);
                }
                unknown => {
                    trace!(
                        tag = unknown,
                        len = value.len();
                        "Skipping unknown tag in authentication response"
                    );
                }
            }
        }

        let request_digest = request_digest.ok_or_else(|| {
            PacketError::data("missing mandatory request-digest tag in authentication response")
        })?;
        Ok(Self { request_digest, user_id, nonce })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use assert_matches::assert_matches;

    const SAMPLE_NONCE: [u8; NONCE_LEN] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];

    #[fuchsia::test]
    fn challenge_options_bit_polarity() {
        assert_eq!(ChallengeOptions::default().bits(), 0x00);
        assert_eq!(ChallengeOptions::USER_ID_REQUIRED.bits(), 0x01);
        assert_eq!(ChallengeOptions::READ_ONLY.bits(), 0x02);
        let both = ChallengeOptions::USER_ID_REQUIRED | ChallengeOptions::READ_ONLY;
        assert_eq!(both.bits(), 0x03);
    }

    #[fuchsia::test]
    fn realm_charset_round_trip() {
        let known = [
            (0x00, RealmCharset::Ascii),
            (0x01, RealmCharset::Iso8859_1),
            (0x02, RealmCharset::Iso8859_2),
            (0x03, RealmCharset::Iso8859_3),
            (0x04, RealmCharset::Iso8859_4),
            (0x05, RealmCharset::Iso8859_5),
            (0x06, RealmCharset::Iso8859_6),
            (0x07, RealmCharset::Iso8859_7),
            (0x08, RealmCharset::Iso8859_8),
            (0x09, RealmCharset::Iso8859_9),
            (0xFF, RealmCharset::Unicode),
            (0x0A, RealmCharset::Other(0x0A)),
            (0x42, RealmCharset::Other(0x42)),
        ];
        for (byte, expected) in known {
            assert_eq!(RealmCharset::from(byte), expected);
            assert_eq!(u8::from(expected), byte);
        }
    }

    #[fuchsia::test]
    fn realm_construction_and_text_decoding() {
        let ascii = Realm::from_ascii("My OBEX Server").expect("valid ASCII realm");
        assert_eq!(ascii.charset(), RealmCharset::Ascii);
        assert_eq!(ascii.data(), b"My OBEX Server");
        assert_eq!(ascii.text().as_deref(), Some("My OBEX Server"));

        // Non-ASCII rejected by `from_ascii`.
        assert_matches!(Realm::from_ascii("caf\u{00e9}"), Err(PacketError::Data(_)));

        // Non-ASCII raw bytes tagged as ASCII fail `text()`.
        let invalid_ascii = Realm::new(RealmCharset::Ascii, vec![0x80]).expect("valid length");
        assert_eq!(invalid_ascii.text(), None);

        // ISO-8859-1 maps single bytes 1:1 to Unicode scalars.
        let latin1 =
            Realm::new(RealmCharset::Iso8859_1, vec![b'c', b'a', b'f', 0xe9]).expect("valid realm");
        assert_eq!(latin1.text().as_deref(), Some("caf\u{00e9}"));

        // Unicode (UTF-16BE).
        let unicode = Realm::from_unicode("OBEX \u{2713}").expect("valid unicode realm");
        assert_eq!(unicode.charset(), RealmCharset::Unicode);
        assert_eq!(unicode.text().as_deref(), Some("OBEX \u{2713}"));

        // Odd-length UTF-16BE payload cannot decode cleanly.
        let odd_unicode =
            Realm::new(RealmCharset::Unicode, vec![0x00, 0x41, 0x00]).expect("valid length");
        assert_eq!(odd_unicode.text(), None);

        // Unpaired surrogate fails UTF-16 decoding.
        let bad_surrogate =
            Realm::new(RealmCharset::Unicode, vec![0xd8, 0x00]).expect("valid length");
        assert_eq!(bad_surrogate.text(), None);

        // Other charsets return None from `text()`.
        let other = Realm::new(RealmCharset::Iso8859_5, vec![0x41]).expect("valid length");
        assert_eq!(other.text(), None);
        let unknown = Realm::new(RealmCharset::Other(0x20), vec![0x41]).expect("valid length");
        assert_eq!(unknown.text(), None);

        // Length boundary: max 254 payload bytes (1 charset byte + 254 = 255 fits in u8).
        let max_realm =
            Realm::new(RealmCharset::Ascii, vec![b'a'; MAX_REALM_DATA_LEN]).expect("max ok");
        assert_eq!(max_realm.value_len(), u8::MAX as usize);
        assert_matches!(
            Realm::new(RealmCharset::Ascii, vec![b'a'; MAX_REALM_DATA_LEN + 1]),
            Err(PacketError::DataLength)
        );

        // Empty slice fails TryFrom.
        assert_matches!(Realm::try_from(&[][..]), Err(PacketError::DataLength));
        // Over-long slice fails TryFrom.
        let too_long = vec![0x00; 256];
        assert_matches!(Realm::try_from(too_long.as_slice()), Err(PacketError::DataLength));
    }

    #[fuchsia::test]
    fn challenge_encode_decode_round_trip() {
        // Minimal challenge (nonce only).
        let minimal = AuthenticationChallenge::new(SAMPLE_NONCE);
        assert!(!minimal.is_user_id_required());
        assert!(!minimal.is_read_only());
        assert_eq!(minimal.encoded_len(), 18);
        let mut buf = vec![0u8; minimal.encoded_len()];
        minimal.encode(&mut buf).expect("can encode minimal challenge");
        let mut expected = vec![0x00, 0x10];
        expected.extend_from_slice(&SAMPLE_NONCE);
        assert_eq!(buf, expected);
        assert_eq!(AuthenticationChallenge::try_from(buf.as_slice()).expect("decode"), minimal);

        // Buffer too small.
        let mut short_buf = vec![0u8; minimal.encoded_len() - 1];
        assert_matches!(minimal.encode(&mut short_buf), Err(PacketError::BufferTooSmall));

        // Full challenge (nonce + options + realm).
        let realm = Realm::from_ascii("test").expect("valid realm");
        let full = AuthenticationChallenge::new(SAMPLE_NONCE)
            .with_options(ChallengeOptions::USER_ID_REQUIRED | ChallengeOptions::READ_ONLY)
            .with_realm(realm.clone());
        assert!(full.is_user_id_required());
        assert!(full.is_read_only());
        assert_eq!(
            full.options(),
            Some(ChallengeOptions::USER_ID_REQUIRED | ChallengeOptions::READ_ONLY)
        );
        assert_eq!(full.realm(), Some(&realm));
        // Nonce (18) + options (3) + realm (2 + 1 charset + 4 "test" = 7) = 28 bytes.
        assert_eq!(full.encoded_len(), 28);
        let mut buf = vec![0u8; full.encoded_len()];
        full.encode(&mut buf).expect("can encode full challenge");
        let mut expected = vec![0x00, 0x10];
        expected.extend_from_slice(&SAMPLE_NONCE);
        expected.extend_from_slice(&[0x01, 0x01, 0x03]);
        expected.extend_from_slice(&[0x02, 0x05, 0x00, b't', b'e', b's', b't']);
        assert_eq!(buf, expected);
        assert_eq!(AuthenticationChallenge::try_from(buf.as_slice()).expect("decode"), full);
    }

    #[fuchsia::test]
    fn challenge_decode_unordered_unknown_tags_and_reserved_option_bits() {
        // Realm before unknown tag before options (with reserved upper bit 0x80) before nonce.
        let mut raw = vec![
            0x02, 0x03, 0x00, b'o', b'k', // Realm: ASCII "ok"
            0x7F, 0x02, 0xde, 0xad, // Unknown tag (skipped)
            0x01, 0x01, 0x82, // Options: READ_ONLY | unknown bit 0x80
            0x00, 0x10, // Nonce
        ];
        raw.extend_from_slice(&SAMPLE_NONCE);

        let decoded = AuthenticationChallenge::try_from(raw.as_slice()).expect("decode succeeds");
        assert_eq!(decoded.nonce(), &SAMPLE_NONCE);
        assert_eq!(decoded.options(), Some(ChallengeOptions::READ_ONLY));
        assert!(!decoded.is_user_id_required());
        assert!(decoded.is_read_only());
        assert_eq!(decoded.realm(), Some(&Realm::from_ascii("ok").unwrap()));
    }

    #[fuchsia::test]
    fn challenge_decode_errors() {
        // Empty (missing nonce).
        assert_matches!(AuthenticationChallenge::try_from(&[][..]), Err(PacketError::Data(_)));

        // Missing mandatory nonce (only options present).
        assert_matches!(
            AuthenticationChallenge::try_from(&[0x01, 0x01, 0x01][..]),
            Err(PacketError::Data(_))
        );

        // Truncated TLV header (1 trailing byte).
        assert_matches!(
            AuthenticationChallenge::try_from(&[0x00][..]),
            Err(PacketError::DataLength)
        );

        // Truncated TLV value (claims length 16, only 4 bytes present).
        assert_matches!(
            AuthenticationChallenge::try_from(&[0x00, 0x10, 1, 2, 3, 4][..]),
            Err(PacketError::DataLength)
        );

        // Wrong nonce length (15 bytes and 17 bytes).
        let mut short_nonce = vec![0x00, 0x0f];
        short_nonce.extend_from_slice(&[0u8; 15]);
        assert_matches!(
            AuthenticationChallenge::try_from(short_nonce.as_slice()),
            Err(PacketError::DataLength)
        );
        let mut long_nonce = vec![0x00, 0x11];
        long_nonce.extend_from_slice(&[0u8; 17]);
        assert_matches!(
            AuthenticationChallenge::try_from(long_nonce.as_slice()),
            Err(PacketError::DataLength)
        );

        // Wrong options length (0 and 2 bytes).
        let mut bad_opts = vec![0x00, 0x10];
        bad_opts.extend_from_slice(&SAMPLE_NONCE);
        bad_opts.extend_from_slice(&[0x01, 0x00]);
        assert_matches!(
            AuthenticationChallenge::try_from(bad_opts.as_slice()),
            Err(PacketError::DataLength)
        );
        let mut bad_opts2 = vec![0x00, 0x10];
        bad_opts2.extend_from_slice(&SAMPLE_NONCE);
        bad_opts2.extend_from_slice(&[0x01, 0x02, 0x00, 0x00]);
        assert_matches!(
            AuthenticationChallenge::try_from(bad_opts2.as_slice()),
            Err(PacketError::DataLength)
        );

        // Empty realm TLV value (length 0, missing charset byte).
        let mut empty_realm = vec![0x00, 0x10];
        empty_realm.extend_from_slice(&SAMPLE_NONCE);
        empty_realm.extend_from_slice(&[0x02, 0x00]);
        assert_matches!(
            AuthenticationChallenge::try_from(empty_realm.as_slice()),
            Err(PacketError::DataLength)
        );

        // Duplicate nonce tag.
        let mut dup_nonce = vec![0x00, 0x10];
        dup_nonce.extend_from_slice(&SAMPLE_NONCE);
        dup_nonce.extend_from_slice(&[0x00, 0x10]);
        dup_nonce.extend_from_slice(&SAMPLE_NONCE);
        assert_matches!(
            AuthenticationChallenge::try_from(dup_nonce.as_slice()),
            Err(PacketError::Data(_))
        );

        // Duplicate options tag.
        let mut dup_opts = vec![0x00, 0x10];
        dup_opts.extend_from_slice(&SAMPLE_NONCE);
        dup_opts.extend_from_slice(&[0x01, 0x01, 0x00, 0x01, 0x01, 0x01]);
        assert_matches!(
            AuthenticationChallenge::try_from(dup_opts.as_slice()),
            Err(PacketError::Data(_))
        );

        // Duplicate realm tag.
        let mut dup_realm = vec![0x00, 0x10];
        dup_realm.extend_from_slice(&SAMPLE_NONCE);
        dup_realm.extend_from_slice(&[0x02, 0x01, 0x00, 0x02, 0x01, 0x00]);
        assert_matches!(
            AuthenticationChallenge::try_from(dup_realm.as_slice()),
            Err(PacketError::Data(_))
        );
    }

    #[fuchsia::test]
    fn response_encode_decode_round_trip() {
        let digest = [0xaa; DIGEST_LEN];

        // Minimal response (request-digest only).
        let minimal = AuthenticationResponse::new(digest);
        assert_eq!(minimal.encoded_len(), 18);
        let mut buf = vec![0u8; minimal.encoded_len()];
        minimal.encode(&mut buf).expect("encode minimal response");
        let mut expected = vec![0x00, 0x10];
        expected.extend_from_slice(&digest);
        assert_eq!(buf, expected);
        assert_eq!(AuthenticationResponse::try_from(buf.as_slice()).expect("decode"), minimal);

        // Buffer too small.
        let mut short_buf = vec![0u8; minimal.encoded_len() - 1];
        assert_matches!(minimal.encode(&mut short_buf), Err(PacketError::BufferTooSmall));

        // Full response (digest + user_id of max length 20 + nonce).
        let user_id = vec![b'u'; MAX_USER_ID_LEN];
        let full = AuthenticationResponse::new(digest)
            .with_user_id(user_id.clone())
            .expect("20-byte user id fits")
            .with_nonce(SAMPLE_NONCE);
        assert_eq!(full.request_digest(), &digest);
        assert_eq!(full.user_id(), Some(user_id.as_slice()));
        assert_eq!(full.nonce(), Some(&SAMPLE_NONCE));
        // 18 (digest) + 22 (user_id) + 18 (nonce) = 58 bytes.
        assert_eq!(full.encoded_len(), 58);
        let mut buf = vec![0u8; full.encoded_len()];
        full.encode(&mut buf).expect("encode full response");
        assert_eq!(AuthenticationResponse::try_from(buf.as_slice()).expect("decode"), full);

        // Empty user ID (0 bytes) is valid.
        let empty_uid =
            AuthenticationResponse::new(digest).with_user_id(vec![]).expect("empty user id ok");
        let mut buf = vec![0u8; empty_uid.encoded_len()];
        empty_uid.encode(&mut buf).expect("encode");
        assert_eq!(AuthenticationResponse::try_from(buf.as_slice()).expect("decode"), empty_uid);

        // User ID > 20 bytes is rejected by constructor.
        assert_matches!(
            AuthenticationResponse::new(digest).with_user_id(vec![b'x'; MAX_USER_ID_LEN + 1]),
            Err(PacketError::DataLength)
        );
    }

    #[fuchsia::test]
    fn response_decode_unordered_and_unknown_tags() {
        let digest = [0x11; DIGEST_LEN];
        let mut raw = vec![0x02, 0x10];
        raw.extend_from_slice(&SAMPLE_NONCE);
        raw.extend_from_slice(&[0x55, 0x03, 0x01, 0x02, 0x03]); // Unknown tag
        raw.extend_from_slice(&[0x01, 0x03, b'b', b'o', b'b']);
        raw.extend_from_slice(&[0x00, 0x10]);
        raw.extend_from_slice(&digest);

        let decoded = AuthenticationResponse::try_from(raw.as_slice()).expect("decode succeeds");
        assert_eq!(decoded.request_digest(), &digest);
        assert_eq!(decoded.user_id(), Some(&b"bob"[..]));
        assert_eq!(decoded.nonce(), Some(&SAMPLE_NONCE));
    }

    #[fuchsia::test]
    fn response_decode_errors() {
        let digest = [0x22; DIGEST_LEN];

        // Empty (missing digest).
        assert_matches!(AuthenticationResponse::try_from(&[][..]), Err(PacketError::Data(_)));

        // Missing mandatory request-digest (only user_id).
        assert_matches!(
            AuthenticationResponse::try_from(&[0x01, 0x03, b'a', b'b', b'c'][..]),
            Err(PacketError::Data(_))
        );

        // Truncated TLV header / value.
        assert_matches!(
            AuthenticationResponse::try_from(&[0x00][..]),
            Err(PacketError::DataLength)
        );
        assert_matches!(
            AuthenticationResponse::try_from(&[0x00, 0x10, 0x01, 0x02][..]),
            Err(PacketError::DataLength)
        );

        // Wrong digest length.
        let mut short_digest = vec![0x00, 0x0f];
        short_digest.extend_from_slice(&[0u8; 15]);
        assert_matches!(
            AuthenticationResponse::try_from(short_digest.as_slice()),
            Err(PacketError::DataLength)
        );

        // Over-long user ID (21 bytes).
        let mut long_uid = vec![0x00, 0x10];
        long_uid.extend_from_slice(&digest);
        long_uid.extend_from_slice(&[0x01, 21]);
        long_uid.extend_from_slice(&[b'z'; 21]);
        assert_matches!(
            AuthenticationResponse::try_from(long_uid.as_slice()),
            Err(PacketError::DataLength)
        );

        // Wrong echoed nonce length.
        let mut bad_nonce = vec![0x00, 0x10];
        bad_nonce.extend_from_slice(&digest);
        bad_nonce.extend_from_slice(&[0x02, 0x04, 1, 2, 3, 4]);
        assert_matches!(
            AuthenticationResponse::try_from(bad_nonce.as_slice()),
            Err(PacketError::DataLength)
        );

        // Duplicate request-digest tag.
        let mut dup_digest = vec![0x00, 0x10];
        dup_digest.extend_from_slice(&digest);
        dup_digest.extend_from_slice(&[0x00, 0x10]);
        dup_digest.extend_from_slice(&digest);
        assert_matches!(
            AuthenticationResponse::try_from(dup_digest.as_slice()),
            Err(PacketError::Data(_))
        );

        // Duplicate user ID tag.
        let mut dup_uid = vec![0x00, 0x10];
        dup_uid.extend_from_slice(&digest);
        dup_uid.extend_from_slice(&[0x01, 0x01, b'a', 0x01, 0x01, b'b']);
        assert_matches!(
            AuthenticationResponse::try_from(dup_uid.as_slice()),
            Err(PacketError::Data(_))
        );

        // Duplicate nonce tag.
        let mut dup_nonce = vec![0x00, 0x10];
        dup_nonce.extend_from_slice(&digest);
        dup_nonce.extend_from_slice(&[0x02, 0x10]);
        dup_nonce.extend_from_slice(&SAMPLE_NONCE);
        dup_nonce.extend_from_slice(&[0x02, 0x10]);
        dup_nonce.extend_from_slice(&SAMPLE_NONCE);
        assert_matches!(
            AuthenticationResponse::try_from(dup_nonce.as_slice()),
            Err(PacketError::Data(_))
        );
    }

    #[fuchsia::test]
    fn compute_digest_known_md5_vectors() {
        // MD5(0x00..=0x0f || ":" || "secret")
        let digest = AuthenticationChallenge::compute_digest(&SAMPLE_NONCE, b"secret");
        assert_eq!(
            digest,
            [
                0xf7, 0x56, 0x00, 0xcd, 0xbd, 0x52, 0x06, 0x4b, 0xea, 0x92, 0xec, 0xa3, 0x6d, 0x55,
                0x3b, 0x00
            ]
        );

        // MD5(0x00..=0x0f || ":" || "1234")
        let digest_pin = AuthenticationChallenge::compute_digest(&SAMPLE_NONCE, b"1234");
        assert_eq!(
            digest_pin,
            [
                0x82, 0xd5, 0x9f, 0xb9, 0x6d, 0x7d, 0x74, 0xaf, 0xc3, 0xab, 0x11, 0xc3, 0xbc, 0x77,
                0xb2, 0xe7
            ]
        );

        // MD5([0xab; 16] || ":" || "")
        let digest_empty = AuthenticationChallenge::compute_digest(&[0xab; NONCE_LEN], b"");
        assert_eq!(
            digest_empty,
            [
                0xdc, 0x76, 0x71, 0x2a, 0x8d, 0xbe, 0x4f, 0xc6, 0x46, 0xf1, 0x4c, 0x41, 0x30, 0x2d,
                0x2c, 0xaf
            ]
        );
    }

    #[fuchsia::test]
    fn challenge_respond_and_verify() {
        let password = b"secret";
        let challenge = AuthenticationChallenge::new(SAMPLE_NONCE);
        let response = challenge.respond(password, None).expect("can respond without user ID");
        assert_eq!(response.nonce(), Some(&SAMPLE_NONCE));
        assert_eq!(response.user_id(), None);
        assert!(challenge.verify_response(&response, password));

        // Wrong password rejected.
        assert!(!challenge.verify_response(&response, b"wrong"));
        assert!(!challenge.verify_response(&response, b"secret\0"));

        // Single-bit flip in the last byte of the digest is rejected.
        let mut flipped = *response.request_digest();
        flipped[DIGEST_LEN - 1] ^= 0x01;
        let bad_digest_response = AuthenticationResponse::new(flipped).with_nonce(SAMPLE_NONCE);
        assert!(!challenge.verify_response(&bad_digest_response, password));

        // Omitted echoed nonce is still verified against the challenge nonce.
        let omitted_nonce_response = AuthenticationResponse::new(*response.request_digest());
        assert!(challenge.verify_response(&omitted_nonce_response, password));

        // Wrong echoed nonce is rejected even when the digest matches.
        let wrong_nonce_response =
            AuthenticationResponse::new(*response.request_digest()).with_nonce([0xff; NONCE_LEN]);
        assert!(!challenge.verify_response(&wrong_nonce_response, password));

        // Challenge with USER_ID_REQUIRED rejects missing user ID on both respond and verify.
        let uid_challenge = AuthenticationChallenge::new(SAMPLE_NONCE)
            .with_options(ChallengeOptions::USER_ID_REQUIRED);
        assert_matches!(uid_challenge.respond(password, None), Err(Error::AuthenticationFailed(_)));
        assert!(!uid_challenge.verify_response(&response, password));

        // Over-long user ID rejected by respond().
        assert_matches!(
            uid_challenge.respond(password, Some(vec![b'a'; MAX_USER_ID_LEN + 1])),
            Err(Error::AuthenticationFailed(_))
        );

        // Valid user ID succeeds.
        let uid_response = uid_challenge
            .respond(password, Some(b"alice".to_vec()))
            .expect("valid user ID response");
        assert_eq!(uid_response.user_id(), Some(&b"alice"[..]));
        assert!(uid_challenge.verify_response(&uid_response, password));
    }
}
