// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/601777398): Support TFC (Traffic Flow Confidentiality)
// padding.
//! Parsing and serialization of Encapsulating Security Payload (ESP) packets.
//!
//! The ESP packet format is defined in [RFC 4303]:
//!
//! ```text
//! +---------------------------------------------------+
//! |          Security Parameters Index (SPI)          |  \
//! +---------------------------------------------------+   > header
//! |                  Sequence Number                  |  /
//! +---------------------------------------------------+
//! |       Initialization Vector (IV, variable)        |  > IV (optional)
//! +---------------------------------------------------+
//! |               Rest of Payload Data                |  \
//! +---------------------------------------------------+   |  ciphertext;
//! |                 Padding (0-255 bytes)             |   > EspPlaintext once
//! +-------------------------+-------------------------+   |  decrypted
//! |       Pad Length        |       Next Header       |  /
//! +-------------------------+-------------------------+
//! |       Integrity Check Value (ICV, variable)       |  > ICV
//! +---------------------------------------------------+
//! ```
//!
//! Per [RFC 4303 Section 2.3], an explicit IV is considered part of the
//! Payload Data field rather than a separate ESP header field, and is shown
//! separately above to illustrate how [`EspCiphertext`] and [`EspSealer`]
//! split it from the encrypted ciphertext.
//!
//! The cryptographic transform of a Security Association (its encryption and
//! integrity algorithms) is described by [`EspTransform`], which gives the
//! requirements the transform places on the layout of ESP packets, encrypts
//! them and decrypts them. [`NullEncryption`] is the NULL encryption algorithm
//! ([RFC 2410]) with no integrity algorithm, in which there is no IV or ICV and
//! the payload data, padding and trailer appear on the wire in plaintext.
//!
//! [`peek_spi`] gets the Security Parameters Index from the cleartext header,
//! which identifies the Security Association, whose transform determines the
//! lengths of the IV and ICV. Given the transform, [`EspCiphertext`] parses
//! the whole packet into the header, the IV, the ciphertext and the ICV.
//! [`EspCiphertext::decrypt_in_place`] has the transform verify
//! the ICV, which covers the header, and decrypt the ciphertext in place.
//! [`EspPlaintext`] then parses the decrypted ciphertext into the payload data,
//! padding and trailer. Parsed in sequence from one buffer, these leave the
//! buffer's body at the payload data.
//!
//! [`EspSealer::seal`] serializes payload data, lays out the header and IV
//! before it and the padding, trailer and ICV after it, and has the transform
//! write the IV, encrypt the ciphertext and compute the ICV. ESP is always the
//! outermost layer of that serialization. `seal` tells the serialization
//! context that the payload data is inside ESP (see
//! [`EspSerializationContext`]), so that the context doesn't, for example,
//! offload checksums in the payload data.
//!
//! [RFC 4303]: https://datatracker.ietf.org/doc/html/rfc4303
//! [RFC 4303 Section 2.3]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.3
//! [RFC 2410]: https://datatracker.ietf.org/doc/html/rfc2410

use core::num::NonZeroU32;

use packet::{
    BufferProvider, BufferView, BufferViewMut, ContiguousBufferMut, FragmentedBuffer,
    FragmentedBytesMut, GrowBufferMut, NestablePacketBuilder, NoOpSerializationContext,
    PacketBuilder, PacketConstraints, ParsablePacket, ParseMetadata, SerializationContext,
    SerializeError, SerializeTarget, Serializer,
};
use zerocopy::byteorder::network_endian::U32;
use zerocopy::{
    FromBytes, Immutable, IntoBytes, KnownLayout, Ref, SplitByteSlice, SplitByteSliceMut, Unaligned,
};

use crate::error::{ParseError, ParseResult};
use crate::ip::IpProtoExt;

#[derive(KnownLayout, FromBytes, IntoBytes, Immutable, Unaligned)]
#[repr(C)]
struct Header {
    spi: U32,
    seq: U32,
}

impl Header {
    /// The Security Parameters Index (SPI), which must have been validated to
    /// be nonzero by [`parse_header`].
    fn spi(&self) -> Spi {
        Spi::new(self.spi.get()).expect("SPI was validated to be nonzero in parse")
    }

    fn sequence_number(&self) -> u32 {
        self.seq.get()
    }
}

/// Parses the ESP header from the front of `buffer`.
fn parse_header<B: SplitByteSlice, BV: BufferView<B>>(
    buffer: &mut BV,
) -> ParseResult<Ref<B, Header>> {
    let header = buffer
        .take_obj_front::<Header>()
        .ok_or_else(debug_err_fn!(ParseError::Format, "too few bytes for header"))?;

    // Per [RFC 4303 Section 2.1], the SPI value of zero is reserved for local,
    // implementation-specific use and must not be sent on the wire.
    //
    // [RFC 4303 Section 2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.1
    if header.spi.get() == 0 {
        return debug_err!(Err(ParseError::Format), "zero SPI");
    }

    Ok(header)
}

#[derive(KnownLayout, FromBytes, IntoBytes, Immutable, Unaligned)]
#[repr(C)]
struct Trailer {
    pad_len: u8,
    next_header: u8,
}

/// The length of the ESP header (Security Parameters Index and Sequence
/// Number) in bytes.
pub const HEADER_LEN: usize = size_of::<Header>();

/// The length of the fixed part of the ESP trailer (Pad Length and Next
/// Header) in bytes.
pub const TRAILER_LEN: usize = size_of::<Trailer>();

/// A Security Parameters Index (SPI).
///
/// Per [RFC 4303 Section 2.1], the SPI value of zero is reserved for local,
/// implementation-specific use and must not be sent on the wire.
///
/// [RFC 4303 Section 2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.1
pub type Spi = NonZeroU32;

/// The alignment, in bytes, that the ciphertext (payload data, padding and
/// trailer) of an ESP packet must be a multiple of.
///
/// Per [RFC 4303 Section 2.4], the ciphertext must be a multiple of the
/// encryption algorithm's block size, and must terminate on a 4-byte boundary
/// regardless of the encryption algorithm.
///
/// [RFC 4303 Section 2.4]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.4
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum CiphertextAlignment {
    /// RFC 4303's minimum 4-byte alignment, for algorithms with a block size
    /// of at most 4 bytes, e.g. NULL (RFC 2410).
    #[default]
    FourBytes = 4,
    /// 8-byte blocks, e.g. 3DES-CBC.
    EightBytes = 8,
    /// 16-byte blocks, e.g. AES-CBC and Camellia-CBC.
    SixteenBytes = 16,
}

// The ciphertext must terminate on a 4-byte boundary regardless of the
// encryption algorithm, so every alignment must be a multiple of 4.
const _: () = assert!(CiphertextAlignment::FourBytes.get() % 4 == 0);
const _: () = assert!(CiphertextAlignment::EightBytes.get() % 4 == 0);
const _: () = assert!(CiphertextAlignment::SixteenBytes.get() % 4 == 0);

impl CiphertextAlignment {
    /// The alignment in bytes.
    pub const fn get(self) -> usize {
        self as usize
    }
}

/// The length, in bytes, of the Initialization Vector (IV) carried explicitly
/// at the start of the Payload Data field ([RFC 4303 Section 2.3]).
///
/// Per [RFC 4303 Section 2.3], the beginning of the next layer protocol header
/// must be aligned relative to the beginning of the ESP header to a multiple
/// of 4 bytes for IPv4 and 8 bytes for IPv6. Note that all crypto algorithms
/// for IPsec use an IV length that is a multiple of 8 bytes so that the
/// alignment requirement is satisfied without requiring any padding.
///
/// [RFC 4303 Section 2.3]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.3
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum IvLen {
    /// No explicit IV, e.g. NULL ([RFC 2410]) or implicit-IV algorithms
    /// ([RFC 8750]).
    ///
    /// [RFC 2410]: https://datatracker.ietf.org/doc/html/rfc2410
    /// [RFC 8750]: https://datatracker.ietf.org/doc/html/rfc8750
    #[default]
    Zero = 0,
    /// 8-byte IV, e.g. ChaCha20-Poly1305 ([RFC 7634]), AES-GCM ([RFC 4106])
    /// and 3DES-CBC.
    ///
    /// [RFC 7634]: https://datatracker.ietf.org/doc/html/rfc7634
    /// [RFC 4106]: https://datatracker.ietf.org/doc/html/rfc4106
    EightBytes = 8,
    /// 16-byte IV, e.g. AES-CBC ([RFC 3602]).
    ///
    /// [RFC 3602]: https://datatracker.ietf.org/doc/html/rfc3602
    SixteenBytes = 16,
}

// Even though technically the IV length could be some value that is not a
// multiple of 8, all algorithms that IPsec supports intentionally do so to
// avoid needing to add padding to satisfy the alignment requirements of the
// next layer protocol header.
const _: () = assert!(IvLen::Zero.get() % 8 == 0);
const _: () = assert!(IvLen::EightBytes.get() % 8 == 0);
const _: () = assert!(IvLen::SixteenBytes.get() % 8 == 0);

impl IvLen {
    /// The IV length in bytes.
    pub const fn get(self) -> usize {
        self as usize
    }
}

/// The transform of a Security Association: its encryption and integrity
/// algorithms.
///
/// An `EspTransform` describes the requirements the transform places on the
/// layout of ESP packets. It encrypts them and computes their ICV when they
/// are sealed by [`EspSealer::seal`], and verifies their ICV and decrypts them
/// when they are received (see [`EspCiphertext::decrypt_in_place`]).
pub trait EspTransform {
    /// The alignment that the ciphertext (payload data, padding and trailer)
    /// must be a multiple of.
    fn ciphertext_alignment(&self) -> CiphertextAlignment;

    /// The length of the Initialization Vector (IV) carried explicitly at the
    /// start of the Payload Data field ([RFC 4303 Section 2.3]), or
    /// [`IvLen::Zero`] if the encryption algorithm has no explicit IV.
    ///
    /// [RFC 4303 Section 2.3]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.3
    fn iv_len(&self) -> IvLen;

    /// The length of the Integrity Check Value (ICV) in bytes, or 0 if the
    /// Security Association has no integrity algorithm.
    fn icv_len(&self) -> usize;

    /// Writes the explicit IV into `iv`, encrypts `ciphertext` in place and
    /// writes the ICV into `icv`.
    ///
    /// `header` is the ESP header (Security Parameters Index and Sequence
    /// Number), which the ICV covers. `iv` is exactly [`Self::iv_len`] bytes
    /// long and zeroed. `ciphertext` holds the plaintext payload data, padding
    /// and trailer to encrypt, and its length is a multiple of
    /// [`Self::ciphertext_alignment`]. `icv` is exactly [`Self::icv_len`] bytes
    /// long and zeroed.
    ///
    /// If Extended Sequence Numbers are in use, the transform must include
    /// the high-order 32 bits of the sequence number, which aren't in
    /// `header`, in the ICV ([RFC 4303 Section 2.2.1]).
    ///
    /// [RFC 4303 Section 2.2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.2.1
    fn encrypt_in_place(&self, header: &[u8], iv: &mut [u8], ciphertext: &mut [u8], icv: &mut [u8]);

    /// Verifies the ICV of a received packet and decrypts `ciphertext` in
    /// place.
    ///
    /// `header` is the ESP header (Security Parameters Index and Sequence
    /// Number), which the ICV covers. `iv` is the explicit IV parsed from the
    /// start of the Payload Data field, and is exactly [`Self::iv_len`] bytes
    /// long. `ciphertext` holds the encrypted payload data, padding and
    /// trailer, and its length is a multiple of [`Self::ciphertext_alignment`].
    /// `icv` is exactly [`Self::icv_len`] bytes long.
    ///
    /// If Extended Sequence Numbers are in use, the transform must include
    /// the high-order 32 bits of the sequence number, which aren't in
    /// `header`, in the ICV ([RFC 4303 Section 2.2.1]).
    ///
    /// Returns [`IcvMismatch`] if the ICV is incorrect, in which case the
    /// contents of `ciphertext` are unspecified and must not be used.
    ///
    /// [RFC 4303 Section 2.2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.2.1
    fn decrypt_in_place(
        &self,
        header: &[u8],
        iv: &[u8],
        ciphertext: &mut [u8],
        icv: &[u8],
    ) -> Result<(), IcvMismatch>;
}

/// The Integrity Check Value of a received ESP packet is incorrect, so the
/// packet must be discarded ([RFC 4303 Section 3.4.4]).
///
/// [RFC 4303 Section 3.4.4]: https://datatracker.ietf.org/doc/html/rfc4303#section-3.4.4
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct IcvMismatch;

/// The NULL encryption algorithm ([RFC 2410]), with no integrity algorithm.
///
/// The payload data, padding and trailer are sent in plaintext, and there is
/// no IV or ICV.
///
/// [RFC 2410]: https://datatracker.ietf.org/doc/html/rfc2410
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct NullEncryption;

impl EspTransform for NullEncryption {
    fn ciphertext_alignment(&self) -> CiphertextAlignment {
        // NULL has a block size of 1 byte (RFC 2410 Section 2), so only RFC
        // 4303's minimum alignment applies.
        CiphertextAlignment::FourBytes
    }

    fn iv_len(&self) -> IvLen {
        IvLen::Zero
    }

    fn icv_len(&self) -> usize {
        0
    }

    fn encrypt_in_place(
        &self,
        _header: &[u8],
        _iv: &mut [u8],
        _ciphertext: &mut [u8],
        _icv: &mut [u8],
    ) {
    }

    fn decrypt_in_place(
        &self,
        _header: &[u8],
        _iv: &[u8],
        _ciphertext: &mut [u8],
        _icv: &[u8],
    ) -> Result<(), IcvMismatch> {
        Ok(())
    }
}

/// Peeks at the ESP header to get the Security Parameters Index (SPI).
///
/// An [`EspCiphertext`] can only be parsed given the transform of the packet's
/// Security Association, which is identified by the SPI. `peek_spi` gets the
/// SPI, so that the Security Association can be found, without advancing a
/// buffer.
///
/// Note that `peek_spi` only inspects the header, and so `peek_spi` succeeding
/// does not guarantee that a subsequent call to `parse` will also succeed.
pub fn peek_spi(mut bytes: &[u8]) -> ParseResult<Spi> {
    let header = parse_header(&mut &mut bytes)?;
    Ok(header.spi())
}

/// A received ESP packet, split into its header, its optional explicit IV, its
/// (possibly encrypted) payload data, padding and trailer, and its ICV.
///
/// An `EspCiphertext` is parsed from a whole ESP packet given the transform of
/// its Security Association (see [`peek_spi`] for finding it), which
/// determines the lengths of the IV and ICV and the alignment the ciphertext
/// must have. Parsing leaves the buffer's body at the ciphertext. Once
/// [`EspCiphertext::decrypt_in_place`] succeeds, parse an [`EspPlaintext`]
/// from it.
pub struct EspCiphertext<B> {
    header: Ref<B, Header>,
    iv: B,
    ciphertext: B,
    icv: B,
}

impl<'a, B: SplitByteSlice, T: EspTransform> ParsablePacket<B, &'a T> for EspCiphertext<B> {
    type Error = ParseError;

    fn parse_metadata(&self) -> ParseMetadata {
        ParseMetadata::from_packet(
            HEADER_LEN + self.iv.len(),
            self.ciphertext.len(),
            self.icv.len(),
        )
    }

    fn parse<BV: BufferView<B>>(mut buffer: BV, transform: &'a T) -> ParseResult<Self> {
        let header = parse_header(&mut buffer)?;

        // Per [RFC 4303 Section 2.3], an explicit IV, if used, is carried at
        // the start of the Payload Data field, immediately after the header.
        //
        // [RFC 4303 Section 2.3]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.3
        let iv = buffer
            .take_front(transform.iv_len().get())
            .ok_or_else(debug_err_fn!(ParseError::Format, "too few bytes for IV"))?;

        // The ICV is at a fixed offset from the end of the packet.
        let icv = buffer
            .take_back(transform.icv_len())
            .ok_or_else(debug_err_fn!(ParseError::Format, "too few bytes for ICV"))?;

        // Per [RFC 4303 Section 2.4], the ciphertext (payload data, padding
        // and trailer) must be a multiple of the encryption algorithm's block
        // size, and must terminate on a 4-byte boundary.
        //
        // [RFC 4303 Section 2.4]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.4
        let alignment = transform.ciphertext_alignment().get();
        if buffer.len() % alignment != 0 {
            return debug_err!(
                Err(ParseError::Format),
                "ciphertext length {} is not aligned to a multiple of {}",
                buffer.len(),
                alignment
            );
        }

        Ok(EspCiphertext { header, iv, ciphertext: buffer.into_rest(), icv })
    }
}

impl<B: SplitByteSlice> EspCiphertext<B> {
    /// The Security Parameters Index (SPI).
    pub fn spi(&self) -> Spi {
        self.header.spi()
    }

    /// The Sequence Number.
    ///
    /// Whether Extended Sequence Numbers are in use is negotiated as part of
    /// the Security Association ([RFC 4303 Section 2.2.1]). If they are, this
    /// is the low-order 32 bits of the sequence number.
    ///
    /// [RFC 4303 Section 2.2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.2.1
    pub fn sequence_number(&self) -> u32 {
        self.header.sequence_number()
    }

    /// The explicit Initialization Vector (IV), which is empty if the
    /// encryption algorithm has no explicit IV.
    pub fn iv(&self) -> &[u8] {
        &self.iv
    }

    /// The (possibly encrypted) payload data, padding and trailer.
    pub fn ciphertext(&self) -> &[u8] {
        &self.ciphertext
    }

    /// The Integrity Check Value (ICV), which is empty if the Security
    /// Association has no integrity algorithm.
    pub fn icv(&self) -> &[u8] {
        &self.icv
    }
}

impl<B: SplitByteSliceMut> EspCiphertext<B> {
    /// Has `transform`, which must be the transform this packet was parsed
    /// with, verify the ICV and decrypt the ciphertext in place.
    ///
    /// On success, the ciphertext holds the plaintext payload data, padding
    /// and trailer, to be parsed as an [`EspPlaintext`]. On failure, the packet
    /// must be discarded, and the contents of the ciphertext are unspecified.
    pub fn decrypt_in_place<T: EspTransform>(&mut self, transform: &T) -> Result<(), IcvMismatch> {
        let Self { header, iv, ciphertext, icv } = self;
        transform.decrypt_in_place(Ref::bytes(header), iv, ciphertext, icv)
    }
}

/// The plaintext contents of an ESP packet: the payload data followed by the
/// padding and the trailer.
///
/// An `EspPlaintext` is parsed from the ciphertext of an [`EspCiphertext`]
/// once [`EspCiphertext::decrypt_in_place`] has succeeded. `I` is the IP
/// version of the packet carrying the ESP packet, which determines the type of
/// the Next Header field.
pub struct EspPlaintext<B, I: IpProtoExt> {
    payload: B,
    padding: B,
    next_header: I::Proto,
}

impl<B: SplitByteSlice, I: IpProtoExt> ParsablePacket<B, ()> for EspPlaintext<B, I> {
    type Error = ParseError;

    fn parse_metadata(&self) -> ParseMetadata {
        ParseMetadata::from_packet(0, self.payload.len(), self.padding.len() + TRAILER_LEN)
    }

    fn parse<BV: BufferView<B>>(mut buffer: BV, _args: ()) -> ParseResult<Self> {
        // The trailer is at a fixed offset from the end of the plaintext, so
        // parse from the back.
        let trailer = buffer
            .take_obj_back::<Trailer>()
            .ok_or_else(debug_err_fn!(ParseError::Format, "too few bytes for trailer"))?;
        let Trailer { pad_len, next_header } = *trailer;
        let padding = buffer
            .take_back(pad_len.into())
            .ok_or_else(debug_err_fn!(ParseError::Format, "pad length exceeds payload"))?;

        // TODO(https://fxbug.dev/567135187): The default padding scheme is only
        // used if the encryption algorithm doesn't specify the padding
        // contents. Make this check depend on the transform once a transform
        // specifies its own padding.

        // Per [RFC 4303 Section 2.4], when the default padding scheme is used,
        // "the receiver SHOULD inspect the Padding field". This offers limited
        // protection against "cut and paste" attacks in the absence of other
        // integrity measures.
        //
        // [RFC 4303 Section 2.4]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.4
        if !padding.iter().copied().eq(1..=pad_len) {
            return debug_err!(Err(ParseError::Format), "non-default padding");
        }

        Ok(EspPlaintext { payload: buffer.into_rest(), padding, next_header: next_header.into() })
    }
}

impl<B: SplitByteSlice, I: IpProtoExt> EspPlaintext<B, I> {
    /// The payload data.
    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Consumes this plaintext and returns the payload data.
    ///
    /// Note that the returned `B` has the same lifetime as the buffer from
    /// which this plaintext was parsed. By contrast, the [`payload`] method
    /// returns a slice with the same lifetime as the receiver.
    ///
    /// [`payload`]: EspPlaintext::payload
    pub fn into_payload(self) -> B {
        self.payload
    }

    /// The Next Header field, which identifies the type of the payload data.
    pub fn next_header(&self) -> I::Proto {
        self.next_header
    }
}

/// ESP packet context relevant to serialization.
pub struct EspEnvelope;

/// A trait for contexts in which the payload data of ESP packets is serialized.
///
/// [`EspSealer::seal`] serializes the payload data within the state returned by
/// [`EspSerializationContext::envelope_to_state`]. The payload data may be
/// encrypted, and is covered by the ICV, so implementations must not offload
/// any checksum of a protocol encapsulated by ESP.
pub trait EspSerializationContext: SerializationContext {
    /// Converts an `EspEnvelope` into the serialization context's state.
    fn envelope_to_state(envelope: EspEnvelope) -> Self::ContextState;
}

impl EspSerializationContext for NoOpSerializationContext {
    fn envelope_to_state(_envelope: EspEnvelope) -> Self::ContextState {
        ()
    }
}

/// A [`PacketBuilder`] whose only purpose is to provide context state so that
/// checksum offloading can be disabled.
///
/// It has no header or footer because `EspSealer::seal` lays out the ESP header
/// and footer itself.
struct EspMarker;

impl NestablePacketBuilder for EspMarker {
    fn constraints(&self) -> PacketConstraints {
        PacketConstraints::UNCONSTRAINED
    }
}

impl<C: EspSerializationContext> PacketBuilder<C> for EspMarker {
    fn context_state(&self) -> C::ContextState {
        C::envelope_to_state(EspEnvelope)
    }

    fn serialize(
        &self,
        _context: &mut C,
        _target: &mut SerializeTarget<'_>,
        _body: FragmentedBytesMut<'_, '_>,
    ) {
    }
}

/// Seals payload data into ESP packets.
///
/// [`EspSealer::seal`] serializes payload data, lays out the ESP header before
/// it and the padding, trailer and ICV after it, and has the transform of the
/// Security Association encrypt it and compute the ICV. `EspSealer`
/// deliberately doesn't implement [`packet::PacketBuilder`], so ESP can't be
/// nested in another packet: it must be the outermost layer of its
/// serialization. `I` is the IP version of the packet carrying the ESP packet,
/// which determines the type of the Next Header field.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct EspSealer<I: IpProtoExt> {
    spi: Spi,
    seq: u32,
    next_header: I::Proto,
}

impl<I: IpProtoExt> EspSealer<I> {
    /// Constructs a new `EspSealer`.
    ///
    /// `seq` is the Sequence Number. If the Security Association uses
    /// Extended Sequence Numbers, it is the low-order 32 bits of the sequence
    /// number ([RFC 4303 Section 2.2.1]).
    ///
    /// [RFC 4303 Section 2.2.1]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.2.1
    pub fn new(spi: Spi, seq: u32, next_header: I::Proto) -> Self {
        EspSealer { spi, seq, next_header }
    }

    /// Serializes `body` and seals it into an ESP packet.
    ///
    /// The header is followed by an IV field of [`EspTransform::iv_len`] bytes,
    /// `body` (the payload data), the default padding, the trailer, and an ICV
    /// field of [`EspTransform::icv_len`] bytes. `transform` then writes the
    /// IV, encrypts the payload data, padding and trailer in place and computes
    /// the ICV.
    ///
    /// `body` is serialized with `provider`, which may reuse the buffer it
    /// contains. The ESP header, IV, padding, trailer and ICV depend on the
    /// length of the serialized payload, which `provider` is asked to surround
    /// with exactly enough room for them. The returned buffer's body is exactly
    /// the ESP packet. To send it, use the returned buffer as the body of an
    /// outer packet; because its length is exact, size limits applied by outer
    /// packets (e.g. the MTU) are exact too.
    ///
    /// `body` is serialized with `context`, which is told that `body` is inside
    /// ESP (see [`EspSerializationContext`]).
    pub fn seal<T, C, S, B, P>(
        &self,
        transform: &T,
        context: &mut C,
        body: S,
        provider: P,
    ) -> Result<B, (SerializeError<P::Error>, S)>
    where
        T: EspTransform,
        C: EspSerializationContext,
        S: Serializer<C, Buffer: FragmentedBuffer>,
        B: GrowBufferMut + ContiguousBufferMut,
        P: BufferProvider<S::Buffer, B>,
    {
        let ciphertext_alignment = transform.ciphertext_alignment().get();
        let iv_len = transform.iv_len().get();
        let icv_len = transform.icv_len();
        let provider = EspBufferProvider { provider, ciphertext_alignment, iv_len, icv_len };

        // Serialize the payload unconstrained, so that `provider` is asked for
        // exactly the payload's length, and reserves exactly the ESP header,
        // IV, padding, trailer and ICV around it. Serialize it within the ESP
        // context state, so that `context` knows that the payload is inside
        // ESP.
        let mut buffer = context.serialize_nested(
            &EspMarker,
            PacketConstraints::UNCONSTRAINED,
            |context, _constraints| body.serialize_outer(context, provider),
        )?;

        let payload_len = buffer.len();
        let pad_len = padding_len(payload_len, ciphertext_alignment);
        let ciphertext_len = payload_len + pad_len + TRAILER_LEN;
        let footer_len = pad_len + TRAILER_LEN + icv_len;
        // The provider may have reused a buffer with more room than requested,
        // so the header and IV go immediately before the payload and the footer
        // goes immediately after it.
        buffer.grow_front(HEADER_LEN + iv_len);
        buffer.grow_back(footer_len);
        let (header, rest) = buffer.as_mut().split_at_mut(HEADER_LEN);
        let (iv, rest) = rest.split_at_mut(iv_len);
        let (ciphertext, icv) = rest.split_at_mut(ciphertext_len);
        self.serialize_header(header);
        let pad_len = u8::try_from(pad_len).expect("pad length must fit in u8");
        self.serialize_trailer(pad_len, &mut ciphertext[payload_len..]);
        // Zero the IV and ICV so that no stale memory is exposed if the
        // transform doesn't write all of them.
        iv.fill(0);
        icv.fill(0);
        transform.encrypt_in_place(header, iv, ciphertext, icv);
        Ok(buffer)
    }

    fn serialize_header(&self, mut buffer: &mut [u8]) {
        (&mut buffer)
            .write_obj_front(&Header { spi: U32::new(self.spi.get()), seq: U32::new(self.seq) })
            .expect("too few bytes for ESP header");
    }

    /// Serializes `pad_len` bytes of padding followed by the trailer into
    /// `buffer`, which must be exactly `pad_len + TRAILER_LEN` bytes long.
    fn serialize_trailer(&self, pad_len: u8, buffer: &mut [u8]) {
        let (padding, trailer) = buffer.split_at_mut(pad_len.into());
        // TODO(https://fxbug.dev/567135187): The default padding scheme is only
        // used if the encryption algorithm doesn't specify the padding
        // contents. Use the transform's padding once a transform specifies its
        // own padding.

        // Per [RFC 4303 Section 2.4], use the default padding contents: a
        // series of integers starting at 1.
        //
        // [RFC 4303 Section 2.4]: https://datatracker.ietf.org/doc/html/rfc4303#section-2.4
        for (byte, value) in padding.iter_mut().zip(1u8..) {
            *byte = value;
        }
        trailer
            .copy_from_slice(Trailer { pad_len, next_header: self.next_header.into() }.as_bytes());
    }
}

/// A [`BufferProvider`] which surrounds the payload of an ESP packet with room
/// for exactly the ESP header and IV before it and the padding, trailer and
/// ICV after it, and defers to `P` to reuse or allocate the buffer.
///
/// The payload must be serialized unconstrained, so that the provider is asked
/// for exactly the payload's length, as documented by [`Serializer::serialize`].
struct EspBufferProvider<P> {
    provider: P,
    ciphertext_alignment: usize,
    iv_len: usize,
    icv_len: usize,
}

impl<P> EspBufferProvider<P> {
    /// Returns the length of the padding, trailer and ICV which follow
    /// `payload_len` bytes of payload data.
    fn footer_len(&self, payload_len: usize) -> usize {
        padding_len(payload_len, self.ciphertext_alignment) + TRAILER_LEN + self.icv_len
    }
}

impl<I: FragmentedBuffer, O, P: BufferProvider<I, O>> BufferProvider<I, O>
    for EspBufferProvider<P>
{
    type Error = P::Error;

    fn alloc_no_reuse(self, prefix: usize, body: usize, suffix: usize) -> Result<O, P::Error> {
        let footer_len = self.footer_len(prefix + body + suffix);
        self.provider.alloc_no_reuse(prefix + HEADER_LEN + self.iv_len, body, suffix + footer_len)
    }

    fn reuse_or_realloc(self, buffer: I, prefix: usize, suffix: usize) -> Result<O, (P::Error, I)> {
        let footer_len = self.footer_len(prefix + buffer.len() + suffix);
        self.provider.reuse_or_realloc(
            buffer,
            prefix + HEADER_LEN + self.iv_len,
            suffix + footer_len,
        )
    }
}

/// Returns the length of the padding required after `payload_len` bytes of
/// payload data, so that the trailer ends on a multiple of `alignment` bytes.
fn padding_len(payload_len: usize, alignment: usize) -> usize {
    let unpadded_len = payload_len + TRAILER_LEN;
    unpadded_len.next_multiple_of(alignment) - unpadded_len
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU16;

    use ip_test_macro::ip_test;
    use net_types::ip::{IpVersion, Ipv4, Ipv4Addr, Ipv6};
    use packet::{
        Buf, GrowBuffer as _, NestableSerializer as _, NoOpSerializationContext,
        NoReuseBufferProvider, ParseBuffer, ParseBufferMut, new_buf_vec,
    };
    use test_case::test_case;

    use super::*;
    use crate::ip::{IpExt, IpPacket, IpPacketBuilder, IpProto, Ipv4Proto};
    use crate::ipv4::{Ipv4Packet, Ipv4PacketBuilder};
    use crate::tcp::{TcpParseArgs, TcpSegment, TcpSegmentBuilder};
    use crate::testutil::parse_ip_packet;

    const SPI: Spi = Spi::new(0x4321).unwrap();
    const SEQ: u32 = 1;
    // The payload data bytes don't overlap with the default padding bytes
    // (1, 2, 3, ...), so that the two can't be confused.
    const BODY: [u8; 3] = [0xA1, 0xA2, 0xA3];

    // With `NullEncryption`, `body_len` bytes of payload data and the 2-byte
    // trailer require `expected_pad_len` bytes of padding so that the trailer
    // ends on a 4-byte boundary.
    #[ip_test(I)]
    #[test_case(0, 2; "2 bytes of padding")]
    #[test_case(1, 1; "1 byte of padding")]
    #[test_case(2, 0; "no padding")]
    #[test_case(3, 3; "3 bytes of padding")]
    fn test_null_round_trip<I: IpProtoExt>(body_len: usize, expected_pad_len: u8) {
        let body = &BODY[..body_len];
        let next_header: I::Proto = IpProto::Udp.into();
        let mut buf = EspSealer::<I>::new(SPI, SEQ, next_header)
            .seal(
                &NullEncryption,
                &mut NoOpSerializationContext,
                Buf::new(body.to_vec(), ..),
                NoReuseBufferProvider(new_buf_vec),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        // The body has no room, so the buffer was allocated with exactly enough
        // room for the ESP header, padding, trailer and ICV.
        assert_eq!((buf.prefix_len(), buf.suffix_len()), (0, 0));
        assert_eq!(
            buf.as_ref().len(),
            HEADER_LEN + body_len + usize::from(expected_pad_len) + TRAILER_LEN
        );

        // Peeking at the SPI doesn't advance `buf`.
        assert_eq!(peek_spi(buf.as_ref()), Ok(SPI));

        let mut ciphertext = buf.parse_with_mut::<_, EspCiphertext<_>>(&NullEncryption).unwrap();
        assert_eq!(ciphertext.spi(), SPI);
        assert_eq!(ciphertext.sequence_number(), SEQ);
        assert!(ciphertext.iv().is_empty());
        assert!(ciphertext.icv().is_empty());
        ciphertext.decrypt_in_place(&NullEncryption).unwrap();

        let plaintext = buf.parse::<EspPlaintext<_, I>>().unwrap();
        assert_eq!(plaintext.payload(), body);
        assert!(plaintext.padding.iter().copied().eq(1..=expected_pad_len));
        assert_eq!(plaintext.next_header(), next_header);
    }

    #[test]
    fn test_seal_alignment_iv_and_icv() {
        const ALIGNMENT: CiphertextAlignment = CiphertextAlignment::SixteenBytes;
        const IV_LEN: IvLen = IvLen::EightBytes;
        const IV: [u8; IV_LEN.get()] = [0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8];
        const ICV: [u8; 12] =
            [0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xCB, 0xCC];

        struct FakeTransform;

        impl EspTransform for FakeTransform {
            fn ciphertext_alignment(&self) -> CiphertextAlignment {
                ALIGNMENT
            }

            fn iv_len(&self) -> IvLen {
                IV_LEN
            }

            fn icv_len(&self) -> usize {
                ICV.len()
            }

            fn encrypt_in_place(
                &self,
                _header: &[u8],
                iv: &mut [u8],
                _ciphertext: &mut [u8],
                icv: &mut [u8],
            ) {
                iv.copy_from_slice(&IV);
                icv.copy_from_slice(&ICV);
            }

            fn decrypt_in_place(
                &self,
                _header: &[u8],
                iv: &[u8],
                _ciphertext: &mut [u8],
                icv: &[u8],
            ) -> Result<(), IcvMismatch> {
                assert_eq!(iv, IV);
                assert_eq!(icv, ICV);
                Ok(())
            }
        }

        let mut buf = EspSealer::<Ipv4>::new(SPI, SEQ, Ipv4Proto::Icmp)
            .seal(
                &FakeTransform,
                &mut NoOpSerializationContext,
                Buf::new(BODY.to_vec(), ..),
                NoReuseBufferProvider(new_buf_vec),
            )
            .map_err(|(err, _)| err)
            .unwrap();

        // 3 bytes of payload data and the 2-byte trailer require 11 bytes of
        // padding so that the trailer ends on a 16-byte boundary, and the ICV
        // follows the trailer.
        const EXPECTED_PAD_LEN: u8 = 11;
        let expected_ciphertext_len = BODY.len() + usize::from(EXPECTED_PAD_LEN) + TRAILER_LEN;
        assert_eq!(expected_ciphertext_len % ALIGNMENT.get(), 0);
        // The body has no room, so the buffer was allocated with exactly enough
        // room for the ESP header, IV, padding, trailer and ICV.
        assert_eq!((buf.prefix_len(), buf.suffix_len()), (0, 0));
        assert_eq!(buf.as_ref().len(), HEADER_LEN + IV.len() + expected_ciphertext_len + ICV.len());

        let mut ciphertext = buf.parse_with_mut::<_, EspCiphertext<_>>(&FakeTransform).unwrap();
        assert_eq!(ciphertext.iv(), IV);
        assert_eq!(ciphertext.ciphertext().len(), expected_ciphertext_len);
        assert_eq!(ciphertext.icv(), ICV);
        ciphertext.decrypt_in_place(&FakeTransform).unwrap();

        let plaintext = buf.parse::<EspPlaintext<_, Ipv4>>().unwrap();
        assert_eq!(plaintext.payload(), BODY);
        assert!(plaintext.padding.iter().copied().eq(1..=EXPECTED_PAD_LEN));
        assert_eq!(plaintext.next_header(), Ipv4Proto::Icmp);

        // Parsing in place leaves the buffer's body at the payload data, with
        // the ESP header and IV in the prefix and the padding, trailer and ICV
        // in the suffix.
        assert_eq!(buf.as_ref(), BODY);
        assert_eq!(buf.prefix_len(), HEADER_LEN + IV.len());
        assert_eq!(buf.suffix_len(), usize::from(EXPECTED_PAD_LEN) + TRAILER_LEN + ICV.len());
    }

    #[test]
    fn test_seal_zeroes_iv_and_icv() {
        const IV_LEN: IvLen = IvLen::EightBytes;
        const ICV_LEN: usize = 12;

        struct AssertZeroedTransform;

        impl EspTransform for AssertZeroedTransform {
            fn ciphertext_alignment(&self) -> CiphertextAlignment {
                CiphertextAlignment::FourBytes
            }

            fn iv_len(&self) -> IvLen {
                IV_LEN
            }

            fn icv_len(&self) -> usize {
                ICV_LEN
            }

            fn encrypt_in_place(
                &self,
                _header: &[u8],
                iv: &mut [u8],
                _ciphertext: &mut [u8],
                icv: &mut [u8],
            ) {
                assert_eq!(iv, [0; IV_LEN.get()]);
                assert_eq!(icv, [0; ICV_LEN]);
            }

            fn decrypt_in_place(
                &self,
                _header: &[u8],
                _iv: &[u8],
                _ciphertext: &mut [u8],
                _icv: &[u8],
            ) -> Result<(), IcvMismatch> {
                unreachable!("seal-only test should not call decrypt_in_place");
            }
        }

        // Allocate a dirty 0xFF-filled buffer to prove `EspSealer::seal`
        // zeroes the IV and ICV slices rather than relying on a zeroed alloc.
        let dirty_alloc = |len| Ok::<_, core::convert::Infallible>(Buf::new(vec![0xFF; len], ..));
        let mut buf = EspSealer::<Ipv4>::new(SPI, SEQ, Ipv4Proto::Icmp)
            .seal(
                &AssertZeroedTransform,
                &mut NoOpSerializationContext,
                Buf::new(BODY.to_vec(), ..),
                NoReuseBufferProvider(dirty_alloc),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        let ciphertext = buf.parse_with::<_, EspCiphertext<_>>(&AssertZeroedTransform).unwrap();
        assert_eq!(ciphertext.iv(), [0; IV_LEN.get()]);
        assert_eq!(ciphertext.icv(), [0; ICV_LEN]);
    }

    // Tests sealing a TCP segment in an IP packet (tunnel mode) in an ESP
    // packet carried by an outer IPv4 packet, and parsing it back.
    //
    // TODO(https://fxbug.dev/567135187): Also test an outer IPv6 packet once
    // the IPv6 parser supports ESP.
    #[ip_test(I)]
    fn test_tcp_in_ip_in_esp<I: IpExt>() {
        const PAYLOAD: &[u8] = b"hello";
        let inner_addr = *I::LOOPBACK_ADDRESS;
        let tcp_builder = TcpSegmentBuilder::new(
            inner_addr,
            inner_addr,
            NonZeroU16::new(1234).unwrap(),
            NonZeroU16::new(5678).unwrap(),
            1,
            None,
            u16::MAX,
        );
        let ip_builder = <I::PacketBuilder<NoOpSerializationContext> as IpPacketBuilder<_, I>>::new(
            inner_addr,
            inner_addr,
            64,
            IpProto::Tcp.into(),
        );
        let next_header = match I::VERSION {
            IpVersion::V4 => IpProto::Ipv4Encap,
            IpVersion::V6 => IpProto::Ipv6Encap,
        };

        let esp = EspSealer::<Ipv4>::new(SPI, SEQ, next_header.into())
            .seal(
                &NullEncryption,
                &mut NoOpSerializationContext,
                Buf::new(PAYLOAD.to_vec(), ..).wrap_in(tcp_builder).wrap_in(ip_builder),
                NoReuseBufferProvider(new_buf_vec),
            )
            .map_err(|(err, _)| err)
            .unwrap();
        let outer_src = Ipv4Addr::new([192, 0, 2, 1]);
        let outer_dst = Ipv4Addr::new([192, 0, 2, 2]);
        let outer = esp
            .wrap_in(Ipv4PacketBuilder::new(outer_src, outer_dst, 64, IpProto::Esp.into()))
            .serialize_vec_outer(&mut NoOpSerializationContext)
            .map_err(|(err, _)| err)
            .unwrap();

        // Parse every layer in place from one buffer.
        let mut buf = Buf::new(outer.as_ref().to_vec(), ..);
        let outer = buf.parse::<Ipv4Packet<_>>().unwrap();
        assert_eq!(IpPacket::<_, Ipv4>::proto(&outer), Ipv4Proto::Proto(IpProto::Esp));
        assert_eq!(peek_spi(buf.as_ref()), Ok(SPI));
        let mut ciphertext = buf.parse_with_mut::<_, EspCiphertext<_>>(&NullEncryption).unwrap();
        ciphertext.decrypt_in_place(&NullEncryption).unwrap();
        let plaintext = buf.parse::<EspPlaintext<_, Ipv4>>().unwrap();
        assert_eq!(plaintext.next_header(), next_header.into());

        let (mut tcp_bytes, src, dst, proto, _ttl) = parse_ip_packet::<I>(buf.as_ref()).unwrap();
        assert_eq!(proto, IpProto::Tcp.into());
        let segment =
            tcp_bytes.parse_with::<_, TcpSegment<_>>(TcpParseArgs::new(src, dst)).unwrap();
        assert_eq!(segment.body(), PAYLOAD);
    }

    #[test_case(&[0, 0, 0, 1, 0, 0, 0]; "too few bytes for header")]
    #[test_case(&[0, 0, 0, 0, 0, 0, 0, 1]; "zero SPI")]
    fn test_peek_spi_error(bytes: &[u8]) {
        assert_eq!(peek_spi(bytes), Err(ParseError::Format));
    }

    // Supplies only ESP layout parameters for parse-error tests that fail
    // before `encrypt_in_place` or `decrypt_in_place` can be called.
    struct LayoutTransform {
        ciphertext_alignment: CiphertextAlignment,
        iv_len: IvLen,
        icv_len: usize,
    }

    impl EspTransform for LayoutTransform {
        fn ciphertext_alignment(&self) -> CiphertextAlignment {
            self.ciphertext_alignment
        }

        fn iv_len(&self) -> IvLen {
            self.iv_len
        }

        fn icv_len(&self) -> usize {
            self.icv_len
        }

        fn encrypt_in_place(
            &self,
            _header: &[u8],
            _iv: &mut [u8],
            _ciphertext: &mut [u8],
            _icv: &mut [u8],
        ) {
            unreachable!("parse-only test should not call encrypt_in_place");
        }

        fn decrypt_in_place(
            &self,
            _header: &[u8],
            _iv: &[u8],
            _ciphertext: &mut [u8],
            _icv: &[u8],
        ) -> Result<(), IcvMismatch> {
            unreachable!("parse-only test should not call decrypt_in_place");
        }
    }

    const VALID_HEADER: [u8; HEADER_LEN] = [0, 0, 0, 1, 0, 0, 0, 1];

    #[test_case(&[0, 0, 0, 1, 0, 0, 0]; "too few bytes for header")]
    #[test_case(&[0, 0, 0, 0, 0, 0, 0, 1]; "zero SPI")]
    fn test_parse_ciphertext_header_error(bytes: &[u8]) {
        assert_eq!(
            EspCiphertext::parse(&mut &bytes[..], &NullEncryption).err(),
            Some(ParseError::Format)
        );
    }

    #[test_case(&[0xA1, 0, 1], IvLen::EightBytes, 0; "too few bytes for IV")]
    #[test_case(&[0xA1, 0, 1], IvLen::Zero, 4; "too few bytes for ICV")]
    #[test_case(
        &[1, 2, 3, 4, 5, 6, 7, 8, 0xA1, 0, 1], IvLen::EightBytes, 4;
        "too few bytes for ICV after IV"
    )]
    fn test_parse_ciphertext_length_error(body: &[u8], iv_len: IvLen, icv_len: usize) {
        let mut bytes = VALID_HEADER.to_vec();
        bytes.extend_from_slice(body);
        let transform = LayoutTransform {
            ciphertext_alignment: CiphertextAlignment::FourBytes,
            iv_len,
            icv_len,
        };
        assert_eq!(
            EspCiphertext::parse(&mut bytes.as_slice(), &transform).err(),
            Some(ParseError::Format)
        );
    }

    #[test_case(&[0xA1, 0, 1], CiphertextAlignment::FourBytes, IvLen::Zero, 0; "not aligned")]
    // The payload with the IV is 16-byte aligned, but the ciphertext isn't.
    #[test_case(
        &[1, 2, 3, 4, 5, 6, 7, 8, 0xA1, 0, 0, 0, 0, 0, 0, 1],
        CiphertextAlignment::SixteenBytes, IvLen::EightBytes, 0;
        "not aligned after IV"
    )]
    // The payload with the ICV is aligned, but the ciphertext isn't.
    #[test_case(
        &[0xA1, 0, 1, 0xFF], CiphertextAlignment::FourBytes, IvLen::Zero, 1;
        "aligned with ICV but not otherwise"
    )]
    fn test_parse_ciphertext_alignment_error(
        body: &[u8],
        ciphertext_alignment: CiphertextAlignment,
        iv_len: IvLen,
        icv_len: usize,
    ) {
        let mut bytes = VALID_HEADER.to_vec();
        bytes.extend_from_slice(body);
        let transform = LayoutTransform { ciphertext_alignment, iv_len, icv_len };
        assert_eq!(
            EspCiphertext::parse(&mut bytes.as_slice(), &transform).err(),
            Some(ParseError::Format)
        );
    }

    #[test_case(&[]; "too few bytes for trailer")]
    #[test_case(&[0xA1, 0xA2, 3, 1]; "pad length exceeds payload")]
    #[test_case(&[0xA1, 0xA2, 0xA3, 1, 3, 2, 3, 1]; "non-default padding")]
    fn test_parse_plaintext_error(mut bytes: &[u8]) {
        assert_eq!(bytes.parse::<EspPlaintext<_, Ipv6>>().err(), Some(ParseError::Format));
    }
}
