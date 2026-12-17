// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes256, Aes256Enc};
use anyhow::anyhow;
use async_trait::async_trait;
use chacha20::cipher::{KeyIvInit, StreamCipher as _, StreamCipherSeek};
use chacha20::{self, ChaCha20};
use fidl_fuchsia_fxfs_common as fidl_fuchsia_fxfs;
use fidl_fuchsia_io_common as fidl_fuchsia_io;
use fprint::TypeFingerprint;
use futures::TryStreamExt as _;
use futures::stream::FuturesUnordered;
use hkdf::Hkdf;
use serde::de::{Error as SerdeError, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Sha512;
use std::collections::BTreeMap;
use storage_xts::{Tweak, XtsCtsProcessor};
use zerocopy::IntoBytes;
use zx_status as zx;

mod cipher;
pub mod ff1;

pub use cipher::fscrypt_ino_lblk32::{
    FscryptInoLblk32FileCipher, FscryptSoftwareInoLblk32FileCipher,
};
pub use cipher::fscrypt_ino_lblk64::{
    FscryptInoLblk64DirCipher, FscryptInoLblk64FileCipher, FscryptInoLblk64Hctr2DirCipher,
};
pub use cipher::fxfs::FxfsCipher;
pub use cipher::{
    Cipher, CipherHolder, CipherSet, FindKeyResult, KeyType, MutPtrByteSlice, PtrByteSlice,
    key_to_cipher,
};
pub use fidl_fuchsia_fxfs::{
    EmptyStruct, FscryptKeyIdentifier, FscryptKeyIdentifierAndNonce, ObjectType, WrappedKey,
};

pub use cipher::{FSCRYPT_PADDING, MAX_SYMLINK_LEN};
pub const FXFS_KEY_SIZE: usize = 256 / 8;
pub const FXFS_XTS_KEY_SIZE: usize = 512 / 8;
pub const FXFS_WRAPPED_KEY_SIZE: usize = FXFS_KEY_SIZE + 16;

const FXFS_XTS_HKDF_INFO: &[u8] = b"fxfs-aes-256-xts";

/// A validated 64-byte AES-256-XTS key (`data_key || tweak_key`), guaranteed to have distinct
/// 32-byte data and tweak halves per FIPS 140-3 IG C.I.
#[derive(Clone, PartialEq, Eq)]
pub struct XtsKey([u8; FXFS_XTS_KEY_SIZE]);

impl XtsKey {
    pub fn data_key(&self) -> &[u8; FXFS_KEY_SIZE] {
        self.0[..FXFS_KEY_SIZE].try_into().unwrap()
    }

    pub fn tweak_key(&self) -> &[u8; FXFS_KEY_SIZE] {
        self.0[FXFS_KEY_SIZE..].try_into().unwrap()
    }

    pub fn as_bytes(&self) -> &[u8; FXFS_XTS_KEY_SIZE] {
        &self.0
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn to_vec(&self) -> Vec<u8> {
        self.0.to_vec()
    }
}

impl AsRef<[u8]> for XtsKey {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl TryFrom<[u8; FXFS_XTS_KEY_SIZE]> for XtsKey {
    type Error = zx::Status;

    fn try_from(bytes: [u8; FXFS_XTS_KEY_SIZE]) -> Result<Self, Self::Error> {
        if bytes[..FXFS_KEY_SIZE] == bytes[FXFS_KEY_SIZE..] {
            return Err(zx::Status::INVALID_ARGS);
        }
        Ok(Self(bytes))
    }
}

impl TryFrom<&[u8]> for XtsKey {
    type Error = zx::Status;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let array: [u8; FXFS_XTS_KEY_SIZE] =
            bytes.try_into().map_err(|_| zx::Status::INVALID_ARGS)?;
        Self::try_from(array)
    }
}

impl TryFrom<&UnwrappedKey> for XtsKey {
    type Error = zx::Status;

    fn try_from(key: &UnwrappedKey) -> Result<Self, Self::Error> {
        Self::try_from(key.as_slice())
    }
}

impl From<XtsKey> for Vec<u8> {
    fn from(key: XtsKey) -> Self {
        key.to_vec()
    }
}

impl Drop for XtsKey {
    fn drop(&mut self) {
        self.0.fill(0);
        std::hint::black_box(&mut self.0);
    }
}

impl std::fmt::Debug for XtsKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("XtsKey(<redacted>)")
    }
}

/// Expands a 32-byte key seed into a 64-byte AES-256-XTS key (`data_key || tweak_key`) using
/// HKDF-SHA512 (RFC 5869, all-zero salt), verifying per FIPS 140-3 IG C.I that the two 256-bit
/// halves are distinct.
pub fn derive_xts_key(seed: &[u8; FXFS_KEY_SIZE]) -> Result<XtsKey, zx::Status> {
    let hkdf = Hkdf::<Sha512>::new(None, seed);
    let mut out = [0u8; FXFS_XTS_KEY_SIZE];
    hkdf.expand(FXFS_XTS_HKDF_INFO, &mut out).map_err(|_| zx::Status::INTERNAL)?;
    XtsKey::try_from(out).map_err(|_| zx::Status::INTERNAL)
}

/// Generates a new key seed together with the AES-256-XTS key that [`derive_xts_key`] expands it
/// to.  `fill_random` must fill the seed with cryptographically secure random bytes.  A seed whose
/// derived halves are equal (which is vanishingly unlikely) is discarded and another one is tried,
/// so creating a key never fails on that check.
pub fn generate_xts_key(
    mut fill_random: impl FnMut(&mut [u8; FXFS_KEY_SIZE]),
) -> ([u8; FXFS_KEY_SIZE], XtsKey) {
    let mut seed = [0u8; FXFS_KEY_SIZE];
    loop {
        fill_random(&mut seed);
        if let Ok(key) = derive_xts_key(&seed) {
            return (seed, key);
        }
    }
}

/// Essentially just a vector by another name to indicate that it holds unwrapped key material.
/// The length of an unwrapped key depends on the type of key that is wrapped.
#[derive(Debug)]
pub struct UnwrappedKey {
    key: Vec<u8>,
    /// Optional inline encryption key slot registered with the block device.
    slot: Option<u8>,
}
impl UnwrappedKey {
    pub fn new(key: Vec<u8>) -> Self {
        Self { key, slot: None }
    }

    pub fn new_with_slot(key: Vec<u8>, slot: Option<u8>) -> Self {
        Self { key, slot }
    }

    pub fn slot(&self) -> Option<u8> {
        self.slot
    }
}
impl std::ops::Deref for UnwrappedKey {
    type Target = Vec<u8>;
    fn deref(&self) -> &Self::Target {
        &self.key
    }
}
impl std::ops::DerefMut for UnwrappedKey {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.key
    }
}

/// A fixed length array of 48 bytes that holds an AES-256-GCM-SIV wrapped key.
#[repr(transparent)]
#[derive(Clone, Debug, PartialEq)]
pub struct WrappedKeyBytes(pub [u8; FXFS_WRAPPED_KEY_SIZE]);
impl Default for WrappedKeyBytes {
    fn default() -> Self {
        Self([0u8; FXFS_WRAPPED_KEY_SIZE])
    }
}
impl TryFrom<Vec<u8>> for WrappedKeyBytes {
    type Error = anyhow::Error;

    fn try_from(buf: Vec<u8>) -> Result<Self, Self::Error> {
        Ok(Self(buf.try_into().map_err(|_| anyhow!("wrapped key wrong length"))?))
    }
}
impl From<[u8; FXFS_WRAPPED_KEY_SIZE]> for WrappedKeyBytes {
    fn from(buf: [u8; FXFS_WRAPPED_KEY_SIZE]) -> Self {
        Self(buf)
    }
}
impl TypeFingerprint for WrappedKeyBytes {
    fn fingerprint() -> String {
        "WrappedKeyBytes".to_owned()
    }
}

impl std::ops::Deref for WrappedKeyBytes {
    type Target = [u8; FXFS_WRAPPED_KEY_SIZE];
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for WrappedKeyBytes {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

// Because default impls of Serialize/Deserialize for [T; N] are only defined for N in 0..=32, we
// have to define them ourselves.
impl Serialize for WrappedKeyBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_bytes(&self[..])
    }
}

impl<'de> Deserialize<'de> for WrappedKeyBytes {
    fn deserialize<D>(deserializer: D) -> Result<WrappedKeyBytes, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct WrappedKeyVisitor;

        impl<'d> Visitor<'d> for WrappedKeyVisitor {
            type Value = WrappedKeyBytes;

            fn expecting(&self, formatter: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                formatter.write_str("Expected wrapped keys to be 48 bytes")
            }

            fn visit_bytes<E>(self, bytes: &[u8]) -> Result<WrappedKeyBytes, E>
            where
                E: SerdeError,
            {
                self.visit_byte_buf(bytes.to_vec())
            }

            fn visit_byte_buf<E>(self, bytes: Vec<u8>) -> Result<WrappedKeyBytes, E>
            where
                E: SerdeError,
            {
                let orig_len = bytes.len();
                let bytes: [u8; FXFS_WRAPPED_KEY_SIZE] =
                    bytes.try_into().map_err(|_| SerdeError::invalid_length(orig_len, &self))?;
                Ok(WrappedKeyBytes::from(bytes))
            }
        }
        deserializer.deserialize_byte_buf(WrappedKeyVisitor)
    }
}

fn reject_legacy_key<'de, D: Deserializer<'de>>(_: D) -> Result<FxfsKey, D::Error> {
    Err(SerdeError::custom("LegacyFxfs keys are no longer supported"))
}

/// This specifies a single key to be used to encrypt/decrypt.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
pub enum EncryptionKey {
    /// Legacy Fxfs key that derives XTS tweaks using only the sector offset.
    LegacyFxfs(#[serde(deserialize_with = "reject_legacy_key")] FxfsKey),
    // NOTE: `key_identifier` can be thought of as the "name" of the key to use; it is not a
    // per-file or per-directory key. It is similar to Fxfs's wrapping key ID, although it
    // doesn't wrap anything. Files using the same `key_identifier` are encrypted using the
    // same underlying key, with just differences in the tweak used. Directories also use the
    // same underlying key, but some structures are further salted using the provided nonce.
    FscryptInoLblk32File {
        key_identifier: [u8; 16],
    },
    FscryptInoLblk32Dir {
        key_identifier: [u8; 16],
        nonce: [u8; 16],
    },
    /// Legacy Fxfs key that domain-separates XTS tweaks using `(attribute_id << 64) |
    /// sector_offset`, but reuses a single 32-byte key for both data and tweak encryption.
    FxfsSingleKey(FxfsKey),
    FscryptInoLblk64File {
        key_identifier: [u8; 16],
    },
    FscryptInoLblk64Dir {
        key_identifier: [u8; 16],
        nonce: [u8; 16],
    },
    /// Fxfs key that domain-separates XTS tweaks using `(attribute_id << 64) | sector_offset`
    /// and uses two independent 256-bit keys (data key || tweak key, derived by the Crypt
    /// service).
    Fxfs(FxfsKey),
    FscryptInoLblk64Hctr2Dir {
        key_identifier: [u8; 16],
        nonce: [u8; 16],
    },
    FscryptInoLblk64Hctr2File {
        key_identifier: [u8; 16],
    },
}

impl EncryptionKey {
    pub fn wrapping_key_id(&self) -> Option<WrappingKeyId> {
        match self {
            EncryptionKey::LegacyFxfs(_) => unreachable!(),
            EncryptionKey::FxfsSingleKey(key) | EncryptionKey::Fxfs(key) => {
                Some(key.wrapping_key_id)
            }
            EncryptionKey::FscryptInoLblk32File { key_identifier }
            | EncryptionKey::FscryptInoLblk32Dir { key_identifier, .. }
            | EncryptionKey::FscryptInoLblk64File { key_identifier }
            | EncryptionKey::FscryptInoLblk64Dir { key_identifier, .. }
            | EncryptionKey::FscryptInoLblk64Hctr2Dir { key_identifier, .. }
            | EncryptionKey::FscryptInoLblk64Hctr2File { key_identifier } => Some(*key_identifier),
        }
    }
}

impl<'a> arbitrary::Arbitrary<'a> for EncryptionKey {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(match u.int_in_range(0..=7)? {
            0 => EncryptionKey::FscryptInoLblk32File { key_identifier: u.arbitrary()? },
            1 => EncryptionKey::FscryptInoLblk32Dir {
                key_identifier: u.arbitrary()?,
                nonce: u.arbitrary()?,
            },
            2 => EncryptionKey::FxfsSingleKey(u.arbitrary()?),
            3 => EncryptionKey::FscryptInoLblk64File { key_identifier: u.arbitrary()? },
            4 => EncryptionKey::FscryptInoLblk64Dir {
                key_identifier: u.arbitrary()?,
                nonce: u.arbitrary()?,
            },
            5 => EncryptionKey::Fxfs(u.arbitrary()?),
            6 => EncryptionKey::FscryptInoLblk64Hctr2Dir {
                key_identifier: u.arbitrary()?,
                nonce: u.arbitrary()?,
            },
            7 => EncryptionKey::FscryptInoLblk64Hctr2File { key_identifier: u.arbitrary()? },
            _ => unreachable!(),
        })
    }
}

impl From<EncryptionKey> for WrappedKey {
    fn from(value: EncryptionKey) -> Self {
        match value {
            EncryptionKey::LegacyFxfs(_) => unreachable!(),
            EncryptionKey::FxfsSingleKey(key) => WrappedKey::FxfsSingleKey(key.into()),
            EncryptionKey::Fxfs(key) => WrappedKey::Fxfs(key.into()),
            EncryptionKey::FscryptInoLblk32File { key_identifier } => {
                WrappedKey::FscryptInoLblk32File(FscryptKeyIdentifier { key_identifier })
            }
            EncryptionKey::FscryptInoLblk32Dir { key_identifier, nonce } => {
                WrappedKey::FscryptInoLblk32Dir(FscryptKeyIdentifierAndNonce {
                    key_identifier,
                    nonce,
                })
            }
            EncryptionKey::FscryptInoLblk64File { key_identifier } => {
                WrappedKey::FscryptInoLblk64File(FscryptKeyIdentifier { key_identifier })
            }
            EncryptionKey::FscryptInoLblk64Dir { key_identifier, nonce } => {
                WrappedKey::FscryptInoLblk64Dir(FscryptKeyIdentifierAndNonce {
                    key_identifier,
                    nonce,
                })
            }
            EncryptionKey::FscryptInoLblk64Hctr2Dir { key_identifier, nonce } => {
                WrappedKey::FscryptInoLblk64Hctr2Dir(FscryptKeyIdentifierAndNonce {
                    key_identifier,
                    nonce,
                })
            }
            EncryptionKey::FscryptInoLblk64Hctr2File { key_identifier } => {
                WrappedKey::FscryptInoLblk64Hctr2File(FscryptKeyIdentifier { key_identifier })
            }
        }
    }
}

impl From<&EncryptionKey> for KeyType {
    fn from(value: &EncryptionKey) -> Self {
        match value {
            EncryptionKey::LegacyFxfs(_) => unreachable!(),
            EncryptionKey::FxfsSingleKey(_) => KeyType::FxfsSingleKey,
            EncryptionKey::Fxfs(_) => KeyType::Fxfs,
            EncryptionKey::FscryptInoLblk32File { .. } => KeyType::FscryptInoLblk32File,
            EncryptionKey::FscryptInoLblk32Dir { .. } => KeyType::FscryptInoLblk32Dir,
            EncryptionKey::FscryptInoLblk64File { .. } => KeyType::FscryptInoLblk64File,
            EncryptionKey::FscryptInoLblk64Dir { .. } => KeyType::FscryptInoLblk64Dir,
            EncryptionKey::FscryptInoLblk64Hctr2Dir { .. } => KeyType::FscryptInoLblk64Hctr2Dir,
            EncryptionKey::FscryptInoLblk64Hctr2File { .. } => KeyType::FscryptInoLblk64Hctr2File,
        }
    }
}

impl TryFrom<WrappedKey> for EncryptionKey {
    type Error = zx::Status;

    fn try_from(value: WrappedKey) -> Result<Self, Self::Error> {
        Ok(match value {
            WrappedKey::FxfsSingleKey(fidl_fuchsia_fxfs::FxfsKey {
                wrapping_key_id,
                wrapped_key,
            }) => EncryptionKey::FxfsSingleKey(FxfsKey {
                wrapping_key_id,
                key: WrappedKeyBytes(wrapped_key),
            }),
            WrappedKey::Fxfs(fidl_fuchsia_fxfs::FxfsKey { wrapping_key_id, wrapped_key }) => {
                EncryptionKey::Fxfs(FxfsKey { wrapping_key_id, key: WrappedKeyBytes(wrapped_key) })
            }
            WrappedKey::FscryptInoLblk32File(FscryptKeyIdentifier { key_identifier }) => {
                EncryptionKey::FscryptInoLblk32File { key_identifier }
            }
            WrappedKey::FscryptInoLblk32Dir(FscryptKeyIdentifierAndNonce {
                key_identifier,
                nonce,
            }) => EncryptionKey::FscryptInoLblk32Dir { key_identifier, nonce },
            WrappedKey::FscryptInoLblk64File(FscryptKeyIdentifier { key_identifier }) => {
                EncryptionKey::FscryptInoLblk64File { key_identifier }
            }
            WrappedKey::FscryptInoLblk64Dir(FscryptKeyIdentifierAndNonce {
                key_identifier,
                nonce,
            }) => EncryptionKey::FscryptInoLblk64Dir { key_identifier, nonce },
            WrappedKey::FscryptInoLblk64Hctr2Dir(FscryptKeyIdentifierAndNonce {
                key_identifier,
                nonce,
            }) => EncryptionKey::FscryptInoLblk64Hctr2Dir { key_identifier, nonce },
            WrappedKey::FscryptInoLblk64Hctr2File(FscryptKeyIdentifier { key_identifier }) => {
                EncryptionKey::FscryptInoLblk64Hctr2File { key_identifier }
            }
            _ => return Err(zx::Status::NOT_SUPPORTED),
        })
    }
}

/// An Fxfs encryption key wrapped in AES-256-GCM-SIV and the associated wrapping key ID.
/// This can be provided to Crypt::unwrap_key to obtain the unwrapped key.
#[derive(Clone, Default, Debug, Serialize, Deserialize, TypeFingerprint, PartialEq)]
pub struct FxfsKey {
    /// The identifier of the wrapping key.  The identifier has meaning to whatever is doing the
    /// unwrapping.
    pub wrapping_key_id: WrappingKeyId,
    /// AES-256-XTS requires a 512-bit key made of two independent 256-bit keys (one for data and
    /// one for the tweak). Both keys are derived by the Crypt service from this 32-byte key seed
    /// via HKDF-SHA512. Since the seed is wrapped with AES-256-GCM-SIV, 16 bytes of tag are added
    /// (48 bytes total wrapped).
    pub key: WrappedKeyBytes,
}

pub type WrappingKeyId = [u8; 16];

impl From<FxfsKey> for fidl_fuchsia_fxfs::FxfsKey {
    fn from(value: FxfsKey) -> Self {
        fidl_fuchsia_fxfs::FxfsKey {
            wrapping_key_id: value.wrapping_key_id,
            wrapped_key: value.key.0,
        }
    }
}

impl<'a> arbitrary::Arbitrary<'a> for FxfsKey {
    fn arbitrary(_u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        // There doesn't seem to be much point to randomly generate crypto keys.
        return Ok(FxfsKey::default());
    }
}

/// A thin wrapper around a ChaCha20 stream cipher.  This will use a zero nonce. **NOTE**: Great
/// care must be taken not to encrypt different plaintext with the same key and offset (even across
/// multiple boots), so consider if this suits your purpose before using it.
pub struct StreamCipher(ChaCha20);

impl StreamCipher {
    pub fn try_new(key: &UnwrappedKey, offset: u64) -> Result<Self, zx::Status> {
        let key = chacha20::Key::try_from(&key[..]).map_err(|_| zx::Status::INVALID_ARGS)?;
        let mut cipher = Self(ChaCha20::new(&key, /* nonce: */ &[0; 12].into()));
        cipher.0.seek(offset);
        Ok(cipher)
    }

    pub fn new(key: &UnwrappedKey, offset: u64) -> Self {
        Self::try_new(key, offset).expect("Invalid StreamCipher key length")
    }

    pub fn encrypt(&mut self, buffer: &mut [u8]) {
        fxfs_trace::duration!("StreamCipher::encrypt", "len" => buffer.len());
        self.0.apply_keystream(buffer);
    }

    pub fn decrypt(&mut self, buffer: &mut [u8]) {
        fxfs_trace::duration!("StreamCipher::decrypt", "len" => buffer.len());
        self.0.apply_keystream(buffer);
    }

    pub fn offset(&self) -> u64 {
        self.0.current_pos()
    }

    pub fn key_is_new(&self) -> bool {
        0 == self.0.current_pos()
    }
}

/// Cipher used for encrypting and decrypting journal mutations with AES-256-XTS and CTS.
pub struct JournalXtsCipher {
    data_key: Aes256,
    tweak_key: Aes256Enc,
    // Used to prevent reallocations when we need to move into an aligned pointer.
    aligned_buf: Vec<u128>,
    tweak: u64,
    key_start_tweak: u64,
}

impl JournalXtsCipher {
    /// Creates a two-key AES-256-XTS journal cipher from a 64-byte key (`data_key || tweak_key`).
    /// Rejects keys with the wrong length or identical halves per FIPS 140-3 IG C.I.
    pub fn try_new(key: &UnwrappedKey, tweak: u64) -> Result<Self, zx::Status> {
        let xts_key = XtsKey::try_from(key)?;
        Ok(Self {
            data_key: Aes256::new(xts_key.data_key().into()),
            tweak_key: Aes256Enc::new(xts_key.tweak_key().into()),
            aligned_buf: Vec::new(),
            tweak,
            key_start_tweak: tweak,
        })
    }

    /// Creates a two-key AES-256-XTS journal cipher from a 64-byte key (`data_key || tweak_key`).
    ///
    /// # Panics
    /// Panics if the key length is not 64 bytes or if the two 32-byte halves are equal.
    pub fn new(key: &UnwrappedKey, tweak: u64) -> Self {
        Self::try_new(key, tweak).expect("Invalid two-key AES-256-XTS journal key")
    }

    /// Creates a legacy single-key AES-256-XTS journal cipher from a 32-byte key.
    /// Only for replaying pre-v69 journal mutations.
    pub fn try_new_single_key(key: &UnwrappedKey, tweak: u64) -> Result<Self, zx::Status> {
        if key.len() != FXFS_KEY_SIZE {
            return Err(zx::Status::INVALID_ARGS);
        }
        let tweak_key = Aes256Enc::new(key.as_slice().try_into().unwrap());
        let data_key = Aes256::from(&tweak_key);
        Ok(Self { data_key, tweak_key, aligned_buf: Vec::new(), tweak, key_start_tweak: tweak })
    }

    /// Creates a legacy single-key AES-256-XTS journal cipher from a 32-byte key.
    /// Only for replaying pre-v69 journal mutations.
    ///
    /// # Panics
    /// Panics if the key length is not 32 bytes.
    pub fn new_single_key(key: &UnwrappedKey, tweak: u64) -> Self {
        Self::try_new_single_key(key, tweak).expect("Invalid single-key AES-256-XTS journal key")
    }

    /// Encrypts `buffer` using AES-256-XTS with ciphertext stealing into a newly allocated vector.
    /// If `buffer.len() < 16`, it will be zero-padded to 16 bytes first.
    pub fn encrypt(&mut self, buffer: &[u8]) -> Vec<u8> {
        let out_len = std::cmp::max(buffer.len(), 16);
        let mut out_buf = vec![0u8; out_len];
        let mut tweak = Tweak::new(self.tweak as u128);
        self.tweak_key.encrypt_block(tweak.as_mut_bytes().try_into().unwrap());
        if buffer.as_ptr().cast::<u128>().is_aligned()
            && buffer.len() >= 16
            && out_buf.as_ptr().cast::<u128>().is_aligned()
        {
            let slice = PtrByteSlice::from(buffer);
            let out_slice = MutPtrByteSlice::from(&mut out_buf[..]);
            self.data_key.encrypt_with_backend(XtsCtsProcessor::new(tweak, slice, out_slice));
        } else {
            self.aligned_buf.resize(out_len.div_ceil(16), 0u128);
            let aligned_bytes = &mut self.aligned_buf.as_mut_bytes()[..out_len];
            if buffer.len() < 16 {
                aligned_bytes.fill(0);
            }
            aligned_bytes[..buffer.len()].copy_from_slice(buffer);
            let slice = MutPtrByteSlice::from(&mut *aligned_bytes);
            self.data_key.encrypt_with_backend(XtsCtsProcessor::new_in_place(tweak, slice));
            out_buf.copy_from_slice(&aligned_bytes[..out_len]);
        }
        self.tweak += 1;
        out_buf
    }

    /// Decrypts `buffer` in place using AES-256-XTS with ciphertext stealing.
    /// `buffer.len()` must be >= 16.
    pub fn decrypt(&mut self, buffer: &mut [u8]) {
        assert!(buffer.len() >= 16);
        let len = buffer.len();
        let mut tweak = Tweak::new(self.tweak as u128);
        self.tweak_key.encrypt_block(tweak.as_mut_bytes().try_into().unwrap());

        if buffer.as_ptr().cast::<u128>().is_aligned() {
            let slice = MutPtrByteSlice::from(buffer);
            self.data_key.decrypt_with_backend(XtsCtsProcessor::new_in_place(tweak, slice));
        } else {
            self.aligned_buf.resize(buffer.len().div_ceil(16), 0u128);
            let aligned_bytes = &mut self.aligned_buf.as_mut_bytes()[..len];
            aligned_bytes.copy_from_slice(buffer);
            let slice = MutPtrByteSlice::from(aligned_bytes);
            self.data_key.decrypt_with_backend(XtsCtsProcessor::new_in_place(tweak, slice));
            buffer.copy_from_slice(&self.aligned_buf.as_bytes()[..len]);
        }
        self.tweak += 1;
    }

    pub fn current_tweak(&self) -> u64 {
        self.tweak
    }

    pub fn key_is_new(&self) -> bool {
        self.tweak - self.key_start_tweak == 0
    }
}

pub enum JournalCipher {
    Aes256Xts(Box<JournalXtsCipher>),
}

impl JournalCipher {
    /// Creates a two-key AES-256-XTS journal cipher from a 64-byte key (`data_key || tweak_key`).
    /// Rejects keys with the wrong length or identical halves.
    pub fn try_new_aes256_xts(key: &UnwrappedKey, current_tweak: u64) -> Result<Self, zx::Status> {
        Ok(JournalCipher::Aes256Xts(Box::new(JournalXtsCipher::try_new(key, current_tweak)?)))
    }

    /// Creates a two-key AES-256-XTS journal cipher from a 64-byte key (`data_key || tweak_key`).
    ///
    /// # Panics
    /// Panics if the key length is not 64 bytes or if the two 32-byte halves are equal.
    pub fn new_aes256_xts(key: &UnwrappedKey, current_tweak: u64) -> Self {
        JournalCipher::Aes256Xts(Box::new(JournalXtsCipher::new(key, current_tweak)))
    }

    pub fn encrypt(&mut self, buffer: &[u8]) -> Vec<u8> {
        match self {
            JournalCipher::Aes256Xts(c) => c.encrypt(buffer),
        }
    }

    pub fn decrypt(&mut self, buffer: &mut [u8]) {
        match self {
            JournalCipher::Aes256Xts(c) => c.decrypt(buffer),
        }
    }

    pub fn sequence_number(&self) -> u64 {
        match self {
            JournalCipher::Aes256Xts(c) => c.current_tweak(),
        }
    }

    /// If a key has not been used for encrypting for decrypting yet.
    pub fn key_is_new(&self) -> bool {
        match self {
            JournalCipher::Aes256Xts(c) => c.key_is_new(),
        }
    }
}

/// Different keys are used for metadata and data in order to make certain operations requiring a
/// metadata key rotation (e.g. secure erase) more efficient.
pub enum KeyPurpose {
    /// The key will be used to wrap user data.
    Data,
    /// The key will be used to wrap internal metadata.
    Metadata,
}

impl TryFrom<fidl_fuchsia_fxfs::KeyPurpose> for KeyPurpose {
    type Error = zx::Status;

    fn try_from(purpose: fidl_fuchsia_fxfs::KeyPurpose) -> Result<Self, Self::Error> {
        match purpose {
            fidl_fuchsia_fxfs::KeyPurpose::Data => Ok(KeyPurpose::Data),
            fidl_fuchsia_fxfs::KeyPurpose::Metadata => Ok(KeyPurpose::Metadata),
            _ => Err(zx::Status::INVALID_ARGS),
        }
    }
}

impl From<KeyPurpose> for fidl_fuchsia_fxfs::KeyPurpose {
    fn from(purpose: KeyPurpose) -> Self {
        match purpose {
            KeyPurpose::Data => fidl_fuchsia_fxfs::KeyPurpose::Data,
            KeyPurpose::Metadata => fidl_fuchsia_fxfs::KeyPurpose::Metadata,
        }
    }
}

/// The `Crypt` trait below provides a mechanism to unwrap a key or set of keys.
/// The wrapping keys can be one of these types.
pub enum WrappingKey {
    /// This is used for keys of the type WrappedKey::Fxfs.
    Aes256GcmSiv([u8; 32]),
    /// This is used for legacy fscrypt keys that use a 64-byte main key.
    Fscrypt([u8; 64]),
}
impl From<[u8; 32]> for WrappingKey {
    fn from(value: [u8; 32]) -> Self {
        WrappingKey::Aes256GcmSiv(value)
    }
}
impl From<[u8; 64]> for WrappingKey {
    fn from(value: [u8; 64]) -> Self {
        WrappingKey::Fscrypt(value)
    }
}

/// The keys it unwraps can be wrapped with either Aes256GcmSiv (ideally) or using via
/// legacy fscrypt master key + HKDF.

/// An interface trait with the ability to wrap and unwrap encryption keys.
///
/// Note that existence of this trait does not imply that an object will **securely**
/// wrap and unwrap keys; rather just that it presents an interface for wrapping operations.
#[async_trait]
pub trait Crypt: Send + Sync {
    /// `owner` is intended to be used such that when the key is wrapped, it appears to be different
    /// to that of the same key wrapped by a different owner.  In this way, keys can be shared
    /// amongst different filesystem objects (e.g. for clones), but it is not possible to tell just
    /// by looking at the wrapped keys.
    async fn create_key(
        &self,
        owner: u64,
        purpose: KeyPurpose,
    ) -> Result<(FxfsKey, UnwrappedKey), zx::Status>;

    /// `owner` is intended to be used such that when the key is wrapped, it appears to be different
    /// to that of the same key wrapped by a different owner.  In this way, keys can be shared
    /// amongst different filesystem objects (e.g. for clones), but it is not possible to tell just
    /// by looking at the wrapped keys. `flags` specifies the fscrypt policy flags for the object.
    async fn create_key_with_id(
        &self,
        owner: u64,
        wrapping_key_id: WrappingKeyId,
        object_type: ObjectType,
        flags: fidl_fuchsia_io::FscryptPolicyFlags,
        filenames_mode: fidl_fuchsia_io::FscryptFilenamesMode,
    ) -> Result<(EncryptionKey, UnwrappedKey), zx::Status>;

    /// Unwraps a single key, returning a raw unwrapped key.
    /// This method is generally only used with StreamCipher and FF1.
    /// Returns `zx::Status::UNAVAILABLE` if the key is known but cannot be unwrapped (e.g. it is
    /// locked).
    /// Returns `zx::Status::NOT_FOUND` if the wrapping key is not known.
    async fn unwrap_key(
        &self,
        wrapped_key: &WrappedKey,
        owner: u64,
    ) -> Result<UnwrappedKey, zx::Status>;

    /// Unwraps object keys and stores the result as a CipherSet mapping key_id to:
    ///   - Some(cipher) if unwrapping key was found or
    ///   - None if unwrapping key was missing.
    /// The cipher can be used directly to encrypt/decrypt data.
    async fn unwrap_keys(
        &self,
        keys: &[(u64, EncryptionKey)],
        owner: u64,
    ) -> Result<CipherSet, zx::Status> {
        let futures: FuturesUnordered<_> = keys
            .iter()
            .map(|(key_id, key)| {
                let key_id = *key_id;
                let wrapped_key = WrappedKey::from(key.clone());
                let owner = owner;
                async move {
                    match self.unwrap_key(&wrapped_key, owner).await {
                        Ok(unwrapped_key) => cipher::key_to_cipher(key, &unwrapped_key)
                            .map(|c| (key_id, cipher::CipherHolder::Cipher(c))),
                        Err(zx::Status::UNAVAILABLE) => {
                            Ok((key_id, cipher::CipherHolder::Unavailable))
                        }
                        Err(e) => Err(e),
                    }
                }
            })
            .collect();
        let result = futures.try_collect::<BTreeMap<u64, _>>().await?;
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FXFS_KEY_SIZE, FXFS_XTS_KEY_SIZE, JournalCipher, JournalXtsCipher, StreamCipher,
        UnwrappedKey, XtsKey, derive_xts_key, generate_xts_key,
    };
    use zerocopy::IntoBytes;
    use zx_status as zx;

    fn test_xts_key(seed: u8) -> UnwrappedKey {
        UnwrappedKey::new(derive_xts_key(&[seed; 32]).expect("derive_xts_key").to_vec())
    }

    #[test]
    fn test_xts_key_validation_and_debug() {
        assert_eq!(XtsKey::try_from([0x42u8; FXFS_XTS_KEY_SIZE]), Err(zx::Status::INVALID_ARGS));
        assert_eq!(
            XtsKey::try_from([0x42u8; FXFS_KEY_SIZE].as_slice()),
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            XtsKey::try_from(&UnwrappedKey::new(vec![0x42; FXFS_XTS_KEY_SIZE])),
            Err(zx::Status::INVALID_ARGS)
        );
        let mut raw = [0xABu8; FXFS_XTS_KEY_SIZE];
        raw[FXFS_KEY_SIZE..].fill(0xCD);
        let key = XtsKey::try_from(raw).expect("distinct halves should succeed");
        assert_eq!(key.data_key(), &[0xABu8; FXFS_KEY_SIZE]);
        assert_eq!(key.tweak_key(), &[0xCDu8; FXFS_KEY_SIZE]);
        let dbg = format!("{key:?}");
        assert!(!dbg.contains("171") && !dbg.contains("ab") && !dbg.contains("AB"), "{dbg}");
        assert!(!dbg.contains("205") && !dbg.contains("cd") && !dbg.contains("CD"), "{dbg}");
    }

    #[test]
    fn test_stream_cipher_try_new_rejects_wrong_length() {
        assert_eq!(
            StreamCipher::try_new(&UnwrappedKey::new(vec![0x42; FXFS_XTS_KEY_SIZE]), 0).err(),
            Some(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            StreamCipher::try_new(&UnwrappedKey::new(vec![0x42; 16]), 0).err(),
            Some(zx::Status::INVALID_ARGS)
        );
        assert!(StreamCipher::try_new(&UnwrappedKey::new(vec![0x42; FXFS_KEY_SIZE]), 0).is_ok());
    }

    #[test]
    fn test_derive_xts_key() {
        let derived = derive_xts_key(&[0x42; 32]).expect("derive_xts_key");
        // Known-answer test vector for RFC 5869 HKDF-SHA512(salt=None, ikm=[0x42; 32],
        // info=b"fxfs-aes-256-xts", L=64).
        assert_eq!(
            hex::encode(&derived),
            "95157de7e81159e7b4fb90fdcd62c53513b051b892bc15b53d5ec8cafbb81000\
             8140c28df56c6a040f80a7c1655d903ce3ae9352eb15e8dd88ce6edcaf188ded"
        );
        assert_ne!(derived.data_key(), derived.tweak_key());
        assert_eq!(derived, derive_xts_key(&[0x42; 32]).expect("deterministic"));
        assert_ne!(derived, derive_xts_key(&[0x43; 32]).expect("different seed"));
    }

    #[test]
    fn test_generate_xts_key() {
        let mut calls = 0;
        let (seed, key) = generate_xts_key(|seed| {
            calls += 1;
            seed.fill(0x42);
        });
        assert_eq!(calls, 1);
        assert_eq!(seed, [0x42; 32]);
        // The returned key must be the one that unwrapping the returned seed later derives.
        assert_eq!(key, derive_xts_key(&seed).expect("derive_xts_key"));
    }

    #[test]
    fn test_journal_xts_cipher_rejects_invalid_keys() {
        assert_eq!(
            JournalXtsCipher::try_new(&UnwrappedKey::new(vec![0x42; 32]), 0).err(),
            Some(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            JournalXtsCipher::try_new(&UnwrappedKey::new(vec![0x42; 64]), 0).err(),
            Some(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            JournalXtsCipher::try_new_single_key(&UnwrappedKey::new(vec![0x42; 64]), 0).err(),
            Some(zx::Status::INVALID_ARGS)
        );
    }

    #[test]
    #[should_panic(expected = "Invalid two-key AES-256-XTS journal key")]
    fn test_journal_xts_cipher_rejects_duplicate_keys() {
        let key = UnwrappedKey::new(vec![0x42; 64]);
        let _ = JournalXtsCipher::new(&key, 0);
    }

    #[test]
    fn test_journal_xts_cipher_roundtrip() {
        let key = test_xts_key(0x42);
        let mut enc = JournalXtsCipher::new(&key, 0);
        let mut dec = JournalXtsCipher::new(&key, 0);

        // Test < 16 bytes (padded to 16)
        let buf_short = vec![1, 2, 3, 4, 5];
        let mut enc_short = enc.encrypt(&buf_short);
        assert_eq!(enc_short.len(), 16);
        dec.decrypt(&mut enc_short);
        assert_eq!(&enc_short[..5], &[1, 2, 3, 4, 5]);
        assert_eq!(&enc_short[5..], &[0; 11]);
        assert_eq!(enc.current_tweak(), 1);
        assert_eq!(dec.current_tweak(), 1);

        // Test exact 16 bytes
        let buf_16 = vec![7u8; 16];
        let mut enc_16 = enc.encrypt(&buf_16);
        assert_eq!(enc_16.len(), 16);
        dec.decrypt(&mut enc_16);
        assert_eq!(enc_16, vec![7u8; 16]);
        assert_eq!(enc.current_tweak(), 2);
        assert_eq!(dec.current_tweak(), 2);

        // Test 25 bytes (CTS)
        let buf_25: Vec<u8> = (0..25).collect();
        let mut enc_25 = enc.encrypt(&buf_25);
        assert_eq!(enc_25.len(), 25);
        dec.decrypt(&mut enc_25);
        assert_eq!(enc_25, (0..25).collect::<Vec<u8>>());
        assert_eq!(enc.current_tweak(), 3);
        assert_eq!(dec.current_tweak(), 3);
    }

    #[test]
    fn test_journal_xts_cipher_single_key_roundtrip() {
        let key = UnwrappedKey::new(vec![0x42; 32]);
        let mut enc = JournalXtsCipher::new_single_key(&key, 0);
        let mut dec = JournalXtsCipher::new_single_key(&key, 0);

        let buf: Vec<u8> = (0..25).collect();
        let mut encrypted = enc.encrypt(&buf);
        dec.decrypt(&mut encrypted);
        assert_eq!(encrypted, buf);
    }

    #[test]
    fn test_journal_cipher_enum() {
        let key = test_xts_key(0x33);
        let mut enc = JournalCipher::new_aes256_xts(&key, 0);
        let mut dec = JournalCipher::new_aes256_xts(&key, 0);

        let buf = vec![9u8; 20];
        let mut enc_buf = enc.encrypt(&buf);
        assert_eq!(enc_buf.len(), 20);
        dec.decrypt(&mut enc_buf);
        assert_eq!(enc_buf, vec![9u8; 20]);
        assert_eq!(enc.sequence_number(), 1);
    }

    #[test]
    fn test_stream_cipher_offset() {
        let key = UnwrappedKey::new(vec![
            1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
            25, 26, 27, 28, 29, 30, 31, 32,
        ]);
        let mut cipher1 = StreamCipher::new(&key, 0);
        let mut p1 = [1, 2, 3, 4];
        let mut c1 = p1.clone();
        cipher1.encrypt(&mut c1);

        let mut cipher2 = StreamCipher::new(&key, 1);
        let p2 = [5, 6, 7, 8];
        let mut c2 = p2.clone();
        cipher2.encrypt(&mut c2);

        let xor_fn = |buf1: &mut [u8], buf2| {
            for (b1, b2) in buf1.iter_mut().zip(buf2) {
                *b1 ^= b2;
            }
        };

        // Check that c1 ^ c2 != p1 ^ p2 (which would be the case if the same offset was used for
        // both ciphers).
        xor_fn(&mut c1, &c2);
        xor_fn(&mut p1, &p2);
        assert_ne!(c1, p1);
    }

    #[test]
    fn test_journal_xts_cipher_aligned_and_unaligned_allocations() {
        let key = test_xts_key(0x5a);
        let test_lengths = [1, 5, 16, 25];
        // Enough initialized storage for every test length plus the unaligned offset.
        let backing_size: usize = test_lengths.iter().max().unwrap() + 1;
        // Packed into u128 to ensure alignment.
        let mut backing_vector = vec![0u128; backing_size.div_ceil(16)];

        for &len in &test_lengths {
            let plaintext = vec![42u8; len];
            let mut expected_plaintext = plaintext.clone();
            if expected_plaintext.len() < 16 {
                expected_plaintext.resize(16, 0);
            }

            // Aligned case.
            {
                let buf = &mut backing_vector.as_mut_bytes()[..len];
                assert!(buf.as_ptr().cast::<u128>().is_aligned());
                buf.copy_from_slice(plaintext.as_slice());
                let mut encrypted = {
                    let mut enc = JournalXtsCipher::new(&key, 13);
                    enc.encrypt(buf)
                };
                {
                    let mut dec = JournalXtsCipher::new(&key, 13);
                    dec.decrypt(&mut encrypted);
                }
                assert_eq!(encrypted, expected_plaintext);
            }

            // Unaligned case.
            {
                let buf = &mut backing_vector.as_mut_bytes()[1..1 + len];
                assert!(!buf.as_ptr().cast::<u128>().is_aligned());
                buf.copy_from_slice(plaintext.as_slice());
                let mut encrypted = {
                    let mut enc = JournalXtsCipher::new(&key, 13);
                    enc.encrypt(buf)
                };
                {
                    let mut dec = JournalXtsCipher::new(&key, 13);
                    dec.decrypt(&mut encrypted);
                }
                assert_eq!(encrypted, expected_plaintext);
            }
        }
    }
}
