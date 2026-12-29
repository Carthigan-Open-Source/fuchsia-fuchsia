// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::{EncryptionKey, UnwrappedKey, WrappedKey};
use anyhow::Error;
pub use fscrypt::{FSCRYPT_PADDING, MAX_SYMLINK_LEN};
use fscrypt::{MAX_FILENAME_LEN, decrypt_filename_cts, encrypt_filename_cts};
use std::collections::BTreeMap;
use std::sync::Arc;
pub use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};
pub use storage_xts::{Tweak, XtsInPlaceProcessor, XtsProcessor};
use zx_status as zx;

pub mod fscrypt_ino_lblk32;
pub mod fscrypt_ino_lblk64;
#[cfg(test)]
mod fscrypt_test_data;
pub(crate) mod fxfs;

// Fxfs will always use a block size >= 512 bytes, so we just assume a sector size of 512 bytes,
// which will work fine even if a different block size is used by Fxfs or the underlying device.
const SECTOR_SIZE: u64 = 512;
const BLOCK_SIZE: usize = 4096;

/// Trait defining common methods shared across all ciphers.
pub trait Cipher: std::fmt::Debug + Send + Sync {
    /// Encrypts data in the `buffer`.
    ///
    /// * `offset` is the byte offset within the file.
    /// * `buffer` is mutated in place.
    ///
    /// `buffer` *must* be 16 byte aligned.
    fn encrypt(
        &self,
        ino: u64,
        attribute_id: u64,
        device_offset: u64,
        file_offset: u64,
        buffer: MutPtrByteSlice<'_>,
    ) -> Result<(), Error>;

    /// Decrypt the data in `buffer`.
    ///
    /// * `offset` is the byte offset within the file.
    /// * `buffer` is mutated in place.
    ///
    /// `buffer` *must* be 16 byte aligned.
    fn decrypt(
        &self,
        ino: u64,
        attribute_id: u64,
        device_offset: u64,
        file_offset: u64,
        buffer: MutPtrByteSlice<'_>,
    ) -> Result<(), Error>;

    /// Decrypts data from `src` into `dst`.
    ///
    /// * `file_offset` is the byte offset within the file.
    /// * `src` and `dst` must have the same length.
    /// * `src` and `dst` must both be aligned to 64 bytes.
    fn decrypt_to(
        &self,
        ino: u64,
        attribute_id: u64,
        device_offset: u64,
        file_offset: u64,
        src: PtrByteSlice<'_>,
        mut dst: MutPtrByteSlice<'_>,
    ) -> Result<(), Error> {
        dst.copy_from_ptr_slice(src);
        self.decrypt(ino, attribute_id, device_offset, file_offset, dst)
    }

    /// Encrypts the filename contained in `buffer`.
    fn encrypt_filename(&self, object_id: u64, buffer: &mut Vec<u8>) -> Result<(), Error>;

    /// Decrypts the filename contained in `buffer`.
    fn decrypt_filename(&self, object_id: u64, buffer: &mut Vec<u8>) -> Result<(), Error>;

    /// Encrypts the symlink target contained in `buffer`.
    fn encrypt_symlink(&self, object_id: u64, buffer: &mut Vec<u8>) -> Result<(), Error> {
        self.encrypt_filename(object_id, buffer)
    }

    /// Decrypts the symlink target contained in `buffer`.
    fn decrypt_symlink(&self, object_id: u64, buffer: &mut Vec<u8>) -> Result<(), Error> {
        self.decrypt_filename(object_id, buffer)
    }

    /// Returns a hash_code to use.
    /// Note in the case of encrypted filenames, takes the raw encrypted bytes.
    fn hash_code(&self, _raw_filename: &[u8], filename: &[u8]) -> Option<u32>;

    /// Returns a case-folded hash_code to use for 'filename'.
    fn hash_code_casefold(&self, _filename: &[u8]) -> u32;

    /// True if supports inline encryption
    fn supports_inline_encryption(&self) -> bool;

    /// If this cipher type supports inline encryption, returns the (dun, slot) value.
    /// Else returns None.
    fn crypt_ctx(&self, ino: u64, attribute_id: u64, file_offset: u64) -> Option<(u64, u8)>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyType {
    FxfsSingleKey,
    Fxfs,
    FscryptInoLblk32Dir,
    FscryptInoLblk32File,
    FscryptInoLblk64Dir,
    FscryptInoLblk64Hctr2Dir,
    FscryptInoLblk64File,
    FscryptInoLblk64Hctr2File,
}

pub trait ToKeyType {
    fn to_key_type(&self) -> Option<KeyType>;
}

impl ToKeyType for WrappedKey {
    fn to_key_type(&self) -> Option<KeyType> {
        match self {
            WrappedKey::FxfsSingleKey(_) => Some(KeyType::FxfsSingleKey),
            WrappedKey::Fxfs(_) => Some(KeyType::Fxfs),
            WrappedKey::FscryptInoLblk32Dir { .. } => Some(KeyType::FscryptInoLblk32Dir),
            WrappedKey::FscryptInoLblk32File { .. } => Some(KeyType::FscryptInoLblk32File),
            WrappedKey::FscryptInoLblk64Dir { .. } => Some(KeyType::FscryptInoLblk64Dir),
            WrappedKey::FscryptInoLblk64Hctr2Dir { .. } => Some(KeyType::FscryptInoLblk64Hctr2Dir),
            WrappedKey::FscryptInoLblk64File { .. } => Some(KeyType::FscryptInoLblk64File),
            WrappedKey::FscryptInoLblk64Hctr2File { .. } => {
                Some(KeyType::FscryptInoLblk64Hctr2File)
            }
            _ => None,
        }
    }
}

impl ToKeyType for EncryptionKey {
    fn to_key_type(&self) -> Option<KeyType> {
        match self {
            EncryptionKey::LegacyFxfs(_) => unreachable!(),
            EncryptionKey::FxfsSingleKey(_) => Some(KeyType::FxfsSingleKey),
            EncryptionKey::Fxfs(_) => Some(KeyType::Fxfs),
            EncryptionKey::FscryptInoLblk32Dir { .. } => Some(KeyType::FscryptInoLblk32Dir),
            EncryptionKey::FscryptInoLblk32File { .. } => Some(KeyType::FscryptInoLblk32File),
            EncryptionKey::FscryptInoLblk64Dir { .. } => Some(KeyType::FscryptInoLblk64Dir),
            EncryptionKey::FscryptInoLblk64Hctr2Dir { .. } => {
                Some(KeyType::FscryptInoLblk64Hctr2Dir)
            }
            EncryptionKey::FscryptInoLblk64File { .. } => Some(KeyType::FscryptInoLblk64File),
            EncryptionKey::FscryptInoLblk64Hctr2File { .. } => {
                Some(KeyType::FscryptInoLblk64Hctr2File)
            }
        }
    }
}

impl ToKeyType for KeyType {
    fn to_key_type(&self) -> Option<KeyType> {
        Some(*self)
    }
}

/// Helper function to obtain a Cipher for a key.
/// Uses key to interpret the meaning of the UnwrappedKey blob and then creates a
/// cipher instance from the blob, returning it.
#[inline]
pub fn key_to_cipher(
    key_type: &impl ToKeyType,
    unwrapped_key: &UnwrappedKey,
) -> Result<Arc<dyn Cipher>, zx::Status> {
    match key_type.to_key_type().ok_or(zx::Status::NOT_SUPPORTED)? {
        KeyType::FxfsSingleKey => {
            Ok(Arc::new(fxfs::FxfsCipher::try_new_single_key(unwrapped_key)?))
        }
        KeyType::Fxfs => Ok(Arc::new(fxfs::FxfsCipher::try_new(unwrapped_key)?)),
        KeyType::FscryptInoLblk32Dir => {
            Ok(Arc::new(fscrypt_ino_lblk32::FscryptInoLblk32DirCipher::new(unwrapped_key)?))
        }
        KeyType::FscryptInoLblk32File => {
            Ok(Arc::new(fscrypt_ino_lblk32::FscryptInoLblk32FileCipher::new(unwrapped_key)))
        }
        KeyType::FscryptInoLblk64Dir => {
            Ok(Arc::new(fscrypt_ino_lblk64::FscryptInoLblk64DirCipher::new(unwrapped_key)))
        }
        KeyType::FscryptInoLblk64Hctr2Dir => {
            Ok(Arc::new(fscrypt_ino_lblk64::FscryptInoLblk64Hctr2DirCipher::new(unwrapped_key)?))
        }
        KeyType::FscryptInoLblk64File | KeyType::FscryptInoLblk64Hctr2File => {
            Ok(Arc::new(fscrypt_ino_lblk64::FscryptInoLblk64FileCipher::new(unwrapped_key)))
        }
    }
}

#[derive(Clone, Debug)]
pub enum CipherHolder {
    Cipher(Arc<dyn Cipher>),
    Unavailable,
}

impl CipherHolder {
    pub fn into_cipher(self) -> Option<Arc<dyn Cipher>> {
        match self {
            CipherHolder::Cipher(c) => Some(c),
            _ => None,
        }
    }
}

/// A container that holds ciphers related to a specific object.
#[derive(Clone, Debug, Default)]
pub struct CipherSet(BTreeMap<u64, CipherHolder>);
impl CipherSet {
    pub fn find_key(self: &Arc<Self>, id: u64) -> FindKeyResult {
        match self.0.get(&id) {
            Some(CipherHolder::Cipher(cipher)) => FindKeyResult::Key(Arc::clone(cipher)),
            Some(CipherHolder::Unavailable) => FindKeyResult::Unavailable,
            None => FindKeyResult::NotFound,
        }
    }

    pub fn add_key(&mut self, id: u64, cipher: CipherHolder) {
        self.0.insert(id, cipher);
    }
}
impl From<Vec<(u64, CipherHolder)>> for CipherSet {
    fn from(keys: Vec<(u64, CipherHolder)>) -> Self {
        Self(keys.into_iter().collect())
    }
}
impl From<BTreeMap<u64, CipherHolder>> for CipherSet {
    fn from(keys: BTreeMap<u64, CipherHolder>) -> Self {
        Self(keys)
    }
}

pub enum FindKeyResult {
    /// No key registered with that key_id.
    NotFound,
    /// The key is known, but not available for use (cannot be unwrapped).
    Unavailable,
    Key(Arc<dyn Cipher>),
}
