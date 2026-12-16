// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
pub mod direntry;
pub mod hctr2;
pub mod hkdf;
pub mod proxy_filename;

use aes::cipher::inout::InOutBuf;
use aes::cipher::{
    Block, BlockCipherDecrypt, BlockModeDecrypt, BlockModeEncrypt, KeyInit, KeyIvInit,
};
use anyhow::{Error, anyhow, ensure};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

pub const POLICY_FLAGS_PAD_16: u8 = 0x02;
pub const POLICY_FLAGS_INO_LBLK_32: u8 = 0x10;
const SUPPORTED_POLICY_FLAGS: u8 = POLICY_FLAGS_PAD_16 | POLICY_FLAGS_INO_LBLK_32;

pub const ENCRYPTION_MODE_AES_256_XTS: u8 = 1;
pub const ENCRYPTION_MODE_AES_256_CTS: u8 = 4;
pub const ENCRYPTION_MODE_AES_256_HCTR2: u8 = 10;

/// Supported fscrypt filename encryption modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilenamesMode {
    Aes256Cts,
    Aes256Hctr2,
}

impl FilenamesMode {
    /// Returns the Linux fscrypt mode constant for this filenames encryption mode.
    pub const fn mode_byte(self) -> u8 {
        match self {
            Self::Aes256Cts => ENCRYPTION_MODE_AES_256_CTS,
            Self::Aes256Hctr2 => ENCRYPTION_MODE_AES_256_HCTR2,
        }
    }
}

// TODO(https://fxbug.dev/375700939): Support different padding sizes based on
// SET_ENCRYPTION_POLICY flags.
pub const FSCRYPT_PADDING: usize = 16;
pub const MAX_FILENAME_LEN: usize = 255;
pub const MAX_SYMLINK_LEN: usize = 4093;

/// An encryption context is written as an xattr to the directory root of each FBE hierarchy.
/// For f2fs, this is stored with index 9 and name "c".
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct Context {
    pub version: u8,                   // = 2
    pub contents_encryption_mode: u8,  // = ENCRYPTION_MODE_AES_256_XTS
    pub filenames_encryption_mode: u8, // = ENCRYPTION_MODE_AES_256_CTS
    pub flags: u8,                     // = POLICY_FLAGS_*
    pub log2_data_unit_size: u8,       // = 0
    _reserved: [u8; 3],
    pub main_key_identifier: [u8; 16],
    pub nonce: [u8; 16],
}

impl Context {
    pub fn try_from_bytes(raw_context: &[u8]) -> Result<Option<Self>, Error> {
        let this = Context::read_from_bytes(raw_context)
            .map_err(|_| anyhow!("Bad sized crypto context"))?;
        ensure!(this.version == 2, "Bad version number in crypto context");
        ensure!(
            this.contents_encryption_mode == ENCRYPTION_MODE_AES_256_XTS,
            "Unsupported contents_encryption_mode",
        );
        ensure!(
            this.filenames_encryption_mode == ENCRYPTION_MODE_AES_256_CTS,
            "Unsupported filenames_encryption_mode"
        );
        // We assume 16 byte zero padding.
        // We also only support standard key derivation and INO_LBLK_32, no INO_LBLK_64 or DIRECT.
        ensure!(this.flags & !SUPPORTED_POLICY_FLAGS == 0, "Unsupported flags in crypto context");
        // This controls the data unit size used for encryption blocks. We only support the default.
        ensure!(this.log2_data_unit_size == 0, "Unsupported custom DUN size");
        Ok(Some(this))
    }
}

/// Returns the identifier for a given main key.
pub fn main_key_to_identifier(main_key: &[u8; 64]) -> [u8; 16] {
    hkdf::fscrypt_hkdf::<16>(main_key, &[], 1)
}

pub struct DirectoryKeys {
    cts_key: [u8; 32],
    ino_hash_key: [u8; 16],
    dir_hash_key: [u8; 16],
}

impl DirectoryKeys {
    /// Returns the keys in concatenated form (as found in Fxfs's crypt protocol).
    pub fn to_unwrapped_key(&self) -> Vec<u8> {
        let mut keys = Vec::with_capacity(64);
        keys.extend_from_slice(&self.cts_key);
        keys.extend_from_slice(&self.ino_hash_key);
        keys.extend_from_slice(&self.dir_hash_key);
        keys
    }
}

/// Returns fscrypt directory keys (for the ino-lblk32 algorithm).  These are all the keys
/// required to encrypt file names using fscrypt.
pub fn to_directory_keys(main_key: &[u8], uuid: &[u8], nonce: &[u8]) -> DirectoryKeys {
    let mut hdkf_info = [0; 17];
    hdkf_info[0] = ENCRYPTION_MODE_AES_256_CTS;
    hdkf_info[1..17].copy_from_slice(&uuid);
    DirectoryKeys {
        cts_key: hkdf::fscrypt_hkdf(main_key, &hdkf_info, hkdf::HKDF_CONTEXT_IV_INO_LBLK_32_KEY),
        ino_hash_key: hkdf::fscrypt_hkdf(main_key, &[], hkdf::HKDF_CONTEXT_INODE_HASH_KEY),
        dir_hash_key: hkdf::fscrypt_hkdf(main_key, &nonce, hkdf::HKDF_CONTEXT_DIRHASH_KEY),
    }
}

pub struct DirectoryKeysLblk64 {
    filename_key: [u8; 32],
    dir_hash_key: [u8; 16],
}

impl DirectoryKeysLblk64 {
    /// Returns the keys in concatenated form (32-byte filename key + 16-byte `dir_hash_key`).
    pub fn to_unwrapped_key(&self) -> Vec<u8> {
        let mut keys = Vec::with_capacity(48);
        keys.extend_from_slice(&self.filename_key);
        keys.extend_from_slice(&self.dir_hash_key);
        keys
    }
}

/// Returns fscrypt directory keys for the `IV_INO_LBLK_64` algorithm
/// (`HKDF_CONTEXT_IV_INO_LBLK_64_KEY = 4`).  The filename key is bound to `filenames_mode`.
pub fn to_directory_keys_lblk64(
    main_key: &[u8],
    uuid: &[u8],
    nonce: &[u8],
    filenames_mode: FilenamesMode,
) -> DirectoryKeysLblk64 {
    let mut hkdf_info = [0; 17];
    hkdf_info[0] = filenames_mode.mode_byte();
    hkdf_info[1..17].copy_from_slice(uuid);
    DirectoryKeysLblk64 {
        filename_key: hkdf::fscrypt_hkdf(
            main_key,
            &hkdf_info,
            hkdf::HKDF_CONTEXT_IV_INO_LBLK_64_KEY,
        ),
        dir_hash_key: hkdf::fscrypt_hkdf(main_key, nonce, hkdf::HKDF_CONTEXT_DIRHASH_KEY),
    }
}

pub fn to_xts_key(main_key: &[u8], uuid: [u8; 16]) -> [u8; 64] {
    let mut hdkf_info = [0; 17];
    hdkf_info[0] = ENCRYPTION_MODE_AES_256_XTS;
    hdkf_info[1..17].copy_from_slice(&uuid);
    hkdf::fscrypt_hkdf(&main_key, &hdkf_info, hkdf::HKDF_CONTEXT_IV_INO_LBLK_32_KEY)
}

/// Returns the length of an HCTR2-encrypted filename or symlink target: plaintext of `len` bytes
/// is zero-padded to at least one AES block ([`hctr2::BLOCK_SIZE`]) and to a multiple of
/// `padding`, capped at `max_len`.
fn hctr2_encrypted_len(len: usize, padding: usize, max_len: usize) -> usize {
    len.max(hctr2::BLOCK_SIZE).next_multiple_of(padding).min(max_len)
}

/// Encrypts a filename or symlink target in place using AES-256-HCTR2.
///
/// `padding` must be one of the Linux fscrypt padding sizes (`4`, `8`, `16`, or `32`).  Empty
/// inputs are zero-padded to [`hctr2::BLOCK_SIZE`] bytes and round-trip back to empty on
/// [`decrypt_filename_hctr2`].
pub fn encrypt_filename_hctr2(
    hctr2: &hctr2::Hctr2,
    tweak: &[u8; hctr2::TWEAK_SIZE],
    buffer: &mut Vec<u8>,
    padding: usize,
    max_len: usize,
) -> Result<(), Error> {
    ensure!(matches!(padding, 4 | 8 | 16 | 32), "Unsupported filename padding {padding}");
    ensure!(buffer.len() <= max_len, "Filename too long");
    buffer.resize(hctr2_encrypted_len(buffer.len(), padding, max_len), 0);
    hctr2.encrypt(tweak, buffer)
}

/// Decrypts a filename or symlink target in place using AES-256-HCTR2 and strips trailing
/// zero-padding bytes.
///
/// Returns an error if `buffer.len() > max_len` or `buffer.len() < hctr2::BLOCK_SIZE`.
pub fn decrypt_filename_hctr2(
    hctr2: &hctr2::Hctr2,
    tweak: &[u8; hctr2::TWEAK_SIZE],
    buffer: &mut Vec<u8>,
    max_len: usize,
) -> Result<(), Error> {
    ensure!(buffer.len() <= max_len, "Filename too long");
    hctr2.decrypt(tweak, buffer)?;
    while let Some(0) = buffer.last() {
        buffer.pop();
    }
    Ok(())
}

/// Encrypts a filename or symlink target in place using AES-256-CTS.
pub fn encrypt_filename_cts(
    cts_key: &[u8; 32],
    iv: &[u32; 4],
    buffer: &mut Vec<u8>,
    max_len: usize,
) -> Result<(), Error> {
    ensure!(buffer.len() <= max_len, "Filename too long");
    buffer.resize(buffer.len().next_multiple_of(FSCRYPT_PADDING), 0);

    let mut cbc = cbc::Encryptor::<aes::Aes256>::new(
        cts_key.try_into().unwrap(),
        iv.as_bytes().try_into().unwrap(),
    );
    let inout = InOutBuf::<'_, '_, u8>::from(&mut buffer[..]);
    let (mut blocks, _): (InOutBuf<'_, '_, Block<aes::Aes256>>, _) = inout.into_chunks();
    let mut chunks = blocks.get_out();
    cbc.encrypt_blocks(&mut chunks);
    if chunks.len() >= 2 {
        // We are encrypting with CTS.  In most cases, the padding will mean it's a multiple of
        // FSCRYPT_PADDING bytes, so all we need to do is swap the last two chunks.  There is one
        // exception: when the filename ends up being longer than max_len after padding.  In
        // that case, all we have to do is trim the end after swapping the last two chunks.
        chunks.swap(chunks.len() - 1, chunks.len() - 2);
        buffer.truncate(max_len);
    }
    Ok(())
}

/// Decrypts a filename or symlink target in place using AES-256-CTS.
pub fn decrypt_filename_cts(
    cts_key: &[u8; 32],
    iv: &[u32; 4],
    buffer: &mut Vec<u8>,
    max_len: usize,
) -> Result<(), Error> {
    ensure!(buffer.len() <= max_len, "Filename too long");
    let alignment = buffer.len() % FSCRYPT_PADDING;
    if alignment != 0 {
        // For CTS, the only case we need to care about is when the encrypted filename is
        // max_len bytes. In all other cases, the filename should be a multiple of FSCRYPT_PADDING
        // bytes.
        ensure!(
            buffer.len() == max_len && buffer.len() > FSCRYPT_PADDING,
            "Unexpected filename length"
        );

        // Decrypt the second to last block.
        let cipher = aes::Aes256::new(cts_key.try_into().unwrap());
        let mut out: Block<aes::Aes256> =
            buffer[max_len - alignment - FSCRYPT_PADDING..max_len - alignment].try_into().unwrap();
        cipher.decrypt_block(&mut out);

        // Copy the extra bytes we need.
        buffer.extend_from_slice(&out[alignment..]);
    }

    let mut cbc = cbc::Decryptor::<aes::Aes256>::new(
        cts_key.try_into().unwrap(),
        iv.as_bytes().try_into().unwrap(),
    );
    let inout = InOutBuf::<'_, '_, u8>::from(&mut buffer[..]);
    let (mut blocks, _): (InOutBuf<'_, '_, Block<aes::Aes256>>, _) = inout.into_chunks();
    let mut chunks = blocks.get_out();
    if chunks.len() >= 2 {
        chunks.swap(chunks.len() - 1, chunks.len() - 2);
    }
    cbc.decrypt_blocks(&mut chunks);

    // Strip padding
    while let Some(0) = buffer.last() {
        buffer.pop();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_main_key_to_identifier() {
        // Nb: Hard coded test vector from an fscrypt instance.
        let key_digest = "dc34d175ba21b27e2e92829b0dc12666ce8bfbcbae387014c6bb0d8b7678dafa6466bd7565b1a5999cd3f8a39a470528fa6816768e6985f0b10804af7d657810";
        let key: [u8; 64] = hex::decode(&key_digest).unwrap().try_into().unwrap();
        assert_eq!(hex::encode(main_key_to_identifier(&key)), "fc7f69a149f89a7529374cf9e96a6d13");
    }

    #[test]
    fn test_to_directory_keys_lblk64_mode_binding() {
        // Golden HKDF-SHA512 vectors generated with OpenSSL 3.6.5 using:
        //   info = "fscrypt\0" || HKDF_CONTEXT_IV_INO_LBLK_64_KEY (04) || mode || UUID
        let main_key = hex::decode(concat!(
            "9cdfd86c8d7023a0c11653501d81a21ee318eee2318ac17d2a44350758a2d47b",
            "f15ff524cb07478ef5dec4df7b63cef46bd466c0909e243f23454780a7616a93",
        ))
        .unwrap();
        let uuid = hex::decode("8409849be0894765acc1d6d0cc2f2c97").unwrap();
        let nonce = hex::decode("2a585d1cfdfd427d94b00f9329f4fbf9").unwrap();

        let cts = to_directory_keys_lblk64(&main_key, &uuid, &nonce, FilenamesMode::Aes256Cts)
            .to_unwrapped_key();
        let hctr2 = to_directory_keys_lblk64(&main_key, &uuid, &nonce, FilenamesMode::Aes256Hctr2)
            .to_unwrapped_key();

        assert_eq!(
            hex::encode(&cts[..32]),
            "9f5d59cdaac1960b57edcbd102ab97f58bf921975a0280a20bc41f649152d196"
        );
        assert_eq!(
            hex::encode(&hctr2[..32]),
            "d8516f7577ecbe697896d4c9106079d34722520a6cc871bdecd95d55a5ebb363"
        );
        // Dirhash key depends only on (main_key, nonce) and is shared across modes.
        assert_eq!(&cts[32..48], &hctr2[32..48]);
    }

    #[test]
    fn test_filename_hctr2_roundtrip() {
        let hctr2 = hctr2::Hctr2::new(&[0x42; 32]);
        let mut tweak = [0u8; hctr2::TWEAK_SIZE];
        tweak[4] = 7;
        let mut other_tweak = [0u8; hctr2::TWEAK_SIZE];
        other_tweak[4] = 8;

        for padding in [4, 8, 16, 32] {
            for (len, max_len) in [
                (0, MAX_FILENAME_LEN),
                (1, MAX_FILENAME_LEN),
                (15, MAX_FILENAME_LEN),
                (16, MAX_FILENAME_LEN),
                (17, MAX_FILENAME_LEN),
                (33, MAX_FILENAME_LEN),
                (MAX_FILENAME_LEN, MAX_FILENAME_LEN),
                (MAX_SYMLINK_LEN - 1, MAX_SYMLINK_LEN),
                (MAX_SYMLINK_LEN, MAX_SYMLINK_LEN),
            ] {
                let expected: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
                let mut buffer = expected.clone();
                encrypt_filename_hctr2(&hctr2, &tweak, &mut buffer, padding, max_len).unwrap();
                assert_eq!(buffer.len(), hctr2_encrypted_len(len, padding, max_len));
                if len > 0 {
                    assert_ne!(buffer[..len], expected[..]);
                }

                let mut other_buf = expected.clone();
                encrypt_filename_hctr2(&hctr2, &other_tweak, &mut other_buf, padding, max_len)
                    .unwrap();
                assert_ne!(other_buf, buffer, "tweak must affect ciphertext");

                decrypt_filename_hctr2(&hctr2, &tweak, &mut buffer, max_len).unwrap();
                assert_eq!(buffer, expected, "padding {padding} len {len} max_len {max_len}");
            }
        }
    }

    #[test]
    fn test_filename_hctr2_bad_inputs() {
        let hctr2 = hctr2::Hctr2::new(&[0x42; 32]);
        let tweak = [0u8; hctr2::TWEAK_SIZE];

        let mut too_long = vec![b'a'; MAX_FILENAME_LEN + 1];
        assert!(
            encrypt_filename_hctr2(
                &hctr2,
                &tweak,
                &mut too_long,
                FSCRYPT_PADDING,
                MAX_FILENAME_LEN
            )
            .is_err()
        );
        for bad_padding in [0, 1, 7, 64] {
            let mut buf = b"abc".to_vec();
            assert!(
                encrypt_filename_hctr2(&hctr2, &tweak, &mut buf, bad_padding, MAX_FILENAME_LEN)
                    .is_err(),
                "padding {bad_padding} should be rejected"
            );
        }
        for (len, max_len) in [
            (0, MAX_FILENAME_LEN),
            (1, MAX_FILENAME_LEN),
            (hctr2::BLOCK_SIZE - 1, MAX_FILENAME_LEN),
            (MAX_FILENAME_LEN + 1, MAX_FILENAME_LEN),
            (MAX_SYMLINK_LEN + 1, MAX_SYMLINK_LEN),
        ] {
            let mut buf = vec![0xab; len];
            assert!(
                decrypt_filename_hctr2(&hctr2, &tweak, &mut buf, max_len).is_err(),
                "decrypt len {len} max_len {max_len} should fail"
            );
        }
    }

    #[test]
    fn test_context_rejects_unsupported_modes_and_flags() {
        let mut raw = [0u8; 40];
        raw[0] = 2;
        raw[1] = ENCRYPTION_MODE_AES_256_XTS;
        raw[2] = ENCRYPTION_MODE_AES_256_CTS;
        raw[3] = POLICY_FLAGS_PAD_16;
        assert!(Context::try_from_bytes(&raw).unwrap().is_some());

        // Consumers like f2fs_reader rely on Context::try_from_bytes rejecting modes/flags
        // they do not implement yet.
        let mut hctr2_ctx = raw;
        hctr2_ctx[2] = ENCRYPTION_MODE_AES_256_HCTR2;
        assert!(Context::try_from_bytes(&hctr2_ctx).is_err());

        let mut lblk64_ctx = raw;
        lblk64_ctx[3] = 0x08 | POLICY_FLAGS_PAD_16; // IV_INO_LBLK_64
        assert!(Context::try_from_bytes(&lblk64_ctx).is_err());
    }

    #[test]
    fn test_filename_cts_roundtrip() {
        let key = [0x42; 32];
        let iv = [0x11; 4];
        for (len, max_len) in [
            (0, MAX_FILENAME_LEN),
            (1, MAX_FILENAME_LEN),
            (16, MAX_FILENAME_LEN),
            (17, MAX_FILENAME_LEN),
            (32, MAX_FILENAME_LEN),
            (MAX_FILENAME_LEN, MAX_FILENAME_LEN),
            (MAX_SYMLINK_LEN - 8, MAX_SYMLINK_LEN),
            (MAX_SYMLINK_LEN, MAX_SYMLINK_LEN),
        ] {
            let expected: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
            let mut buffer = expected.clone();
            encrypt_filename_cts(&key, &iv, &mut buffer, max_len).unwrap();
            // Short names are padded to a 16 byte multiple, then truncated to `max_len` by CTS.
            assert_eq!(buffer.len(), len.next_multiple_of(FSCRYPT_PADDING).min(max_len));
            decrypt_filename_cts(&key, &iv, &mut buffer, max_len).unwrap();
            assert_eq!(buffer, expected, "len {len}");
        }
    }

    #[test]
    fn test_filename_cts_bad_lengths() {
        let key = [0x42; 32];
        let iv = [0x11; 4];
        let mut too_long = vec![b'a'; MAX_FILENAME_LEN + 1];
        assert!(encrypt_filename_cts(&key, &iv, &mut too_long, MAX_FILENAME_LEN).is_err());
        // Inputs must fit in `max_len`, and partial blocks are only valid at exactly `max_len`
        // with a full block to steal from.
        for (len, max_len) in [
            (1, MAX_FILENAME_LEN),
            (17, MAX_FILENAME_LEN),
            (5, 5),
            (MAX_FILENAME_LEN + 1, MAX_FILENAME_LEN),
        ] {
            let mut buffer = vec![0xab; len];
            let result = decrypt_filename_cts(&key, &iv, &mut buffer, max_len);
            assert!(result.is_err(), "len {len} max_len {max_len}");
        }
    }
}
