// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use super::{Cipher, SECTOR_SIZE, Tweak, UnwrappedKey, XtsInPlaceProcessor, XtsProcessor};
use crate::{FXFS_KEY_SIZE, XtsKey};
use aes::cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
use aes::{Aes256, Aes256Enc};
use anyhow::Error;
use log::warn;
pub use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};
use zerocopy::IntoBytes;
use zx_status as zx;

#[derive(Debug)]
pub struct FxfsCipher {
    data_key: Aes256,
    tweak_key: Aes256Enc,
}

impl From<&XtsKey> for FxfsCipher {
    fn from(key: &XtsKey) -> Self {
        Self {
            data_key: Aes256::new(key.data_key().into()),
            tweak_key: Aes256Enc::new(key.tweak_key().into()),
        }
    }
}

impl FxfsCipher {
    /// Creates a two-key AES-256-XTS cipher from a 64-byte key (`data_key || tweak_key`).
    /// Rejects keys with the wrong length or identical halves per FIPS 140-3 IG C.I.
    pub fn try_new(key: &UnwrappedKey) -> Result<Self, zx::Status> {
        Ok(Self::from(&XtsKey::try_from(key)?))
    }

    /// Creates a two-key AES-256-XTS cipher from a 64-byte key (`data_key || tweak_key`).
    /// Panics if the key length is not 64 bytes or if the two 32-byte halves are equal.
    pub fn new(key: &UnwrappedKey) -> Self {
        Self::try_new(key).expect("Invalid two-key AES-256-XTS key")
    }

    /// Creates a legacy single-key AES-256-XTS cipher from a 32-byte key.
    /// Only for decrypting/reading legacy `FxfsSingleKey` files and layers.
    pub fn try_new_single_key(key: &UnwrappedKey) -> Result<Self, zx::Status> {
        if key.len() != FXFS_KEY_SIZE {
            return Err(zx::Status::INVALID_ARGS);
        }
        let tweak_key = Aes256Enc::new(key.as_slice().try_into().unwrap());
        let data_key = Aes256::from(&tweak_key);
        Ok(Self { data_key, tweak_key })
    }

    /// Creates a legacy single-key AES-256-XTS cipher from a 32-byte key.
    /// Panics if the key length is not 32 bytes.
    #[cfg(test)]
    pub fn new_single_key(key: &UnwrappedKey) -> Self {
        Self::try_new_single_key(key).expect("Invalid single-key AES-256-XTS key")
    }
}
impl Cipher for FxfsCipher {
    fn encrypt(
        &self,
        _ino: u64,
        attribute_id: u64,
        _device_offset: u64,
        file_offset: u64,
        mut buffer: MutPtrByteSlice<'_>,
    ) -> Result<(), Error> {
        fxfs_trace::duration!("encrypt", "len" => buffer.len());
        assert_eq!(file_offset % SECTOR_SIZE, 0);
        let mut sector_offset = file_offset / SECTOR_SIZE;
        assert_eq!(buffer.len() % (SECTOR_SIZE as usize), 0);
        let upper_tweak = (attribute_id as u128) << 64;
        let mut offset = 0;
        while offset < buffer.len() {
            let sector = buffer.reborrow().subslice_mut(offset..offset + SECTOR_SIZE as usize);
            let mut tweak = Tweak(upper_tweak | (sector_offset as u128));
            self.tweak_key.encrypt_block(tweak.as_mut_bytes().try_into().unwrap());
            self.data_key.encrypt_with_backend(XtsInPlaceProcessor::new(tweak, sector));
            sector_offset += 1;
            offset += SECTOR_SIZE as usize;
        }
        Ok(())
    }

    fn decrypt(
        &self,
        _ino: u64,
        attribute_id: u64,
        _device_offset: u64,
        file_offset: u64,
        mut buffer: MutPtrByteSlice<'_>,
    ) -> Result<(), Error> {
        fxfs_trace::duration!("decrypt", "len" => buffer.len());
        assert_eq!(file_offset % SECTOR_SIZE, 0);
        let mut sector_offset = file_offset / SECTOR_SIZE;
        assert_eq!(buffer.len() % (SECTOR_SIZE as usize), 0);
        let upper_tweak = (attribute_id as u128) << 64;
        let mut offset = 0;
        while offset < buffer.len() {
            let sector = buffer.reborrow().subslice_mut(offset..offset + SECTOR_SIZE as usize);
            let mut tweak = Tweak(upper_tweak | (sector_offset as u128));
            self.tweak_key.encrypt_block(tweak.as_mut_bytes().try_into().unwrap());
            self.data_key.decrypt_with_backend(XtsInPlaceProcessor::new(tweak, sector));
            sector_offset += 1;
            offset += SECTOR_SIZE as usize;
        }
        Ok(())
    }

    fn decrypt_to(
        &self,
        _ino: u64,
        attribute_id: u64,
        _device_offset: u64,
        file_offset: u64,
        src: PtrByteSlice<'_>,
        mut dst: MutPtrByteSlice<'_>,
    ) -> Result<(), Error> {
        fxfs_trace::duration!("decrypt_to", "len" => src.len());
        assert_eq!(src.len(), dst.len());
        assert_eq!(file_offset % SECTOR_SIZE, 0);
        let mut sector_offset = file_offset / SECTOR_SIZE;
        assert_eq!(src.len() % (SECTOR_SIZE as usize), 0);
        let upper_tweak = (attribute_id as u128) << 64;
        let mut offset = 0;
        while offset < src.len() {
            let src_sector = src.subslice(offset..offset + SECTOR_SIZE as usize);
            let dst_sector = dst.reborrow().subslice_mut(offset..offset + SECTOR_SIZE as usize);
            let mut tweak = Tweak(upper_tweak | (sector_offset as u128));
            self.tweak_key.encrypt_block(tweak.as_mut_bytes().try_into().unwrap());
            // Both src and destination should be aligned to 64 bytes.
            self.data_key.decrypt_with_backend(XtsProcessor::new(tweak, src_sector, dst_sector));
            sector_offset += 1;
            offset += SECTOR_SIZE as usize;
        }
        Ok(())
    }

    fn encrypt_filename(&self, _object_id: u64, _buffer: &mut Vec<u8>) -> Result<(), Error> {
        debug_assert!(false, "encrypt_filename called on fxfs cipher");
        Err(zx_status::Status::NOT_SUPPORTED.into())
    }

    fn decrypt_filename(&self, _object_id: u64, _buffer: &mut Vec<u8>) -> Result<(), Error> {
        // NOTE: This isn't a debug assertion because it would trip on the golden image tests.
        warn!("decrypt_filename called on fxfs cipher");
        Err(zx_status::Status::NOT_SUPPORTED.into())
    }

    fn hash_code(&self, _raw_filename: &[u8], _filename: &[u8]) -> Option<u32> {
        debug_assert!(false, "hash_code called on fxfs cipher");
        None
    }

    fn hash_code_casefold(&self, _filename: &[u8]) -> u32 {
        debug_assert!(false, "hash_code_casefold called on fxfs cipher");
        0
    }

    fn supports_inline_encryption(&self) -> bool {
        false
    }

    fn crypt_ctx(&self, _ino: u64, _attribute_id: u64, _file_offset: u64) -> Option<(u64, u8)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Cipher, FxfsCipher, SECTOR_SIZE};
    use crate::{FXFS_KEY_SIZE, FXFS_XTS_KEY_SIZE, UnwrappedKey, derive_xts_key};
    use aes::Aes256;
    use aes::cipher::{BlockCipherEncrypt, KeyInit};
    use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};
    use zx_status as zx;

    fn test_xts_key(seed: u8) -> UnwrappedKey {
        UnwrappedKey::new(derive_xts_key(&[seed; FXFS_KEY_SIZE]).expect("derive_xts_key").to_vec())
    }

    #[test]
    fn test_fxfs_cipher_rejects_invalid_keys() {
        assert_eq!(
            FxfsCipher::try_new(&UnwrappedKey::new(vec![0x42; FXFS_KEY_SIZE])).unwrap_err(),
            zx::Status::INVALID_ARGS
        );
        assert_eq!(
            FxfsCipher::try_new(&UnwrappedKey::new(vec![0x42; FXFS_XTS_KEY_SIZE])).unwrap_err(),
            zx::Status::INVALID_ARGS
        );
        assert_eq!(
            FxfsCipher::try_new_single_key(&UnwrappedKey::new(vec![0x42; FXFS_XTS_KEY_SIZE]))
                .unwrap_err(),
            zx::Status::INVALID_ARGS
        );
    }

    #[test]
    fn test_fxfs_cipher_domain_separates_attribute_id() {
        let key = test_xts_key(0x42);
        let cipher = FxfsCipher::new(&key);
        let mut buf0 = vec![0x12; SECTOR_SIZE as usize];
        let mut buf1 = vec![0x12; SECTOR_SIZE as usize];

        cipher.encrypt(1, 0, 0, 0, MutPtrByteSlice::from(&mut buf0[..])).expect("encrypt attr 0");
        cipher.encrypt(1, 4, 0, 0, MutPtrByteSlice::from(&mut buf1[..])).expect("encrypt attr 4");
        assert_ne!(buf0, buf1, "FxfsCipher should domain-separate tweaks across attribute_id");

        // Verify decryption works correctly for each attribute_id
        cipher.decrypt(1, 0, 0, 0, MutPtrByteSlice::from(&mut buf0[..])).expect("decrypt attr 0");
        assert_eq!(buf0, vec![0x12; SECTOR_SIZE as usize]);

        cipher.decrypt(1, 4, 0, 0, MutPtrByteSlice::from(&mut buf1[..])).expect("decrypt attr 4");
        assert_eq!(buf1, vec![0x12; SECTOR_SIZE as usize]);
    }

    #[test]
    fn test_fxfs_cipher_decrypt_to() {
        let key = test_xts_key(0x42);
        let cipher = FxfsCipher::new(&key);
        #[derive(Clone, Copy)]
        #[repr(align(64))]
        struct Aligned64<T>(T);
        let plaintext = Aligned64([0x12u8; 4 * SECTOR_SIZE as usize]);
        let mut ciphertext = plaintext;
        cipher.encrypt(1, 0, 0, 0, MutPtrByteSlice::from(&mut ciphertext.0[..])).expect("encrypt");

        let mut decrypted = Aligned64([0u8; 4 * SECTOR_SIZE as usize]);
        cipher
            .decrypt_to(
                1,
                0,
                0,
                0,
                PtrByteSlice::from(&ciphertext.0[..]),
                MutPtrByteSlice::from(&mut decrypted.0[..]),
            )
            .expect("decrypt_to");
        assert_eq!(decrypted.0, plaintext.0);
    }

    #[test]
    fn test_fxfs_cipher_two_key_prevents_zero_ciphertext_tweak_leak() {
        // Under single-key XTS with j = 0, decrypting C_0 = 0 at tweak i = 0 yields
        // D_K(E_K(0)) ^ E_K(0) = E_K(0). Verify two-key XTS does not exhibit this cancellation.
        let key = test_xts_key(0x42);
        let cipher = FxfsCipher::new(&key);
        let tweak_aes = Aes256::new(key[FXFS_KEY_SIZE..FXFS_XTS_KEY_SIZE].try_into().unwrap());
        let mut expected_tweak = [0u8; 16];
        tweak_aes.encrypt_block((&mut expected_tweak).into());

        let mut buf = vec![0u8; SECTOR_SIZE as usize];
        cipher.decrypt(1, 0, 0, 0, MutPtrByteSlice::from(&mut buf[..])).expect("decrypt");
        assert_ne!(&buf[..16], &expected_tweak);

        // Contrast with legacy single-key mode, which does cancel out at j = 0.
        let single_key = UnwrappedKey::new(vec![0x42; FXFS_KEY_SIZE]);
        let legacy_cipher = FxfsCipher::new_single_key(&single_key);
        let legacy_aes = Aes256::new(single_key.as_slice().try_into().unwrap());
        let mut legacy_tweak = [0u8; 16];
        legacy_aes.encrypt_block((&mut legacy_tweak).into());
        let mut legacy_buf = vec![0u8; SECTOR_SIZE as usize];
        legacy_cipher
            .decrypt(1, 0, 0, 0, MutPtrByteSlice::from(&mut legacy_buf[..]))
            .expect("decrypt");
        assert_eq!(&legacy_buf[..16], &legacy_tweak);
    }
}
