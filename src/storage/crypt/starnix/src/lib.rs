// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use aes_gcm_siv::aead::Aead;
use aes_gcm_siv::{Aes256GcmSiv, KeyInit as _, Nonce};
use anyhow::{Error, bail};
use async_trait::async_trait;
use fidl_fuchsia_fxfs::{
    self as ffxfs, CryptRequest, CryptRequestStream, FscryptKeyIdentifier,
    FscryptKeyIdentifierAndNonce, ObjectType, WrappedKey,
};
use fidl_fuchsia_hardware_inlineencryption::DeviceSynchronousProxy;
use fscrypt::hkdf::{HKDF_CONTEXT_INODE_HASH_KEY, HKDF_CONTEXT_KEY_IDENTIFIER, fscrypt_hkdf};
use fuchsia_sync::Mutex;
use futures::stream::StreamExt;
use fxfs_crypto::{Crypt, EncryptionKey, FxfsKey, KeyPurpose, UnwrappedKey, WrappingKeyId};
use hkdf::Hkdf;
use linux_uapi::{FSCRYPT_KEY_IDENTIFIER_SIZE, FSCRYPT_MAX_KEY_SIZE};
use starnix_uapi::errors::{Errno, errno, error, from_status_like_fdio};
use std::collections::BTreeSet;
use std::collections::hash_map::{Entry, HashMap};
use std::ops::RangeInclusive;
use std::sync::OnceLock;

// In this implementation of fscrypt, we use a HKDF (Hmac Key Derivation Function) to derive a
// a wrapping key and wrapping key id from the raw key bytes passed in by a user on
// FS_IOC_ADD_ENCRYPTION_KEY. HKDFs requires an input "info" string. We define constants for the
// respective "info" strings here.
const FXFS_FSCRYPT_WRAPPING_KEY_INFO: &str = "fscrypt1";
const FSCRYPT_HKDF_NONCE_PREFIX: &[u8] = b"fscrypt\0";

const DATA_UNIT_SIZE: u32 = 4096;
const AES256_KEY_SIZE: usize = 32;

/// Minimum wrapping key length (in bytes) accepted by `CryptService::add_wrapping_key`, matching
/// Linux `Documentation/filesystems/fscrypt.rst`.
const FSCRYPT_MIN_KEY_SIZE: usize = 16;

/// Maximum raw wrapping key length (in bytes) in software mode, matching `FSCRYPT_MAX_KEY_SIZE`.
const FSCRYPT_MAX_RAW_KEY_SIZE: usize = FSCRYPT_MAX_KEY_SIZE as usize;

/// Maximum ephemeral hardware-wrapped key length (in bytes) accepted when an inline encryption
/// device is attached. Hardware-wrapped key blobs include platform-specific wrapping metadata and
/// can exceed `FSCRYPT_MAX_KEY_SIZE`, while remaining well below FIDL channel message limits; only
/// the derived raw secret (bounded by `FSCRYPT_MAX_KEY_SIZE`) is retained in memory.
const MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE: usize = 4096;

/// Maximum number of wrapping keys retained per UID, matching Linux's default
/// `kernel.keys.maxkeys` keyring quota (`keyrings(7)`).
const MAX_KEYS_PER_UID: usize = 200;

/// Maximum number of distinct UIDs that may reference a single wrapping key.
const MAX_USERS_PER_KEY: usize = 1024;

/// Maximum number of distinct user-added wrapping keys retained before non-root (`uid != 0`)
/// additions of new keys are rejected with `EDQUOT`. Root (`uid == 0`) is exempt from this
/// global limit (while still subject to `MAX_KEYS_PER_UID`).
const MAX_TOTAL_USER_KEYS: usize = 4096;

/// An fscrypt wrapping key id.
pub type EncryptionKeyId = [u8; FSCRYPT_KEY_IDENTIFIER_SIZE as usize];

/// Policy mode derived from `fscrypt_policy_v2` flags on `FS_IOC_SET_ENCRYPTION_POLICY`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FscryptMode {
    /// Default v2 policy (`flags` has neither `IV_INO_LBLK_64` nor `IV_INO_LBLK_32`):
    /// uses per-file wrapped keys (`WrappedKey::Fxfs` / `FxfsCipher`) for files.
    #[default]
    Standard,
    /// `FSCRYPT_POLICY_FLAG_IV_INO_LBLK_64`: shared hardware keyslot with 64-bit
    /// `(ino << 32) | lblk_num` DUNs and `HKDF_CONTEXT_IV_INO_LBLK_64_KEY` (4).
    InoLblk64,
    /// `FSCRYPT_POLICY_FLAG_IV_INO_LBLK_32`: shared hardware keyslot with 32-bit
    /// `(SipHash(ino) + lblk_num) as u32` DUNs and `HKDF_CONTEXT_IV_INO_LBLK_32_KEY` (6).
    InoLblk32,
}

impl FscryptMode {
    pub fn from_flags(flags: fidl_fuchsia_io::FscryptPolicyFlags) -> Self {
        if flags.contains(fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64) {
            Self::InoLblk64
        } else if flags.contains(fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32) {
            Self::InoLblk32
        } else {
            Self::Standard
        }
    }
}

/// Validated directory key derivation mode combining `FscryptMode` and filenames encryption mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DirectoryKeyMode {
    InoLblk32Cts,
    InoLblk64Cts,
    InoLblk64Hctr2,
}

const MODE_FLAGS_MASK: u8 = fidl_fuchsia_io::FscryptPolicyFlags::DIRECT_KEY.bits()
    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64.bits()
    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32.bits();
const PAD_FLAGS_MASK: u8 = fidl_fuchsia_io::FscryptPolicyFlags::PAD_8.bits()
    | fidl_fuchsia_io::FscryptPolicyFlags::PAD_16.bits();

struct KeyInfo {
    users: BTreeSet<u32>,
    key: Box<[u8]>,
    key_token: Option<zx::EventPair>,
    /// Per-key generation assigned when this entry is inserted into `user_keys`.
    generation: u64,
}

impl KeyInfo {
    fn try_attach_user(
        &mut self,
        uid: u32,
        uid_key_counts: &mut HashMap<u32, usize>,
    ) -> Result<(), Errno> {
        if self.users.contains(&uid) {
            return Ok(());
        }
        if self.users.len() >= MAX_USERS_PER_KEY
            || uid_key_counts.get(&uid).copied().unwrap_or(0) >= MAX_KEYS_PER_UID
        {
            return error!(EDQUOT);
        }
        self.users.insert(uid);
        *uid_key_counts.entry(uid).or_insert(0) += 1;
        Ok(())
    }
}

struct CryptServiceInner {
    user_keys: HashMap<EncryptionKeyId, KeyInfo>,
    uid_key_counts: HashMap<u32, usize>,
    /// Next per-key generation to assign when a key is newly inserted into `user_keys`.
    next_key_generation: u64,
}

impl CryptServiceInner {
    fn check_new_key_quota(&self, uid: u32) -> Result<(), Errno> {
        if (uid != 0 && self.user_keys.len() >= MAX_TOTAL_USER_KEYS)
            || self.uid_key_counts.get(&uid).copied().unwrap_or(0) >= MAX_KEYS_PER_UID
        {
            return error!(EDQUOT);
        }
        Ok(())
    }

    fn insert_new_key(
        &mut self,
        key_identifier: EncryptionKeyId,
        uid: u32,
        key: Box<[u8]>,
        key_token: Option<zx::EventPair>,
    ) -> EncryptionKeyId {
        let generation = self.next_key_generation;
        self.next_key_generation = self.next_key_generation.wrapping_add(1);
        let prev = self.user_keys.insert(
            key_identifier,
            KeyInfo { users: BTreeSet::from([uid]), key, key_token, generation },
        );
        debug_assert!(prev.is_none());
        *self.uid_key_counts.entry(uid).or_insert(0) += 1;
        key_identifier
    }

    fn insert_or_attach_key(
        &mut self,
        key_identifier: EncryptionKeyId,
        uid: u32,
        make_key: impl FnOnce() -> Box<[u8]>,
    ) -> Result<EncryptionKeyId, Errno> {
        if let Some(info) = self.user_keys.get_mut(&key_identifier) {
            info.try_attach_user(uid, &mut self.uid_key_counts)?;
            return Ok(key_identifier);
        }
        self.check_new_key_quota(uid)?;
        Ok(self.insert_new_key(key_identifier, uid, make_key(), None))
    }

    fn forget_key_for_uid(
        &mut self,
        wrapping_key_id: EncryptionKeyId,
        uid: u32,
    ) -> Result<(), Errno> {
        match self.user_keys.entry(wrapping_key_id) {
            Entry::Occupied(mut e) => {
                let info = e.get_mut();
                if !info.users.remove(&uid) {
                    return error!(ENOKEY);
                }
                if info.users.is_empty() {
                    e.remove();
                }
            }
            Entry::Vacant(_) => {
                return error!(ENOKEY);
            }
        }
        if let Entry::Occupied(mut count_entry) = self.uid_key_counts.entry(uid) {
            let count = count_entry.get_mut();
            debug_assert!(*count >= 1);
            *count = count.saturating_sub(1);
            if *count == 0 {
                count_entry.remove();
            }
        } else {
            debug_assert!(false, "missing uid_key_counts entry for uid {uid}");
        }
        Ok(())
    }
}

pub struct CryptService {
    metadata_key: (EncryptionKeyId, Box<[u8]>),
    data_key: (EncryptionKeyId, Box<[u8]>),
    inner: Mutex<CryptServiceInner>,
    inline_crypto_proxy: Option<DeviceSynchronousProxy>,
    uuid: OnceLock<[u8; 16]>,
}

impl CryptService {
    /// Creates a new crypt service that supports Starnix user volumes.
    pub fn new(
        raw_metadata_key: &[u8],
        raw_data_key: &[u8],
        inline_crypto_proxy: Option<DeviceSynchronousProxy>,
    ) -> Self {
        let metadata_wrapping_key_id = derive_lblk32_wrapping_key_id(raw_metadata_key);
        let data_wrapping_key_id = derive_lblk32_wrapping_key_id(raw_data_key);

        Self {
            metadata_key: (metadata_wrapping_key_id, raw_metadata_key.into()),
            data_key: (data_wrapping_key_id, raw_data_key.into()),
            inner: Mutex::new(CryptServiceInner {
                user_keys: HashMap::new(),
                uid_key_counts: HashMap::new(),
                next_key_generation: 1,
            }),
            inline_crypto_proxy,
            uuid: OnceLock::new(),
        }
    }

    fn volume_key(&self, wrapping_key_id: &WrappingKeyId) -> Option<&[u8]> {
        if *wrapping_key_id == self.metadata_key.0 {
            Some(&self.metadata_key.1)
        } else if *wrapping_key_id == self.data_key.0 {
            Some(&self.data_key.1)
        } else {
            None
        }
    }

    /// Returns the inclusive range of raw key lengths (in bytes) accepted by
    /// [`Self::add_wrapping_key`] for this service's mode (software vs. hardware inline
    /// encryption).
    fn raw_key_len_bounds(&self) -> RangeInclusive<usize> {
        if self.inline_crypto_proxy.is_some() {
            FSCRYPT_MIN_KEY_SIZE..=MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE
        } else {
            FSCRYPT_MIN_KEY_SIZE..=FSCRYPT_MAX_RAW_KEY_SIZE
        }
    }

    /// Validates that `len` is within [`Self::raw_key_len_bounds`], returning `EINVAL` otherwise.
    fn validate_raw_key_len(&self, len: usize) -> Result<(), Errno> {
        if !self.raw_key_len_bounds().contains(&len) {
            return error!(EINVAL);
        }
        Ok(())
    }

    /// Returns true if `key` is registered as an active user wrapping key with the service.
    pub fn contains_key(&self, key: EncryptionKeyId) -> bool {
        self.inner.lock().user_keys.contains_key(&key)
    }

    /// Returns this wrapping key's per-key generation if currently present, or `None` if absent.
    ///
    /// Each insertion of a key into `user_keys` assigns a fresh generation to that key only.
    /// Attaching/detaching additional users while the key stays present, or adding/removing
    /// unrelated keys on the same service, leaves this key's generation unchanged. Comparing
    /// `Some(gen)` snapshots before and after a lookup RPC therefore proves this specific key
    /// remained present throughout the interval without false positives from other keys.
    pub fn key_generation(&self, key: EncryptionKeyId) -> Option<u64> {
        self.inner.lock().user_keys.get(&key).map(|info| info.generation)
    }

    /// Returns the users registered for `key`.
    pub fn get_users_for_key(&self, key: EncryptionKeyId) -> Option<Vec<u32>> {
        self.inner.lock().user_keys.get(&key).map(|x| x.users.iter().copied().collect())
    }

    fn add_software_wrapping_key(
        &self,
        raw_key: &[u8],
        uid: u32,
    ) -> Result<EncryptionKeyId, Errno> {
        let key_identifier = derive_lblk32_wrapping_key_id(raw_key);
        let mut inner = self.inner.lock();
        inner.insert_or_attach_key(key_identifier, uid, || Box::from(raw_key))
    }

    /// Adds the specified wrapping key for user `uid`.
    pub fn add_wrapping_key(&self, raw_key: &[u8], uid: u32) -> Result<EncryptionKeyId, Errno> {
        self.validate_raw_key_len(raw_key.len())?;
        let Some(proxy) = self.inline_crypto_proxy.as_ref() else {
            return self.add_software_wrapping_key(raw_key, uid);
        };
        let derived_secret = map_inline_crypto_result(
            "derive_raw_secret",
            proxy.derive_raw_secret(raw_key, zx::MonotonicInstant::INFINITE),
        )?;
        if !(FSCRYPT_MIN_KEY_SIZE..=FSCRYPT_MAX_RAW_KEY_SIZE).contains(&derived_secret.len()) {
            log::error!(
                secret_len = derived_secret.len();
                "derive_raw_secret returned secret with invalid length"
            );
            return error!(EIO);
        }
        let key_identifier = derive_lblk32_wrapping_key_id(&derived_secret);
        let mut inner_guard = self.inner.lock();
        let inner = &mut *inner_guard;
        if let Some(info) = inner.user_keys.get_mut(&key_identifier) {
            debug_assert!(info.key_token.is_some());
            info.try_attach_user(uid, &mut inner.uid_key_counts)?;
            return Ok(key_identifier);
        }
        // Check quotas before programming a hardware keyslot so quota failures do not
        // invoke `program_key`.
        inner.check_new_key_quota(uid)?;
        let key_token = map_inline_crypto_result(
            "program_key",
            proxy.program_key(raw_key, DATA_UNIT_SIZE, zx::MonotonicInstant::INFINITE),
        )?;
        Ok(inner.insert_new_key(
            key_identifier,
            uid,
            derived_secret.into_boxed_slice(),
            Some(key_token),
        ))
    }

    /// Serves crypt requests.
    pub async fn handle_connection(&self, mut stream: CryptRequestStream) -> Result<(), Error> {
        while let Some(request) = stream.next().await {
            match request {
                Ok(CryptRequest::CreateKey { owner, purpose, responder }) => {
                    match self.create_key(owner, purpose) {
                        Ok((key, unwrapped_key)) => responder.send(Ok((
                            &key.wrapping_key_id,
                            &key.key[..],
                            &unwrapped_key[..],
                        ))),
                        Err(e) => responder.send(Err(e.into_raw())),
                    }
                    .unwrap_or_else(
                        |error| log::error!(error:?; "Failed to send CreateKey response"),
                    );
                }
                Ok(CryptRequest::CreateKeyWithId {
                    owner,
                    wrapping_key_id,
                    object_type,
                    flags,
                    filenames_mode,
                    responder,
                }) => {
                    match self.create_key_with_id(
                        owner,
                        wrapping_key_id,
                        object_type,
                        flags,
                        filenames_mode,
                    ) {
                        Ok((key, unwrapped_key, key_token)) => {
                            responder.send(Ok((&key.into(), &unwrapped_key[..], key_token)))
                        }
                        Err(e) => responder.send(Err(e.into_raw())),
                    }
                    .unwrap_or_else(
                        |error| log::error!(error:?; "Failed to send CreateKeyWithId response"),
                    );
                }
                Ok(CryptRequest::UnwrapKey { owner, wrapped_key, responder }) => {
                    match self.unwrap_key(&wrapped_key, owner) {
                        Ok((unwrapped_key, key_token)) => {
                            responder.send(Ok((&unwrapped_key[..], key_token)))
                        }
                        Err(e) => responder.send(Err(e.into_raw())),
                    }
                    .unwrap_or_else(
                        |error| log::error!(error:?; "Failed to send UnwrapKey response"),
                    );
                }
                Err(error) => {
                    log::error!(error:?; "Error in CryptRequestStream");
                    bail!(error);
                }
            }
        }
        Ok(())
    }

    /// Removes `wrapping_key_id` for user `uid`.
    pub fn forget_wrapping_key(
        &self,
        wrapping_key_id: EncryptionKeyId,
        uid: u32,
    ) -> Result<(), Errno> {
        self.inner.lock().forget_key_for_uid(wrapping_key_id, uid)
    }

    pub fn set_uuid(&self, uuid: [u8; 16]) {
        self.uuid.set(uuid).unwrap();
    }

    fn derive_directory_key(
        &self,
        key: &[u8],
        nonce: &[u8],
        mode: DirectoryKeyMode,
    ) -> Result<Vec<u8>, zx::Status> {
        let uuid = self.uuid.get().ok_or(zx::Status::BAD_STATE)?;
        Ok(match mode {
            DirectoryKeyMode::InoLblk32Cts => {
                fscrypt::to_directory_keys(key, uuid, nonce).to_unwrapped_key()
            }
            DirectoryKeyMode::InoLblk64Cts => fscrypt::to_directory_keys_lblk64(
                key,
                uuid,
                nonce,
                fscrypt::FilenamesMode::Aes256Cts,
            )
            .to_unwrapped_key(),
            DirectoryKeyMode::InoLblk64Hctr2 => fscrypt::to_directory_keys_lblk64(
                key,
                uuid,
                nonce,
                fscrypt::FilenamesMode::Aes256Hctr2,
            )
            .to_unwrapped_key(),
        })
    }

    fn unwrap_directory_key(
        &self,
        wrapped: &FscryptKeyIdentifierAndNonce,
        mode: DirectoryKeyMode,
    ) -> Result<(UnwrappedKey, Option<zx::EventPair>), zx::Status> {
        let inner = self.inner.lock();
        let key_info =
            inner.user_keys.get(&wrapped.key_identifier).ok_or(zx::Status::UNAVAILABLE)?;
        Ok((
            UnwrappedKey::new(self.derive_directory_key(&key_info.key, &wrapped.nonce, mode)?),
            None,
        ))
    }

    fn create_key(
        &self,
        owner: u64,
        purpose: ffxfs::KeyPurpose,
    ) -> Result<(FxfsKey, UnwrappedKey), zx::Status> {
        let (wrapping_key_id, key) = match purpose {
            ffxfs::KeyPurpose::Data => (&self.data_key.0, &self.data_key.1),
            ffxfs::KeyPurpose::Metadata => (&self.metadata_key.0, &self.metadata_key.1),
            _ => return Err(zx::Status::INVALID_ARGS),
        };
        let cipher = get_fxfs_cipher(key);
        let nonce = zero_extended_nonce(owner);

        let (seed, unwrapped) = fxfs_crypto::generate_xts_key(|seed| rand::fill(&mut seed[..]));

        let wrapped = cipher.encrypt(&nonce, &seed[..]).map_err(|error| {
            log::error!(error:?; "Failed to wrap key");
            zx::Status::INTERNAL
        })?;
        debug_assert!(
            wrapped.len() == fxfs_crypto::FXFS_WRAPPED_KEY_SIZE,
            "wrapped key is the wrong length"
        );

        Ok((
            FxfsKey {
                wrapping_key_id: *wrapping_key_id,
                // Unwrap safety: we debug asserted the size is correct above.
                key: wrapped.try_into().unwrap(),
            },
            UnwrappedKey::new(unwrapped.into()),
        ))
    }

    fn create_key_with_id(
        &self,
        owner: u64,
        wrapping_key_id: WrappingKeyId,
        object_type: ObjectType,
        flags: fidl_fuchsia_io::FscryptPolicyFlags,
        filenames_mode: fidl_fuchsia_io::FscryptFilenamesMode,
    ) -> Result<(EncryptionKey, UnwrappedKey, Option<zx::EventPair>), zx::Status> {
        let inner = self.inner.lock();
        let key_info = inner.user_keys.get(&wrapping_key_id).ok_or(zx::Status::UNAVAILABLE)?;
        if flags.has_unknown_bits() {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        if (flags.bits() & MODE_FLAGS_MASK).count_ones() > 1 {
            return Err(zx::Status::INVALID_ARGS);
        }
        if flags.contains(fidl_fuchsia_io::FscryptPolicyFlags::DIRECT_KEY) {
            return Err(zx::Status::NOT_SUPPORTED);
        }
        let mode = FscryptMode::from_flags(flags);
        if mode == FscryptMode::InoLblk64 && u32::try_from(owner).is_err() {
            return Err(zx::Status::INVALID_ARGS);
        }
        let dir_mode = match (mode, filenames_mode) {
            (FscryptMode::InoLblk64, fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts) => {
                DirectoryKeyMode::InoLblk64Cts
            }
            (FscryptMode::InoLblk64, fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2) => {
                // TODO(https://fxbug.dev/375700939): Wire per-directory PAD_* into
                // FscryptInoLblk64Hctr2DirCipher instead of rejecting non-PAD_16 policies here.
                if (flags.bits() & PAD_FLAGS_MASK)
                    != fidl_fuchsia_io::FscryptPolicyFlags::PAD_16.bits()
                {
                    return Err(zx::Status::NOT_SUPPORTED);
                }
                if key_info.key.len() < AES256_KEY_SIZE {
                    return Err(zx::Status::INVALID_ARGS);
                }
                DirectoryKeyMode::InoLblk64Hctr2
            }
            (
                FscryptMode::InoLblk32 | FscryptMode::Standard,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            ) => DirectoryKeyMode::InoLblk32Cts,
            _ => return Err(zx::Status::NOT_SUPPORTED),
        };
        match object_type {
            ObjectType::Directory | ObjectType::Symlink => {
                let mut nonce = [0; 16];
                zx::cprng_draw(&mut nonce);
                let unwrapped_key = self.derive_directory_key(&key_info.key, &nonce, dir_mode)?;
                let encryption_key = match dir_mode {
                    DirectoryKeyMode::InoLblk32Cts => EncryptionKey::FscryptInoLblk32Dir {
                        key_identifier: wrapping_key_id,
                        nonce,
                    },
                    DirectoryKeyMode::InoLblk64Cts => EncryptionKey::FscryptInoLblk64Dir {
                        key_identifier: wrapping_key_id,
                        nonce,
                    },
                    DirectoryKeyMode::InoLblk64Hctr2 => EncryptionKey::FscryptInoLblk64Hctr2Dir {
                        key_identifier: wrapping_key_id,
                        nonce,
                    },
                };
                Ok((encryption_key, UnwrappedKey::new(unwrapped_key), None))
            }
            ObjectType::File => {
                // Only use shared-key inline encryption when an `IV_INO_LBLK_*` policy mode is
                // active AND a hardware keyslot is programmed. Default (`FscryptMode::Standard`)
                // policies use per-file wrapped keys (`WrappedKey::Fxfs`), avoiding cross-file
                // key+DUN reuse.
                if let (Some(key_token), FscryptMode::InoLblk32 | FscryptMode::InoLblk64) =
                    (&key_info.key_token, mode)
                {
                    let dup_token = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
                    let unwrapped_key = derive_file_key(&key_info.key, mode);
                    let encryption_key = match dir_mode {
                        DirectoryKeyMode::InoLblk64Cts => {
                            EncryptionKey::FscryptInoLblk64File { key_identifier: wrapping_key_id }
                        }
                        DirectoryKeyMode::InoLblk64Hctr2 => {
                            EncryptionKey::FscryptInoLblk64Hctr2File {
                                key_identifier: wrapping_key_id,
                            }
                        }
                        DirectoryKeyMode::InoLblk32Cts => {
                            EncryptionKey::FscryptInoLblk32File { key_identifier: wrapping_key_id }
                        }
                    };
                    Ok((encryption_key, UnwrappedKey::new(unwrapped_key), Some(dup_token)))
                } else {
                    // Use a per-file wrapped key (`FxfsCipher`).
                    let cipher = get_fxfs_cipher(&key_info.key);
                    let nonce = zero_extended_nonce(owner);

                    let (seed, unwrapped) =
                        fxfs_crypto::generate_xts_key(|seed| rand::fill(&mut seed[..]));

                    let wrapped = cipher.encrypt(&nonce, &seed[..]).map_err(|error| {
                        log::error!(error:?; "Failed to wrap key");
                        zx::Status::INTERNAL
                    })?;
                    debug_assert!(
                        wrapped.len() == fxfs_crypto::FXFS_WRAPPED_KEY_SIZE,
                        "wrapped key is the wrong length"
                    );

                    Ok((
                        EncryptionKey::Fxfs(FxfsKey {
                            wrapping_key_id,
                            // Unwrap safety: we debug asserted the size is correct above.
                            key: wrapped.try_into().unwrap(),
                        }),
                        UnwrappedKey::new(unwrapped.into()),
                        None,
                    ))
                }
            }
            _ => Err(zx::Status::NOT_SUPPORTED),
        }
    }

    fn unwrap_key(
        &self,
        wrapped_key: &WrappedKey,
        owner: u64,
    ) -> Result<(UnwrappedKey, Option<zx::EventPair>), zx::Status> {
        match wrapped_key {
            WrappedKey::FxfsSingleKey(ffxfs::FxfsKey {
                wrapping_key_id,
                wrapped_key: wrapped_bytes,
            })
            | WrappedKey::Fxfs(ffxfs::FxfsKey { wrapping_key_id, wrapped_key: wrapped_bytes }) => {
                // `WrappedKey::Fxfs` / `FxfsSingleKey` are shared by Fxfs volume keys
                // (`create_key`) and `FscryptMode::Standard` file keys, so `volume_key` takes
                // precedence to keep volume unwrapping available independently of `user_keys`.
                let cipher = if let Some(volume_key) = self.volume_key(wrapping_key_id) {
                    get_fxfs_cipher(volume_key)
                } else {
                    let inner = self.inner.lock();
                    let key_info =
                        inner.user_keys.get(wrapping_key_id).ok_or(zx::Status::UNAVAILABLE)?;
                    get_fxfs_cipher(&key_info.key)
                };
                let nonce = zero_extended_nonce(owner);
                let decrypted = cipher
                    .decrypt(&nonce, &wrapped_bytes[..])
                    .map_err(|_| zx::Status::IO_DATA_INTEGRITY)?;
                let unwrapped = if matches!(wrapped_key, WrappedKey::Fxfs(_)) {
                    let seed: [u8; fxfs_crypto::FXFS_KEY_SIZE] =
                        decrypted.try_into().map_err(|_| zx::Status::IO_DATA_INTEGRITY)?;
                    fxfs_crypto::derive_xts_key(&seed)?.to_vec()
                } else {
                    decrypted
                };
                Ok((UnwrappedKey::new(unwrapped), None))
            }
            WrappedKey::FscryptInoLblk32File(FscryptKeyIdentifier { key_identifier }) => {
                let inner = self.inner.lock();
                let key_info =
                    inner.user_keys.get(key_identifier).ok_or(zx::Status::UNAVAILABLE)?;
                let Some(key_token) = &key_info.key_token else {
                    // The caller is trying to use a hardware wrapped key, but we
                    // don't have access to the wrapping hardware.
                    return Err(zx::Status::UNAVAILABLE);
                };
                let dup_token = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
                Ok((
                    UnwrappedKey::new(derive_file_key(&key_info.key, FscryptMode::InoLblk32)),
                    Some(dup_token),
                ))
            }
            WrappedKey::FscryptInoLblk64File(FscryptKeyIdentifier { key_identifier })
            | WrappedKey::FscryptInoLblk64Hctr2File(FscryptKeyIdentifier { key_identifier }) => {
                let inner = self.inner.lock();
                let key_info =
                    inner.user_keys.get(key_identifier).ok_or(zx::Status::UNAVAILABLE)?;
                let Some(key_token) = &key_info.key_token else {
                    return Err(zx::Status::UNAVAILABLE);
                };
                let dup_token = key_token.duplicate_handle(zx::Rights::SAME_RIGHTS)?;
                Ok((
                    UnwrappedKey::new(derive_file_key(&key_info.key, FscryptMode::InoLblk64)),
                    Some(dup_token),
                ))
            }
            WrappedKey::FscryptInoLblk32Dir(wrapped) => {
                self.unwrap_directory_key(wrapped, DirectoryKeyMode::InoLblk32Cts)
            }
            WrappedKey::FscryptInoLblk64Dir(wrapped) => {
                self.unwrap_directory_key(wrapped, DirectoryKeyMode::InoLblk64Cts)
            }
            WrappedKey::FscryptInoLblk64Hctr2Dir(wrapped) => {
                self.unwrap_directory_key(wrapped, DirectoryKeyMode::InoLblk64Hctr2)
            }
            _ => Err(zx::Status::NOT_SUPPORTED),
        }
    }
}

#[async_trait]
impl Crypt for CryptService {
    async fn create_key(
        &self,
        owner: u64,
        purpose: KeyPurpose,
    ) -> Result<(FxfsKey, UnwrappedKey), zx::Status> {
        self.create_key(owner, purpose.into())
    }

    async fn create_key_with_id(
        &self,
        owner: u64,
        wrapping_key_id: WrappingKeyId,
        object_type: ObjectType,
        flags: fidl_fuchsia_io::FscryptPolicyFlags,
        filenames_mode: fidl_fuchsia_io::FscryptFilenamesMode,
    ) -> Result<(EncryptionKey, UnwrappedKey), zx::Status> {
        let (key, unwrapped_key, _key_token) =
            self.create_key_with_id(owner, wrapping_key_id, object_type, flags, filenames_mode)?;
        Ok((key, unwrapped_key))
    }

    async fn unwrap_key(
        &self,
        wrapped_key: &WrappedKey,
        owner: u64,
    ) -> Result<UnwrappedKey, zx::Status> {
        let (unwrapped_key, _key_token) = self.unwrap_key(wrapped_key, owner)?;
        Ok(unwrapped_key)
    }
}

fn zero_extended_nonce(val: u64) -> Nonce {
    let mut nonce = Nonce::default();
    nonce.as_mut_slice()[..8].copy_from_slice(&val.to_le_bytes());
    nonce
}

fn derive_file_key(key: &[u8], mode: FscryptMode) -> Vec<u8> {
    match mode {
        FscryptMode::InoLblk32 | FscryptMode::Standard => {
            let ino_hash_key: [u8; 16] = fscrypt_hkdf(key, &[], HKDF_CONTEXT_INODE_HASH_KEY);
            ino_hash_key.to_vec()
        }
        FscryptMode::InoLblk64 => Vec::new(),
    }
}

fn get_fxfs_cipher(raw_key: &[u8]) -> Aes256GcmSiv {
    let hk = Hkdf::<sha2::Sha256>::new(None, raw_key);
    let mut wrapping_key = [0u8; AES256_KEY_SIZE];
    hk.expand(FXFS_FSCRYPT_WRAPPING_KEY_INFO.as_bytes(), &mut wrapping_key).unwrap();
    Aes256GcmSiv::new((&wrapping_key).into())
}

fn map_inline_crypto_result<T, E: std::fmt::Debug>(
    op: &str,
    result: Result<Result<T, i32>, E>,
) -> Result<T, Errno> {
    result
        .map_err(|error| {
            log::error!(error:?; "{op} FIDL error");
            errno!(EPIPE)
        })?
        .map_err(|status| {
            let status = zx::Status::err_from_raw(status);
            log::error!(status:?; "{op} failed");
            from_status_like_fdio!(status)
        })
}

fn derive_lblk32_wrapping_key_id(raw_key: &[u8]) -> [u8; FSCRYPT_KEY_IDENTIFIER_SIZE as usize] {
    let hk = Hkdf::<sha2::Sha512>::new(None, raw_key);
    let mut key_identifier = [0u8; FSCRYPT_KEY_IDENTIFIER_SIZE as usize];
    let mut hkdf_info = FSCRYPT_HKDF_NONCE_PREFIX.to_vec();
    hkdf_info.push(HKDF_CONTEXT_KEY_IDENTIFIER);
    hk.expand(&hkdf_info, &mut key_identifier).unwrap();
    key_identifier
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use block_client::RemoteBlockClient;
    use fidl_fuchsia_fxfs::WrappedKey;
    use fidl_fuchsia_hardware_inlineencryption::{DeviceMarker, DeviceRequest};
    use fidl_fuchsia_storage_block::BlockProxy;
    use fxfs_crypto::FindKeyResult;

    use fuchsia_async::LocalExecutor;
    use starnix_uapi::errno;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
    use storage_device::block_device::BlockDevice;
    use storage_device::{Device, InlineCryptoOptions, ReadOptions, WriteOptions};
    use test_vmo_backed_block_server::VmoBackedServer;

    const BLOCK_SIZE: u32 = 4096;
    const BLOCK_COUNT: u64 = 393216;
    const TEST_UUID: [u8; 16] =
        [75, 146, 230, 48, 132, 165, 68, 97, 141, 247, 22, 242, 153, 171, 153, 38];

    #[test]
    fn add_and_forget_wrapping_keys() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);

        // Add the wrapping key for users 0 and 1
        let wrapping_key_id =
            service.add_wrapping_key(&u128::to_le_bytes(1), 0).expect("add wrapping key failed");

        let wrapping_key_id2 =
            service.add_wrapping_key(&u128::to_le_bytes(1), 1).expect("add wrapping key failed");

        assert_eq!(wrapping_key_id2, wrapping_key_id);

        // A user should be able to add the same key multiple times.
        let wrapping_key_id3 =
            service.add_wrapping_key(&u128::to_le_bytes(1), 1).expect("add wrapping key failed");

        assert_eq!(wrapping_key_id3, wrapping_key_id);

        {
            let inner = service.inner.lock();
            assert_eq!(
                inner.user_keys.get(&wrapping_key_id).unwrap().users,
                BTreeSet::from([0, 1])
            );
        }
        assert_eq!(service.get_users_for_key(wrapping_key_id).unwrap(), [0, 1]);

        // User 1 forgets the wrapping key. Since user 0 still has the key added,
        // create_key_with_id should still succeed.
        service.forget_wrapping_key(wrapping_key_id, 1).expect("forget wrapping key failed");
        service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create key with id failed");

        // User 1 cannot forget the same key a second time.
        assert_eq!(
            service.forget_wrapping_key(wrapping_key_id, 1).expect_err(
                "forget wrapping key should fail if the key was already removed by this user"
            ),
            errno!(ENOKEY)
        );
        // Once both users remove the key, create_key_with_id should fail.
        service.forget_wrapping_key(wrapping_key_id, 0).expect("forget wrapping key failed");
        assert_eq!(
            service
                .create_key_with_id(
                    0,
                    EncryptionKeyId::from(u128::to_le_bytes(1)),
                    ObjectType::File,
                    fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                    fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
                )
                .expect_err(
                    "create_key_with_id should fail if the key hasn't been added by the caller"
                ),
            zx::Status::UNAVAILABLE
        );
        service.add_wrapping_key(&u128::to_le_bytes(1), 0).expect("add wrapping key failed");
    }

    #[fuchsia::test]
    async fn test_derive_wrapping_key_id_and_lblk32_derived_keys() {
        const EXPECTED_WRAPPING_KEY_ID: [u8; 16] =
            [40, 205, 90, 253, 77, 129, 133, 220, 222, 25, 208, 200, 136, 101, 239, 101];
        const EXPECTED_CTS_KEY: [u8; 32] = [
            223, 72, 191, 189, 133, 62, 81, 175, 91, 93, 132, 0, 9, 246, 22, 32, 76, 91, 28, 2, 96,
            27, 182, 66, 131, 84, 218, 118, 230, 226, 142, 115,
        ];
        const EXPECTED_INO_HASH_KEY: [u8; 16] =
            [241, 22, 180, 110, 76, 135, 84, 48, 206, 33, 210, 253, 11, 10, 230, 122];

        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );

        let (insecure_inilne_crypto_proxy, server) =
            fidl::endpoints::create_sync_proxy::<DeviceMarker>();
        std::thread::spawn(|| {
            LocalExecutor::default().run_singlethreaded(async move {
                block_server.connect_insecure_inline_encryption_server(server, TEST_UUID).await;
            })
        });

        let service = CryptService::new(&[0; 32], &[1; 32], Some(insecure_inilne_crypto_proxy));
        service.set_uuid(TEST_UUID);
        let wrapping_key_id = service.add_wrapping_key(&[0xdc; 32], 0).unwrap();
        assert_eq!(wrapping_key_id, EXPECTED_WRAPPING_KEY_ID);

        let (_, unwrapped_key, key_token) = service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .unwrap();
        assert!(key_token.is_none());
        let (cts_key, remainder) = unwrapped_key.split_at(EXPECTED_CTS_KEY.len());
        let (ino_hash_key, _dir_hash_key) = remainder.split_at(EXPECTED_INO_HASH_KEY.len());

        assert_eq!(cts_key, &EXPECTED_CTS_KEY);
        assert_eq!(ino_hash_key, &EXPECTED_INO_HASH_KEY);
    }

    #[fuchsia::test]
    async fn test_create_key_with_id_with_lblk32_key() {
        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );

        let block_server_clone = block_server.clone();
        let (insecure_inilne_crypto_proxy, server) =
            fidl::endpoints::create_sync_proxy::<DeviceMarker>();
        std::thread::spawn(|| {
            LocalExecutor::default().run_singlethreaded(async move {
                block_server_clone
                    .connect_insecure_inline_encryption_server(server, TEST_UUID)
                    .await;
            })
        });

        let service = CryptService::new(&[0; 32], &[1; 32], Some(insecure_inilne_crypto_proxy));
        let wrapping_key_id = service.add_wrapping_key(&[0xcd; 32], 0).unwrap();

        let (wrapped_key, unwrapped_key, key_token) = service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key failed");
        assert_matches!(wrapped_key, EncryptionKey::FscryptInoLblk32File { .. });
        let key_token = key_token.expect("expected key_token");

        let mut key = [0xcd; 32];
        for b in &mut key {
            *b = *b >> 4 | *b << 4;
        }
        let expected_ino_hash_key: [u8; 16] = fscrypt_hkdf(&key, &[], HKDF_CONTEXT_INODE_HASH_KEY);
        assert_eq!(unwrapped_key[..16], expected_ino_hash_key);
        // Validate encrypted reads/writes with the key we just programmed.
        let device = BlockDevice::new(
            RemoteBlockClient::new(block_server.clone().connect::<BlockProxy>())
                .await
                .expect("Unable to create block client"),
            false,
        )
        .await
        .unwrap();

        let expected_slot = device.register_key(key_token).await.expect("register_key failed");

        let plaintext: &[u8] = b"This is aligned sensitive data!!";
        let mut buf = device.allocate_buffer(4096).await;
        buf.subslice_mut(..plaintext.len()).copy_from_slice(plaintext);
        device
            .write_with_opts(
                0,
                buf.as_ref(),
                WriteOptions {
                    inline_crypto: InlineCryptoOptions::enabled(expected_slot, 0),
                    ..Default::default()
                },
            )
            .await
            .expect("failed to write data");

        let mut read_buf = device.allocate_buffer(4096).await;

        // Reading without inline crypto should return garbage.
        device
            .read_with_opts(0, read_buf.as_mut(), ReadOptions::default())
            .await
            .expect("Read failed");
        assert_ne!(&read_buf.to_vec()[..plaintext.len()], plaintext);

        // Reading using a different key than the one used for writing should also return garbage.
        let wrapping_key_id_2 = service.add_wrapping_key(&[0xab; 32], 0).unwrap();
        let (_, _, key_token_2) = service
            .create_key_with_id(
                0,
                wrapping_key_id_2,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .unwrap();
        // Before registering key_token_2 with the session, using expected_slot + 1 must fail.
        device
            .read_with_opts(
                0,
                read_buf.as_mut(),
                ReadOptions { inline_crypto: InlineCryptoOptions::enabled(expected_slot + 1, 0) },
            )
            .await
            .expect_err("Read passed unexpectedly with unregistered key slot");

        let slot_2 =
            device.register_key(key_token_2.unwrap()).await.expect("register_key 2 failed");
        device
            .read_with_opts(
                0,
                read_buf.as_mut(),
                ReadOptions { inline_crypto: InlineCryptoOptions::enabled(slot_2, 0) },
            )
            .await
            .expect("Read failed");
        assert_ne!(&read_buf.to_vec()[..plaintext.len()], plaintext);

        // Should not be able to read from an unused key slot.
        device
            .read_with_opts(
                0,
                read_buf.as_mut(),
                ReadOptions { inline_crypto: InlineCryptoOptions::enabled(expected_slot + 2, 0) },
            )
            .await
            .expect_err("Read passed unexpectedly with unused key slot");

        // Reading with the correct key should work.
        device
            .read_with_opts(
                0,
                read_buf.as_mut(),
                ReadOptions { inline_crypto: InlineCryptoOptions::enabled(expected_slot, 0) },
            )
            .await
            .expect("Read failed");
        assert_eq!(&read_buf.to_vec()[..plaintext.len()], plaintext);
    }

    #[fuchsia::test]
    fn unwrap_fxfs_wrapped_key_with_lblk32_key() {
        let block_server = Arc::new(
            VmoBackedServer::new(BLOCK_COUNT, BLOCK_SIZE, &[])
                .expect("Failed to create VmoBackedServer"),
        );
        let (insecure_inilne_crypto_proxy, server) =
            fidl::endpoints::create_sync_proxy::<DeviceMarker>();
        std::thread::spawn(|| {
            LocalExecutor::default().run_singlethreaded(async move {
                block_server.connect_insecure_inline_encryption_server(server, TEST_UUID).await;
            })
        });

        let service = CryptService::new(&[0; 32], &[1; 32], Some(insecure_inilne_crypto_proxy));
        service.set_uuid(TEST_UUID);
        let wrapping_key_id =
            service.add_wrapping_key(&[0xcd; 32], 0).expect("add wrapping key failed");
        let (wrapped_key, expected_unwrapped_key, _) = service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key failed");
        assert_matches!(
            wrapped_key,
            EncryptionKey::FscryptInoLblk32Dir {
                key_identifier,
                ..
            } if key_identifier == wrapping_key_id
        );
        let (unwrapped_key, _) =
            service.unwrap_key(&wrapped_key.into(), 0).expect("create_key failed");
        assert_eq!(*unwrapped_key, *expected_unwrapped_key);
    }

    #[test]
    fn wrap_unwrap_key() {
        let service = CryptService::new(&[0; 32], &[0xcd; 32], None);

        let (fxfs_key, unwrapped_key) =
            service.create_key(0, ffxfs::KeyPurpose::Data).expect("create_key failed");
        assert_eq!(unwrapped_key.len(), fxfs_crypto::FXFS_XTS_KEY_SIZE);
        let (unwrap_result, _) = service
            .unwrap_key(&WrappedKey::Fxfs(fxfs_key.clone().into()), 0)
            .expect("unwrap_key failed");
        assert_eq!(*unwrap_result, *unwrapped_key);

        // Legacy single-key unwrap returns the raw 32-byte seed, which derives to `unwrapped_key`.
        let (raw_seed, token) = service
            .unwrap_key(&WrappedKey::FxfsSingleKey(fxfs_key.into()), 0)
            .expect("unwrap_key single_key failed");
        assert!(token.is_none());
        assert_eq!(raw_seed.len(), fxfs_crypto::FXFS_KEY_SIZE);
        assert_eq!(
            fxfs_crypto::derive_xts_key(raw_seed.as_slice().try_into().unwrap())
                .unwrap()
                .as_slice(),
            unwrapped_key.as_slice()
        );

        // Do it twice to make sure the service can use the same key repeatedly.
        let (fxfs_key, unwrapped_key) =
            service.create_key(1, ffxfs::KeyPurpose::Data).expect("create_key failed");
        let (unwrap_result, _) =
            service.unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 1).expect("unwrap_key failed");
        assert_eq!(*unwrap_result, *unwrapped_key);
    }

    #[test]
    fn wrap_unwrap_key_with_arbitrary_wrapping_key() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);

        let wrapping_key_id =
            service.add_wrapping_key(&[2; 32], 0).expect("add wrapping key failed");

        let (wrapped_key, unwrapped_key, _) = service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key_with_id failed");
        // TODO(https://fxbug.dev/436902004): Switch to lkb32 wrapped key type.
        match wrapped_key {
            EncryptionKey::Fxfs(fxfs_key) => {
                assert_eq!(fxfs_key.wrapping_key_id, wrapping_key_id);
                let (unwrap_result, _) = service
                    .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 0)
                    .expect("unwrap_key failed");
                assert_eq!(*unwrap_result, *unwrapped_key);
            }
            _ => panic!("Found a non-FxfsKey wrapped key"),
        }

        // Do it twice to make sure the service can use the same key repeatedly.
        let (wrapped_key, unwrapped_key, _) = service
            .create_key_with_id(
                1,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key_with_id failed");
        // TODO(https://fxbug.dev/436902004): Switch to lkb32 wrapped key type.
        match wrapped_key {
            EncryptionKey::Fxfs(fxfs_key) => {
                assert_eq!(fxfs_key.wrapping_key_id, wrapping_key_id);
                let (unwrap_result, _) = service
                    .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 1)
                    .expect("unwrap_key failed");
                assert_eq!(*unwrap_result, *unwrapped_key);
            }
            _ => panic!("Found a non-FxfsKey wrapped key"),
        }
    }

    #[test]
    fn create_key_with_wrapping_key_that_does_not_exist() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);

        let wrapping_key_id =
            service.add_wrapping_key(&[2; 32], 0).expect("add wrapping key failed");

        let (wrapped_key, unwrapped_key, _) = service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key_with_id failed");

        // TODO(https://fxbug.dev/436902004): Switch to lkb32 wrapped key type.
        match wrapped_key {
            EncryptionKey::Fxfs(fxfs_key) => {
                assert_eq!(fxfs_key.wrapping_key_id, wrapping_key_id);
                let (unwrap_result, _) = service
                    .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 0)
                    .expect("unwrap_key failed");
                assert_eq!(*unwrap_result, *unwrapped_key);
            }
            _ => panic!("Found a non-FxfsKey wrapped key"),
        }

        service.forget_wrapping_key(wrapping_key_id, 0).unwrap();

        service
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect_err("create_key_with_id should fail if the wrapping key does not exist");
    }

    #[test]
    fn unwrap_key_wrong_key() {
        let service = CryptService::new(&[0; 32], &[0xcd; 32], None);
        let (mut fxfs_key, _) =
            service.create_key(0, ffxfs::KeyPurpose::Data).expect("create_key failed");
        for byte in &mut fxfs_key.key.0 {
            *byte ^= 0xff;
        }
        service
            .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 0)
            .expect_err("unwrap_key should fail");
    }

    #[test]
    fn unwrap_key_wrong_owner() {
        let service = CryptService::new(&[0; 32], &[0xcd; 32], None);

        let (fxfs_key, _) =
            service.create_key(0, ffxfs::KeyPurpose::Data).expect("create_key failed");
        service
            .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 1)
            .expect_err("unwrap_key should fail");
    }

    #[fuchsia::test]
    async fn test_add_wrapping_key_uses_raw_key() {
        let (client, server) = fidl::endpoints::create_sync_proxy::<DeviceMarker>();
        let raw_key_bytes = [0xAB; 32];
        let expected_key = raw_key_bytes.clone();

        std::thread::spawn(move || {
            LocalExecutor::default().run_singlethreaded(async move {
                let mut stream = server.into_stream();
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        DeviceRequest::DeriveRawSecret { wrapped_key, responder } => {
                            let mut derived = wrapped_key.clone();
                            derived[0] ^= 0xFF;
                            responder.send(Ok(&derived)).unwrap();
                        }
                        DeviceRequest::ProgramKey { wrapped_key, responder, .. } => {
                            if wrapped_key == expected_key {
                                let (_server_ep, client_ep) = zx::EventPair::create();
                                responder.send(Ok(client_ep)).unwrap();
                            } else {
                                responder.send(Err(zx::Status::INVALID_ARGS.into_raw())).unwrap();
                            }
                        }
                    }
                }
            })
        });

        let service = CryptService::new(&[0; 32], &[1; 32], Some(client));
        service.set_uuid([0x55; 16]);
        let key_id = service.add_wrapping_key(&raw_key_bytes, 0).expect("add_wrapping_key failed");

        // 1. IV_INO_LBLK_32 returns 16-byte unwrapped key (ino_hash_key) + key_token for files
        //    and 64-byte unwrapped key for directories.
        let (wrapped_lblk32, unwrapped_lblk32, token_lblk32) = service
            .create_key_with_id(
                0,
                key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key failed");
        assert_eq!(unwrapped_lblk32.len(), 16);
        assert!(token_lblk32.is_some());
        let (_, unwrapped_dir32, token_dir32) = service
            .create_key_with_id(
                0,
                key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key dir failed");
        assert_eq!(unwrapped_dir32.len(), 64);
        assert!(token_dir32.is_none());

        // 2. IV_INO_LBLK_64 returns empty unwrapped key + key_token for files and 48-byte unwrapped
        //    key for directories.
        assert!(service.contains_key(key_id));
        let (wrapped_lblk64, unwrapped_lblk64, token_lblk64) = service
            .create_key_with_id(
                0,
                key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key failed");
        assert!(unwrapped_lblk64.is_empty());
        assert!(token_lblk64.is_some());
        let (wrapped_dir64, unwrapped_dir64, token_dir64) = service
            .create_key_with_id(
                0,
                key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key dir failed");
        assert_eq!(unwrapped_dir64.len(), 48);

        // 2b. IV_INO_LBLK_64 + AES-256-HCTR2 returns FscryptInoLblk64Hctr2File and shares the
        //     same unwrap path as FscryptInoLblk64File.
        let (wrapped_hctr2_file, unwrapped_hctr2_file, token_hctr2_file) = service
            .create_key_with_id(
                2,
                key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
            )
            .expect("create hctr2 file key failed");
        assert!(matches!(wrapped_hctr2_file, EncryptionKey::FscryptInoLblk64Hctr2File { .. }));
        assert!(unwrapped_hctr2_file.is_empty());
        assert!(token_hctr2_file.is_some());
        let (reunwrapped_hctr2_file, reunwrapped_token) = service
            .unwrap_key(&WrappedKey::from(wrapped_hctr2_file), 2)
            .expect("unwrap hctr2 file key failed");
        assert!(reunwrapped_hctr2_file.is_empty());
        assert!(reunwrapped_token.is_some());
        assert!(token_dir64.is_none());

        // 3. Standard policy (PAD_16 only, no IV_INO_LBLK_*) uses per-file WrappedKey::Fxfs (64B).
        assert!(service.contains_key(key_id));
        let (wrapped_std, unwrapped_std, token_std) = service
            .create_key_with_id(
                42,
                key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create_key failed");
        assert!(matches!(wrapped_std, EncryptionKey::Fxfs(_)));
        assert_eq!(unwrapped_std.len(), fxfs_crypto::FXFS_XTS_KEY_SIZE);
        assert!(token_std.is_none());

        // 4. Verify all three modes coexist under the same main key and unwrap deterministically.
        let (unwrapped, token) =
            service.unwrap_key(&wrapped_lblk32.into(), 0).expect("unwrap failed");
        assert_eq!(*unwrapped, *unwrapped_lblk32);
        assert!(token.is_some());
        let (unwrapped, token) =
            service.unwrap_key(&wrapped_lblk64.into(), 0).expect("unwrap failed");
        assert!(unwrapped.is_empty());
        assert!(token.is_some());
        let (unwrapped, token) =
            service.unwrap_key(&wrapped_dir64.into(), 0).expect("unwrap failed");
        assert_eq!(*unwrapped, *unwrapped_dir64);
        assert!(token.is_none());
        let (unwrapped, token) =
            service.unwrap_key(&wrapped_std.clone().into(), 42).expect("unwrap failed");
        assert_eq!(*unwrapped, *unwrapped_std);
        assert!(token.is_none());
        if let EncryptionKey::Fxfs(fxfs_key) = wrapped_std {
            let (raw_seed, token) = service
                .unwrap_key(&WrappedKey::FxfsSingleKey(fxfs_key.into()), 42)
                .expect("legacy single-key unwrap failed");
            assert!(token.is_none());
            assert_eq!(raw_seed.len(), fxfs_crypto::FXFS_KEY_SIZE);
            assert_eq!(
                fxfs_crypto::derive_xts_key(raw_seed.as_slice().try_into().unwrap())
                    .unwrap()
                    .as_slice(),
                unwrapped_std.as_slice()
            );
        } else {
            panic!("Expected EncryptionKey::Fxfs");
        }
    }

    #[fuchsia::test]
    async fn test_crypt_trait_create_and_unwrap_key() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        service.set_uuid(TEST_UUID);
        let wrapping_key_id =
            service.add_wrapping_key(&[2; 32], 0).expect("add wrapping key failed");

        let crypt: &dyn Crypt = &service;

        // 1. Fxfs data and metadata keys created via Crypt trait.
        for purpose in [KeyPurpose::Data, KeyPurpose::Metadata] {
            let (fxfs_key, unwrapped_key) =
                crypt.create_key(0, purpose).await.expect("create_key failed");
            let unwrapped = crypt
                .unwrap_key(&WrappedKey::Fxfs(fxfs_key.clone().into()), 0)
                .await
                .expect("unwrap_key failed");
            assert_eq!(*unwrapped, *unwrapped_key);

            // Security invariant: Mismatched owner fails unwrap with IO_DATA_INTEGRITY.
            assert_eq!(
                crypt
                    .unwrap_key(&WrappedKey::Fxfs(fxfs_key.into()), 1)
                    .await
                    .expect_err("unwrap with wrong owner should fail"),
                zx::Status::IO_DATA_INTEGRITY
            );
        }

        // 2. Fscrypt directory key created via Crypt trait.
        let (dir_key, unwrapped_dir) = crypt
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .await
            .expect("create_key_with_id dir failed");
        let unwrapped =
            crypt.unwrap_key(&WrappedKey::from(dir_key), 0).await.expect("unwrap_key dir failed");
        assert_eq!(*unwrapped, *unwrapped_dir);

        // 3. Fscrypt file key created via Crypt trait.
        let (file_key, unwrapped_file) = crypt
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .await
            .expect("create_key_with_id file failed");
        let unwrapped =
            crypt.unwrap_key(&WrappedKey::from(file_key), 0).await.expect("unwrap_key file failed");
        assert_eq!(*unwrapped, *unwrapped_file);
    }

    #[fuchsia::test]
    async fn test_crypt_trait_batch_unwrap_keys() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        service.set_uuid(TEST_UUID);
        let wrapping_key_id =
            service.add_wrapping_key(&[2; 32], 0).expect("add wrapping key failed");

        let crypt: &dyn Crypt = &service;

        let (fxfs_data_key, _) =
            crypt.create_key(0, KeyPurpose::Data).await.expect("create_key data failed");
        let (fxfs_meta_key, _) =
            crypt.create_key(0, KeyPurpose::Metadata).await.expect("create_key metadata failed");
        let (dir_key, _) = crypt
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .await
            .expect("create_key_with_id failed");

        // Key with a non-existent wrapping key ID.
        let missing_key =
            EncryptionKey::FscryptInoLblk32Dir { key_identifier: [0xff; 16], nonce: [0; 16] };

        let keys = vec![
            (1, EncryptionKey::Fxfs(fxfs_data_key)),
            (2, EncryptionKey::Fxfs(fxfs_meta_key)),
            (3, dir_key),
            (4, missing_key),
        ];

        let cipher_set = Arc::new(crypt.unwrap_keys(&keys, 0).await.expect("unwrap_keys failed"));

        // Valid keys resolve to functional ciphers.
        assert!(matches!(cipher_set.find_key(1), FindKeyResult::Key(_)));
        assert!(matches!(cipher_set.find_key(2), FindKeyResult::Key(_)));
        let dir_cipher = match cipher_set.find_key(3) {
            FindKeyResult::Key(c) => c,
            _ => panic!("Expected key 3 to be found"),
        };
        // Invariant: Missing wrapping key resolves to Unavailable rather than failing the batch.
        assert!(matches!(cipher_set.find_key(4), FindKeyResult::Unavailable));
        // Invariant: Unqueried key resolves to NotFound.
        assert!(matches!(cipher_set.find_key(5), FindKeyResult::NotFound));

        // Verify the directory cipher is functional.
        let mut filename = b"test_filename".to_vec();
        dir_cipher.encrypt_filename(100, &mut filename).expect("encrypt filename failed");
        assert_ne!(&filename, b"test_filename");
        dir_cipher.decrypt_filename(100, &mut filename).expect("decrypt filename failed");
        assert_eq!(&filename, b"test_filename");
    }

    #[fuchsia::test]
    async fn test_crypt_trait_forgotten_key_lifecycle() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        service.set_uuid(TEST_UUID);
        let wrapping_key_id =
            service.add_wrapping_key(&[2; 32], 0).expect("add wrapping key failed");

        let crypt: &dyn Crypt = &service;

        let (dir_key, unwrapped_dir) = crypt
            .create_key_with_id(
                0,
                wrapping_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .await
            .expect("create_key_with_id failed");

        let unwrapped = crypt
            .unwrap_key(&WrappedKey::from(dir_key.clone()), 0)
            .await
            .expect("unwrap_key before forget should succeed");
        assert_eq!(*unwrapped, *unwrapped_dir);

        // Invariant: Forgetting the wrapping key locks it. Subsequent unwrapping through the trait
        // must fail with UNAVAILABLE.
        service.forget_wrapping_key(wrapping_key_id, 0).expect("forget wrapping key failed");

        assert_eq!(
            crypt
                .unwrap_key(&WrappedKey::from(dir_key), 0)
                .await
                .expect_err("unwrap_key after forget should fail"),
            zx::Status::UNAVAILABLE
        );
    }

    struct MockInlineCryptoServer {
        proxy: DeviceSynchronousProxy,
        derive_calls: Arc<AtomicUsize>,
        program_calls: Arc<AtomicUsize>,
        derive_rendezvous: Arc<AtomicUsize>,
        derive_raw_secret_status: Arc<AtomicI32>,
        program_key_status: Arc<AtomicI32>,
        thread: std::thread::JoinHandle<()>,
    }

    impl MockInlineCryptoServer {
        fn spawn<F>(derive_secret: F) -> Self
        where
            F: Fn(&[u8]) -> Vec<u8> + Send + 'static,
        {
            let (proxy, server) = fidl::endpoints::create_sync_proxy::<DeviceMarker>();
            let derive_calls = Arc::new(AtomicUsize::new(0));
            let program_calls = Arc::new(AtomicUsize::new(0));
            let derive_rendezvous = Arc::new(AtomicUsize::new(1));
            let derive_raw_secret_status = Arc::new(AtomicI32::new(0));
            let program_key_status = Arc::new(AtomicI32::new(0));
            let derive_calls_server = Arc::clone(&derive_calls);
            let program_calls_server = Arc::clone(&program_calls);
            let derive_rendezvous_server = Arc::clone(&derive_rendezvous);
            let derive_raw_secret_status_server = Arc::clone(&derive_raw_secret_status);
            let program_key_status_server = Arc::clone(&program_key_status);

            let thread = std::thread::spawn(move || {
                LocalExecutor::default().run_singlethreaded(async move {
                    let mut stream = server.into_stream();
                    let mut pending_derives = Vec::new();
                    while let Some(Ok(request)) = stream.next().await {
                        match request {
                            DeviceRequest::DeriveRawSecret { wrapped_key, responder } => {
                                derive_calls_server.fetch_add(1, Ordering::SeqCst);
                                let status = derive_raw_secret_status_server.load(Ordering::SeqCst);
                                if status != 0 {
                                    responder.send(Err(status)).unwrap();
                                    continue;
                                }
                                let batch_size =
                                    derive_rendezvous_server.load(Ordering::SeqCst).max(1);
                                let derived = derive_secret(&wrapped_key);
                                pending_derives.push((derived, responder));
                                if pending_derives.len() >= batch_size {
                                    for (secret, resp) in pending_derives.drain(..) {
                                        resp.send(Ok(&secret)).unwrap();
                                    }
                                }
                            }
                            DeviceRequest::ProgramKey { responder, .. } => {
                                program_calls_server.fetch_add(1, Ordering::SeqCst);
                                let status = program_key_status_server.load(Ordering::SeqCst);
                                if status == 0 {
                                    let (_server_ep, client_ep) = zx::EventPair::create();
                                    responder.send(Ok(client_ep)).unwrap();
                                } else {
                                    responder.send(Err(status)).unwrap();
                                }
                            }
                        }
                    }
                });
            });

            Self {
                proxy,
                derive_calls,
                program_calls,
                derive_rendezvous,
                derive_raw_secret_status,
                program_key_status,
                thread,
            }
        }
    }

    fn make_unique_key(id: u64, len: usize) -> Vec<u8> {
        let mut key = vec![0x5a; len];
        let bytes = id.to_le_bytes();
        let copy_len = bytes.len().min(len);
        key[..copy_len].copy_from_slice(&bytes[..copy_len]);
        key
    }

    #[test]
    fn test_add_wrapping_key_software_size_bounds() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        assert_eq!(service.raw_key_len_bounds(), FSCRYPT_MIN_KEY_SIZE..=FSCRYPT_MAX_RAW_KEY_SIZE);

        for invalid_len in [0, 1, FSCRYPT_MIN_KEY_SIZE - 1, FSCRYPT_MAX_RAW_KEY_SIZE + 1, 128, 4096]
        {
            assert_eq!(
                service.validate_raw_key_len(invalid_len),
                Err(errno!(EINVAL)),
                "expected validate_raw_key_len EINVAL for software length {invalid_len}"
            );
            let key = vec![0x42; invalid_len];
            assert_eq!(
                service.add_wrapping_key(&key, 1000),
                Err(errno!(EINVAL)),
                "expected EINVAL for software key length {invalid_len}"
            );
        }
        {
            let inner = service.inner.lock();
            assert!(inner.user_keys.is_empty());
            assert!(inner.uid_key_counts.is_empty());
        }

        // Boundary lengths (16, 32, 64) must all succeed in software mode.
        for (i, valid_len) in
            [FSCRYPT_MIN_KEY_SIZE, 32, FSCRYPT_MAX_RAW_KEY_SIZE].into_iter().enumerate()
        {
            assert_eq!(service.validate_raw_key_len(valid_len), Ok(()));
            let key = make_unique_key(i as u64 + 1, valid_len);
            let key_id = service
                .add_wrapping_key(&key, 1000)
                .expect("valid software key length should succeed");
            assert!(service.contains_key(key_id));
        }
        {
            let inner = service.inner.lock();
            assert_eq!(inner.user_keys.len(), 3);
            assert_eq!(inner.uid_key_counts.get(&1000), Some(&3));
        }
    }

    #[test]
    fn test_add_wrapping_key_inline_crypto_size_bounds() {
        let mock = MockInlineCryptoServer::spawn(|wrapped_key| {
            // Simulate hardware deriving a 32-byte raw secret from the wrapped key.
            let mut derived = [0u8; 32];
            let n = wrapped_key.len().min(32);
            derived[..n].copy_from_slice(&wrapped_key[..n]);
            derived[31] ^= (wrapped_key.len() & 0xff) as u8;
            derived[30] ^= ((wrapped_key.len() >> 8) & 0xff) as u8;
            derived.to_vec()
        });

        let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
        assert_eq!(
            service.raw_key_len_bounds(),
            FSCRYPT_MIN_KEY_SIZE..=MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE
        );

        // Undersized and oversized wrapped keys must be rejected BEFORE calling inline_crypto_proxy.
        for invalid_len in [
            0,
            1,
            FSCRYPT_MIN_KEY_SIZE - 1,
            MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE + 1,
            MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE * 2,
        ] {
            assert_eq!(
                service.validate_raw_key_len(invalid_len),
                Err(errno!(EINVAL)),
                "expected validate_raw_key_len EINVAL for inline-crypto length {invalid_len}"
            );
            let key = vec![0xab; invalid_len];
            assert_eq!(
                service.add_wrapping_key(&key, 0),
                Err(errno!(EINVAL)),
                "expected EINVAL for inline-crypto wrapped key length {invalid_len}"
            );
        }
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 0);

        // Typical and boundary hardware-wrapped key sizes (including 68B, 96B, and max 4096B)
        // succeed when the device derives a valid 32-byte raw secret.
        let valid_lens = [FSCRYPT_MIN_KEY_SIZE, 32, 64, 68, 96, MAX_INLINE_CRYPTO_WRAPPED_KEY_SIZE];
        for (i, len) in valid_lens.into_iter().enumerate() {
            assert_eq!(service.validate_raw_key_len(len), Ok(()));
            let key = make_unique_key(i as u64 + 10, len);
            let key_id = service
                .add_wrapping_key(&key, 0)
                .expect("valid inline-crypto wrapped key should succeed");
            assert!(service.contains_key(key_id));
        }
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), valid_lens.len());
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), valid_lens.len());
        {
            let inner = service.inner.lock();
            assert_eq!(inner.uid_key_counts.get(&0), Some(&valid_lens.len()));
        }

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_add_wrapping_key_inline_crypto_derived_secret_bounds() {
        for bad_secret_len in [0, FSCRYPT_MIN_KEY_SIZE - 1, FSCRYPT_MAX_RAW_KEY_SIZE + 1] {
            let mock = MockInlineCryptoServer::spawn(move |_| vec![0xee; bad_secret_len]);

            let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
            assert_eq!(
                service.add_wrapping_key(&[0xaa; 32], 0),
                Err(errno!(EIO)),
                "expected EIO for invalid derived secret length {bad_secret_len}"
            );
            assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 1);
            assert_eq!(mock.program_calls.load(Ordering::SeqCst), 0);
            {
                let inner = service.inner.lock();
                assert!(inner.user_keys.is_empty());
                assert!(inner.uid_key_counts.is_empty());
            }

            drop(service);
            mock.thread.join().unwrap();
        }

        for (i, valid_secret_len) in
            [FSCRYPT_MIN_KEY_SIZE, FSCRYPT_MAX_RAW_KEY_SIZE].into_iter().enumerate()
        {
            let derived_secret = make_unique_key(i as u64 + 20, valid_secret_len);
            let expected_key_id = derive_lblk32_wrapping_key_id(&derived_secret);
            let mock = MockInlineCryptoServer::spawn(move |_| derived_secret.clone());

            let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
            assert_eq!(
                service.add_wrapping_key(&[0xaa; 32], 1000),
                Ok(expected_key_id),
                "expected valid derived secret length {valid_secret_len} to succeed"
            );
            assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 1);
            assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
            assert!(service.contains_key(expected_key_id));
            assert_eq!(service.get_users_for_key(expected_key_id), Some(vec![1000]));

            drop(service);
            mock.thread.join().unwrap();
        }
    }

    #[test]
    fn test_add_wrapping_key_inline_crypto_derive_raw_secret_error_does_not_program_key() {
        let derived_secret = [0x55u8; 32];
        let expected_key_id = derive_lblk32_wrapping_key_id(&derived_secret);
        let mock = MockInlineCryptoServer::spawn(move |_| derived_secret.to_vec());
        mock.derive_raw_secret_status.store(zx::Status::NO_RESOURCES.into_raw(), Ordering::SeqCst);

        let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
        let wrapped_key = make_unique_key(8, 68);

        assert_eq!(
            service.add_wrapping_key(&wrapped_key, 1000),
            Err(errno!(ENOMEM)),
            "derive_raw_secret ZX_ERR_NO_RESOURCES must map to ENOMEM"
        );
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 0);
        assert!(service.inner.lock().user_keys.is_empty());

        mock.derive_raw_secret_status.store(zx::Status::INVALID_ARGS.into_raw(), Ordering::SeqCst);
        assert_eq!(
            service.add_wrapping_key(&wrapped_key, 1000),
            Err(errno!(EINVAL)),
            "derive_raw_secret ZX_ERR_INVALID_ARGS must map to EINVAL"
        );
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 2);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 0);
        assert!(service.inner.lock().user_keys.is_empty());

        // Once derive_raw_secret succeeds, the same key can be added normally.
        mock.derive_raw_secret_status.store(0, Ordering::SeqCst);
        assert_eq!(service.add_wrapping_key(&wrapped_key, 1000), Ok(expected_key_id));
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 3);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
        assert!(service.contains_key(expected_key_id));
        assert_eq!(service.get_users_for_key(expected_key_id), Some(vec![1000]));

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_add_wrapping_key_inline_crypto_program_key_error_does_not_retain_key() {
        let derived_secret = [0x44u8; 32];
        let expected_key_id = derive_lblk32_wrapping_key_id(&derived_secret);
        let mock = MockInlineCryptoServer::spawn(move |_| derived_secret.to_vec());
        mock.program_key_status.store(zx::Status::NO_RESOURCES.into_raw(), Ordering::SeqCst);

        let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
        let wrapped_key = make_unique_key(7, 68);

        assert_eq!(
            service.add_wrapping_key(&wrapped_key, 1000),
            Err(errno!(ENOMEM)),
            "program_key ZX_ERR_NO_RESOURCES must map to ENOMEM"
        );
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
        assert!(!service.contains_key(expected_key_id));
        assert_eq!(service.get_users_for_key(expected_key_id), None);
        {
            let inner = service.inner.lock();
            assert!(!inner.user_keys.contains_key(&expected_key_id));
            assert!(inner.uid_key_counts.is_empty());
        }

        mock.program_key_status.store(zx::Status::INVALID_ARGS.into_raw(), Ordering::SeqCst);
        assert_eq!(
            service.add_wrapping_key(&wrapped_key, 1000),
            Err(errno!(EINVAL)),
            "program_key ZX_ERR_INVALID_ARGS must map to EINVAL"
        );
        {
            let inner = service.inner.lock();
            assert!(!inner.user_keys.contains_key(&expected_key_id));
            assert!(inner.uid_key_counts.is_empty());
        }

        // Once program_key succeeds, the same key can be added normally.
        mock.program_key_status.store(0, Ordering::SeqCst);
        assert_eq!(service.add_wrapping_key(&wrapped_key, 1000), Ok(expected_key_id));
        assert!(service.contains_key(expected_key_id));
        assert_eq!(service.get_users_for_key(expected_key_id), Some(vec![1000]));
        {
            let inner = service.inner.lock();
            assert_eq!(inner.user_keys.len(), 1);
            assert_eq!(inner.uid_key_counts.get(&1000), Some(&1));
        }

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_per_uid_key_count_quota_and_reclamation() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        let uid_a = 1000;
        let uid_b = 1001;

        // Even max-sized (64-byte) keys can fill up to MAX_KEYS_PER_UID (200).
        let mut key_ids = Vec::with_capacity(MAX_KEYS_PER_UID);
        for i in 0..MAX_KEYS_PER_UID {
            let key = make_unique_key(i as u64, FSCRYPT_MAX_RAW_KEY_SIZE);
            let key_id = service
                .add_wrapping_key(&key, uid_a)
                .expect("adding key within per-UID count quota should succeed");
            key_ids.push(key_id);
        }

        // Next distinct key for uid_a must fail with EDQUOT.
        let extra_key = make_unique_key(MAX_KEYS_PER_UID as u64, FSCRYPT_MIN_KEY_SIZE);
        assert_eq!(service.add_wrapping_key(&extra_key, uid_a), Err(errno!(EDQUOT)));

        // Re-adding an existing key for uid_a succeeds idempotently even at full quota.
        let first_key = make_unique_key(0, FSCRYPT_MAX_RAW_KEY_SIZE);
        assert_eq!(service.add_wrapping_key(&first_key, uid_a), Ok(key_ids[0]));
        {
            let inner = service.inner.lock();
            assert_eq!(inner.uid_key_counts.get(&uid_a), Some(&MAX_KEYS_PER_UID));
        }

        // Distinct UID quota is isolated from uid_a.
        let uid_b_key = make_unique_key(10_000, FSCRYPT_MIN_KEY_SIZE);
        let uid_b_key_id = service
            .add_wrapping_key(&uid_b_key, uid_b)
            .expect("distinct UID must not be blocked by uid_a quota");
        assert_eq!(
            service.add_wrapping_key(&first_key, uid_b),
            Ok(key_ids[0]),
            "distinct UID can also reference a key already held by uid_a"
        );

        // Forgetting one key for uid_a reclaims its slot so a new key can be added.
        service.forget_wrapping_key(key_ids[0], uid_a).expect("forget key for uid_a");
        {
            let inner = service.inner.lock();
            assert_eq!(inner.uid_key_counts.get(&uid_a), Some(&(MAX_KEYS_PER_UID - 1)));
        }
        let extra_key_id = service
            .add_wrapping_key(&extra_key, uid_a)
            .expect("adding key after reclaiming quota should succeed");
        let another_key = make_unique_key(MAX_KEYS_PER_UID as u64 + 1, FSCRYPT_MIN_KEY_SIZE);
        assert_eq!(service.add_wrapping_key(&another_key, uid_a), Err(errno!(EDQUOT)));

        // Forgetting all keys for uid_a removes uid_a's usage tracking entry completely.
        for key_id in key_ids.into_iter().skip(1).chain(std::iter::once(extra_key_id)) {
            service.forget_wrapping_key(key_id, uid_a).expect("forget remaining key for uid_a");
        }
        {
            let inner = service.inner.lock();
            assert!(!inner.uid_key_counts.contains_key(&uid_a));
            assert_eq!(inner.uid_key_counts.get(&uid_b), Some(&2));
            assert_eq!(inner.user_keys.len(), 2);
            assert!(inner.user_keys.contains_key(&uid_b_key_id));
        }
    }

    #[test]
    fn test_shared_key_quota_and_max_users_per_key() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        let shared_key = [0x33u8; 32];

        let expected_id =
            service.add_wrapping_key(&shared_key, 0).expect("add shared key for uid 0");
        for uid in 1..MAX_USERS_PER_KEY as u32 {
            let id = service
                .add_wrapping_key(&shared_key, uid)
                .expect("adding shared key within MAX_USERS_PER_KEY should succeed");
            assert_eq!(id, expected_id);
        }

        // Re-adding for an already-attached UID succeeds idempotently without duplicating users.
        assert_eq!(service.add_wrapping_key(&shared_key, 0), Ok(expected_id));
        {
            let inner = service.inner.lock();
            assert_eq!(inner.user_keys.len(), 1);
            assert_eq!(inner.user_keys.get(&expected_id).unwrap().users.len(), MAX_USERS_PER_KEY);
            assert_eq!(inner.uid_key_counts.get(&0), Some(&1));
        }

        // Next distinct UID exceeds MAX_USERS_PER_KEY and fails with EDQUOT without charging quota.
        let overflow_uid = MAX_USERS_PER_KEY as u32;
        assert_eq!(service.add_wrapping_key(&shared_key, overflow_uid), Err(errno!(EDQUOT)));
        {
            let inner = service.inner.lock();
            assert!(!inner.uid_key_counts.contains_key(&overflow_uid));
        }

        // Forgetting for uid 0 frees a user slot and cleans up uid 0's usage entry.
        service.forget_wrapping_key(expected_id, 0).expect("forget shared key for uid 0");
        {
            let inner = service.inner.lock();
            assert!(!inner.uid_key_counts.contains_key(&0));
            assert_eq!(inner.user_keys.len(), 1);
        }
        assert_eq!(service.add_wrapping_key(&shared_key, overflow_uid), Ok(expected_id));

        // Forgetting for all remaining users removes the key and clears all usage entries.
        for uid in 1..=overflow_uid {
            service.forget_wrapping_key(expected_id, uid).expect("forget shared key");
        }
        assert!(!service.contains_key(expected_id));
        {
            let inner = service.inner.lock();
            assert!(inner.user_keys.is_empty());
            assert!(inner.uid_key_counts.is_empty());
        }
    }

    #[test]
    fn test_inline_crypto_quota_and_readd_avoid_extra_program_key() {
        let mock = MockInlineCryptoServer::spawn(|wrapped_key| wrapped_key[..32].to_vec());

        let service = CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy));
        let key0 = make_unique_key(0, 68);
        let key0_id = service.add_wrapping_key(&key0, 0).expect("first inline key add");
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);

        // Idempotent re-add by same UID and sharing by another UID reuse the programmed slot.
        assert_eq!(service.add_wrapping_key(&key0, 0), Ok(key0_id));
        assert_eq!(service.add_wrapping_key(&key0, 1), Ok(key0_id));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.get_users_for_key(key0_id), Some(vec![0, 1]));

        // Fill UID 0's key count quota (MAX_KEYS_PER_UID = 200).
        for i in 1..MAX_KEYS_PER_UID {
            let key = make_unique_key(i as u64, 68);
            service.add_wrapping_key(&key, 0).expect("inline key within UID quota should succeed");
        }
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), MAX_KEYS_PER_UID);

        // Exceeding quota must return EDQUOT WITHOUT calling program_key.
        let overflow_key = make_unique_key(MAX_KEYS_PER_UID as u64, 68);
        assert_eq!(service.add_wrapping_key(&overflow_key, 0), Err(errno!(EDQUOT)));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), MAX_KEYS_PER_UID);

        // Fast-path EDQUOT: UID 0 at full quota fails with EDQUOT when attaching to an
        // already-programmed key held by UID 1 without calling program_key or attaching UID 0.
        let uid1_only_key = make_unique_key(MAX_KEYS_PER_UID as u64 + 1, 68);
        let uid1_only_key_id = service
            .add_wrapping_key(&uid1_only_key, 1)
            .expect("UID 1 inline key add should succeed");
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), MAX_KEYS_PER_UID + 1);
        assert_eq!(service.add_wrapping_key(&uid1_only_key, 0), Err(errno!(EDQUOT)));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), MAX_KEYS_PER_UID + 1);
        assert_eq!(service.get_users_for_key(uid1_only_key_id), Some(vec![1]));

        // Re-adding an already-present key at full quota still succeeds without calling program_key.
        assert_eq!(service.add_wrapping_key(&key0, 0), Ok(key0_id));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), MAX_KEYS_PER_UID + 1);

        // Fast-path MAX_USERS_PER_KEY: attaching up to MAX_USERS_PER_KEY distinct UIDs to an
        // inline-crypto key reuses the programmed slot without extra `program_key` calls, and
        // the next UID fails with EDQUOT without calling `program_key` or attaching.
        let shared_inline_key = make_unique_key(MAX_KEYS_PER_UID as u64 + 2, 68);
        let shared_inline_key_id = service
            .add_wrapping_key(&shared_inline_key, 1)
            .expect("initial shared inline key add should succeed");
        let programs_after_shared_add = mock.program_calls.load(Ordering::SeqCst);
        assert_eq!(programs_after_shared_add, MAX_KEYS_PER_UID + 2);
        for uid in 2..=(MAX_USERS_PER_KEY as u32) {
            assert_eq!(
                service.add_wrapping_key(&shared_inline_key, uid),
                Ok(shared_inline_key_id),
                "attaching uid {uid} within MAX_USERS_PER_KEY must reuse programmed slot"
            );
        }
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), programs_after_shared_add);
        let overflow_user = MAX_USERS_PER_KEY as u32 + 1;
        assert_eq!(
            service.add_wrapping_key(&shared_inline_key, overflow_user),
            Err(errno!(EDQUOT))
        );
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), programs_after_shared_add);
        assert_eq!(
            service.get_users_for_key(shared_inline_key_id).unwrap().len(),
            MAX_USERS_PER_KEY
        );
        assert!(!service.inner.lock().uid_key_counts.contains_key(&overflow_user));

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_inline_crypto_concurrent_add_wrapping_key_programs_once() {
        // 1. Two concurrent `add_wrapping_key` calls for the same key must invoke `program_key`
        //    only once.
        let mock = MockInlineCryptoServer::spawn(|wrapped_key| wrapped_key[..32].to_vec());
        mock.derive_rendezvous.store(2, Ordering::SeqCst);

        let service = Arc::new(CryptService::new(&[0; 32], &[1; 32], Some(mock.proxy)));
        let shared_key = Arc::new(make_unique_key(42, 68));

        let s1 = Arc::clone(&service);
        let k1 = Arc::clone(&shared_key);
        let t1 = std::thread::spawn(move || s1.add_wrapping_key(&k1, 10));

        let s2 = Arc::clone(&service);
        let k2 = Arc::clone(&shared_key);
        let t2 = std::thread::spawn(move || s2.add_wrapping_key(&k2, 20));

        let id1 = t1.join().unwrap().expect("thread 1 add_wrapping_key failed");
        let id2 = t2.join().unwrap().expect("thread 2 add_wrapping_key failed");
        assert_eq!(id1, id2);
        assert_eq!(mock.derive_calls.load(Ordering::SeqCst), 2);
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
        assert_eq!(service.get_users_for_key(id1), Some(vec![10, 20]));

        // 2. Two concurrent `add_wrapping_key` calls for distinct keys when only 1 quota slot
        //    remains for a UID must program at most 1 hardware keyslot and return EDQUOT for the
        //    other call.
        mock.derive_rendezvous.store(1, Ordering::SeqCst);
        let uid = 30;
        for i in 0..(MAX_KEYS_PER_UID - 1) {
            let key = make_unique_key(1000 + i as u64, 68);
            service.add_wrapping_key(&key, uid).expect("fill up to MAX_KEYS_PER_UID - 1");
        }
        let programmed_before = mock.program_calls.load(Ordering::SeqCst);

        mock.derive_rendezvous.store(2, Ordering::SeqCst);
        let s1 = Arc::clone(&service);
        let t1 = std::thread::spawn(move || {
            let key = make_unique_key(2001, 68);
            s1.add_wrapping_key(&key, uid)
        });
        let s2 = Arc::clone(&service);
        let t2 = std::thread::spawn(move || {
            let key = make_unique_key(2002, 68);
            s2.add_wrapping_key(&key, uid)
        });

        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_eq!(
            [r1.is_ok(), r2.is_ok()].into_iter().filter(|ok| *ok).count(),
            1,
            "exactly one concurrent add at quota boundary should succeed: r1={r1:?}, r2={r2:?}"
        );
        assert_eq!(
            [r1, r2].into_iter().filter(|r| *r == Err(errno!(EDQUOT))).count(),
            1,
            "the losing concurrent add at quota boundary must fail with EDQUOT"
        );
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), programmed_before + 1);

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_forgetting_volume_key_revokes_fscrypt_usage_but_keeps_volume_alive() {
        let metadata_key = [0x11u8; 32];
        let data_key = [0x22u8; 32];
        let metadata_key_id = derive_lblk32_wrapping_key_id(&metadata_key);
        let data_key_id = derive_lblk32_wrapping_key_id(&data_key);
        let mock = MockInlineCryptoServer::spawn(move |wrapped_key| {
            if wrapped_key[0] == 0x88 { metadata_key.to_vec() } else { data_key.to_vec() }
        });

        let service = CryptService::new(&metadata_key, &data_key, Some(mock.proxy));
        service.set_uuid(TEST_UUID);

        // Before any user adds a key, volume keys are not exposed as active fscrypt user keys,
        // forgetting an unattached volume key returns ENOKEY, and Fxfs volume ops work normally.
        assert!(service.inner.lock().user_keys.is_empty());
        for volume_key_id in [metadata_key_id, data_key_id] {
            assert!(!service.contains_key(volume_key_id));
            assert_eq!(service.get_users_for_key(volume_key_id), None);
            assert_eq!(service.forget_wrapping_key(volume_key_id, 1000), Err(errno!(ENOKEY)));
            assert_eq!(
                service
                    .create_key_with_id(
                        0,
                        volume_key_id,
                        ObjectType::File,
                        fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                        fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
                    )
                    .unwrap_err(),
                zx::Status::UNAVAILABLE
            );
        }
        let (vol_meta_key, vol_meta_unwrapped) = service
            .create_key(0, ffxfs::KeyPurpose::Metadata)
            .expect("volume metadata create_key failed");
        let (vol_meta_check, _) = service
            .unwrap_key(&WrappedKey::Fxfs(vol_meta_key.clone().into()), 0)
            .expect("volume metadata unwrap_key failed");
        assert_eq!(*vol_meta_check, *vol_meta_unwrapped);
        let (vol_fxfs_key, vol_unwrapped) =
            service.create_key(0, ffxfs::KeyPurpose::Data).expect("volume create_key failed");
        let (vol_unwrapped_check, _) = service
            .unwrap_key(&WrappedKey::Fxfs(vol_fxfs_key.clone().into()), 0)
            .expect("volume unwrap_key failed");
        assert_eq!(*vol_unwrapped_check, *vol_unwrapped);

        // Adding colliding user keys for both `data_key` (two UIDs) and `metadata_key` enables
        // fscrypt use.
        let data_wrapped_key = [0x99u8; 68];
        let meta_wrapped_key = [0x88u8; 68];
        assert_eq!(service.add_wrapping_key(&data_wrapped_key, 1000), Ok(data_key_id));
        assert_eq!(service.add_wrapping_key(&data_wrapped_key, 2000), Ok(data_key_id));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 1);
        assert!(service.contains_key(data_key_id));
        assert_eq!(service.get_users_for_key(data_key_id), Some(vec![1000, 2000]));
        assert!(service.inner.lock().user_keys.get(&data_key_id).unwrap().key_token.is_some());

        assert_eq!(service.add_wrapping_key(&meta_wrapped_key, 1000), Ok(metadata_key_id));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 2);
        assert!(service.contains_key(metadata_key_id));
        let (meta_file_key, _, meta_token) = service
            .create_key_with_id(
                0,
                metadata_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create lblk32 file key with colliding metadata_key failed");
        assert!(meta_token.is_some());

        let (file32_key, _, token32) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create lblk32 file key failed");
        assert!(token32.is_some());
        let (file64_key, _, token64) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create lblk64 file key failed");
        assert!(token64.is_some());
        let (dir32_key, _, _) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create lblk32 dir key failed");
        let (dir64_key, _, _) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::Directory,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("create lblk64 dir key failed");

        // When one UID forgets a shared colliding volume key, `key_token` and fscrypt operations
        // remain active while the other UID is still attached.
        service.forget_wrapping_key(data_key_id, 1000).expect("forget colliding key for uid 1000");
        assert!(service.contains_key(data_key_id));
        assert_eq!(service.get_users_for_key(data_key_id), Some(vec![2000]));
        {
            let inner = service.inner.lock();
            assert!(inner.user_keys.get(&data_key_id).unwrap().key_token.is_some());
            assert_eq!(inner.user_keys.len(), 2);
            assert_eq!(inner.uid_key_counts.get(&1000), Some(&1));
            assert_eq!(inner.uid_key_counts.get(&2000), Some(&1));
        }
        let (_, _, still_active_token) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("fscrypt create_key_with_id must stay active while uid 2000 remains");
        assert!(still_active_token.is_some());
        let (_, unwrapped_token) = service
            .unwrap_key(&file32_key.clone().into(), 0)
            .expect("fscrypt unwrap_key must stay active while uid 2000 remains");
        assert!(unwrapped_token.is_some());

        // Forgetting the last UID removes the user-key entry and revokes all fscrypt operations,
        // while keeping the underlying volume keys intact for `create_key` / Fxfs `unwrap_key`.
        service.forget_wrapping_key(data_key_id, 2000).expect("forget colliding key for uid 2000");
        service
            .forget_wrapping_key(metadata_key_id, 1000)
            .expect("forget colliding metadata_key for uid 1000");
        {
            let inner = service.inner.lock();
            assert!(inner.user_keys.is_empty());
            assert!(inner.uid_key_counts.is_empty());
        }
        for volume_key_id in [metadata_key_id, data_key_id] {
            assert!(!service.contains_key(volume_key_id));
            assert_eq!(service.get_users_for_key(volume_key_id), None);
            assert_eq!(
                service
                    .create_key_with_id(
                        0,
                        volume_key_id,
                        ObjectType::File,
                        fidl_fuchsia_io::FscryptPolicyFlags::empty(),
                        fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
                    )
                    .unwrap_err(),
                zx::Status::UNAVAILABLE
            );
            assert_eq!(
                service
                    .create_key_with_id(
                        0,
                        volume_key_id,
                        ObjectType::Directory,
                        fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                        fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
                    )
                    .unwrap_err(),
                zx::Status::UNAVAILABLE
            );
        }
        for fscrypt_key in
            [meta_file_key, file32_key.clone(), file64_key, dir32_key.clone(), dir64_key]
        {
            assert_eq!(
                service.unwrap_key(&fscrypt_key.into(), 0).unwrap_err(),
                zx::Status::UNAVAILABLE
            );
        }

        // Volume keys remain functional for Fxfs volume operations.
        let (vol_meta_after, _) = service
            .unwrap_key(&WrappedKey::Fxfs(vol_meta_key.into()), 0)
            .expect("volume metadata unwrap_key must still succeed after forget");
        assert_eq!(*vol_meta_after, *vol_meta_unwrapped);
        let (vol_unwrapped_after, _) = service
            .unwrap_key(&WrappedKey::Fxfs(vol_fxfs_key.into()), 0)
            .expect("volume unwrap_key must still succeed after forget");
        assert_eq!(*vol_unwrapped_after, *vol_unwrapped);
        let (new_vol_key, new_vol_unwrapped) = service
            .create_key(1, ffxfs::KeyPurpose::Data)
            .expect("volume create_key must still succeed after forget");
        let (new_vol_check, _) = service
            .unwrap_key(&WrappedKey::Fxfs(new_vol_key.into()), 1)
            .expect("unwrap of newly created volume key failed");
        assert_eq!(*new_vol_check, *new_vol_unwrapped);

        // Re-adding a colliding volume key after forgetting it calls `program_key` again and
        // restores fscrypt usage.
        assert_eq!(service.add_wrapping_key(&data_wrapped_key, 1000), Ok(data_key_id));
        assert_eq!(mock.program_calls.load(Ordering::SeqCst), 3);
        assert!(service.contains_key(data_key_id));
        assert_eq!(service.get_users_for_key(data_key_id), Some(vec![1000]));
        let (_, _, restored_token) = service
            .create_key_with_id(
                0,
                data_key_id,
                ObjectType::File,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            )
            .expect("fscrypt create_key_with_id must succeed after re-adding colliding volume key");
        assert!(restored_token.is_some());
        let (_, restored_unwrap_token) = service
            .unwrap_key(&file32_key.into(), 0)
            .expect("fscrypt file unwrap_key must succeed after re-add");
        assert!(restored_unwrap_token.is_some());
        service
            .unwrap_key(&dir32_key.into(), 0)
            .expect("fscrypt dir unwrap_key must succeed after re-add");

        drop(service);
        mock.thread.join().unwrap();
    }

    #[test]
    fn test_max_total_user_keys_bound() {
        let volume_metadata_key = [0x11u8; 32];
        let volume_data_key = [0x22u8; 32];
        let service = CryptService::new(&volume_metadata_key, &volume_data_key, None);
        let mut first_key_id = None;

        // Saturate MAX_TOTAL_USER_KEYS with non-root UIDs (`uid >= 1`).
        for i in 0..MAX_TOTAL_USER_KEYS {
            let uid = (i / MAX_KEYS_PER_UID) as u32 + 1;
            let key = make_unique_key(i as u64, FSCRYPT_MIN_KEY_SIZE);
            let id = service
                .add_wrapping_key(&key, uid)
                .expect("adding key within MAX_TOTAL_USER_KEYS should succeed");
            if first_key_id.is_none() {
                first_key_id = Some(id);
            }
        }

        // Even a brand-new non-root UID cannot exceed MAX_TOTAL_USER_KEYS.
        let overflow_uid = (MAX_TOTAL_USER_KEYS / MAX_KEYS_PER_UID) as u32 + 10;
        let extra_key = make_unique_key(MAX_TOTAL_USER_KEYS as u64, FSCRYPT_MIN_KEY_SIZE);
        assert_eq!(service.add_wrapping_key(&extra_key, overflow_uid), Err(errno!(EDQUOT)));

        // At full global capacity (`user_keys.len() == MAX_TOTAL_USER_KEYS`):
        // 1) A second non-root UID attaching to an already-active `user_keys` entry succeeds.
        let first_key = make_unique_key(0, FSCRYPT_MIN_KEY_SIZE);
        assert_eq!(
            service.add_wrapping_key(&first_key, overflow_uid),
            Ok(first_key_id.unwrap()),
            "attaching a second UID to an active key must succeed at full global capacity"
        );
        assert_eq!(service.inner.lock().user_keys.len(), MAX_TOTAL_USER_KEYS);

        // 2) A non-root UID adding a new key (including one colliding with `data_key`, which lives
        //    outside `user_keys`) fails with EDQUOT without attaching or changing `user_keys.len()`.
        let volume_data_key_id = derive_lblk32_wrapping_key_id(&volume_data_key);
        let volume_collision_uid = overflow_uid + 1;
        assert_eq!(
            service.add_wrapping_key(&volume_data_key, volume_collision_uid),
            Err(errno!(EDQUOT)),
            "adding a key colliding with data_key at full global capacity must fail with EDQUOT"
        );
        assert!(!service.contains_key(volume_data_key_id));
        {
            let inner = service.inner.lock();
            assert_eq!(inner.user_keys.len(), MAX_TOTAL_USER_KEYS);
            assert!(!inner.uid_key_counts.contains_key(&volume_collision_uid));
        }

        // 3) Root (`uid == 0`) is exempt from MAX_TOTAL_USER_KEYS so system services can still
        //    unlock user storage when non-root UIDs saturate the global table, while remaining
        //    subject to MAX_KEYS_PER_UID.
        let mut root_key_ids = Vec::with_capacity(MAX_KEYS_PER_UID);
        for i in 0..MAX_KEYS_PER_UID {
            let root_key = make_unique_key(100_000 + i as u64, FSCRYPT_MIN_KEY_SIZE);
            let id = service
                .add_wrapping_key(&root_key, 0)
                .expect("root uid 0 must bypass MAX_TOTAL_USER_KEYS within MAX_KEYS_PER_UID");
            root_key_ids.push(id);
        }
        let root_overflow_key =
            make_unique_key(100_000 + MAX_KEYS_PER_UID as u64, FSCRYPT_MIN_KEY_SIZE);
        assert_eq!(service.add_wrapping_key(&root_overflow_key, 0), Err(errno!(EDQUOT)));
        {
            let inner = service.inner.lock();
            assert_eq!(inner.user_keys.len(), MAX_TOTAL_USER_KEYS + MAX_KEYS_PER_UID);
            assert_eq!(inner.uid_key_counts.get(&0), Some(&MAX_KEYS_PER_UID));
        }

        // Forgetting root's keys and both UIDs' references to the first key drops `user_keys.len()`
        // below MAX_TOTAL_USER_KEYS so a non-root UID can add a new key again.
        for key_id in root_key_ids {
            service.forget_wrapping_key(key_id, 0).expect("forget root key");
        }
        service.forget_wrapping_key(first_key_id.unwrap(), 1).expect("forget first key for uid 1");
        service
            .forget_wrapping_key(first_key_id.unwrap(), overflow_uid)
            .expect("forget first key for overflow_uid");
        service
            .add_wrapping_key(&extra_key, overflow_uid)
            .expect("adding key after global reclamation should succeed");
    }

    #[test]
    fn test_lblk64_hctr2_dir_create_and_unwrap() {
        let service = CryptService::new(&[0; 32], &[1; 32], None);
        service.set_uuid([0x5a; 16]);
        let key_id = service.add_wrapping_key(&[0x42; 64], 0).expect("add_wrapping_key failed");
        let hctr2_flags = fidl_fuchsia_io::FscryptPolicyFlags::PAD_16
            | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64;

        let (hctr2_key, hctr2_unwrapped, hctr2_token) = service
            .create_key_with_id(
                7,
                key_id,
                ObjectType::Directory,
                hctr2_flags,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
            )
            .expect("create_key_with_id for HCTR2 dir failed");
        assert!(hctr2_token.is_none());
        assert_eq!(hctr2_unwrapped.len(), 48);
        let nonce = match hctr2_key {
            EncryptionKey::FscryptInoLblk64Hctr2Dir { nonce, .. } => nonce,
            other => panic!("expected FscryptInoLblk64Hctr2Dir, got {other:?}"),
        };

        // Unwrapping the persisted key reproduces the exact 48-byte HCTR2 unwrapped key.
        let (reunwrapped, token) = service
            .unwrap_key(&WrappedKey::from(hctr2_key.clone()), 7)
            .expect("unwrap_key for HCTR2 dir failed");
        assert!(token.is_none());
        assert_eq!(&*reunwrapped, &*hctr2_unwrapped);

        // Unwrapping the same nonce as CTS derives a distinct filename key but the same dirhash.
        let (cts_unwrapped, cts_token) = service
            .unwrap_key(
                &WrappedKey::from(EncryptionKey::FscryptInoLblk64Dir {
                    key_identifier: key_id,
                    nonce,
                }),
                7,
            )
            .expect("unwrap_key for CTS dir failed");
        assert!(cts_token.is_none());
        assert_ne!(&cts_unwrapped[..32], &hctr2_unwrapped[..32]);
        assert_eq!(&cts_unwrapped[32..48], &hctr2_unwrapped[32..48]);

        // Symlinks use FscryptInoLblk64Hctr2Dir; regular files fall back to Fxfs without a token.
        let (sym_key, sym_unwrapped, sym_token) = service
            .create_key_with_id(
                8,
                key_id,
                ObjectType::Symlink,
                hctr2_flags,
                fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
            )
            .expect("create_key_with_id for HCTR2 symlink failed");
        assert!(sym_token.is_none());
        assert_eq!(sym_unwrapped.len(), 48);
        assert!(matches!(sym_key, EncryptionKey::FscryptInoLblk64Hctr2Dir { .. }));

        assert!(
            service
                .create_key_with_id(
                    9,
                    key_id,
                    ObjectType::File,
                    hctr2_flags,
                    fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
                )
                .is_ok()
        );

        // Unknown filenames modes are rejected.
        assert_eq!(
            service
                .create_key_with_id(
                    10,
                    key_id,
                    ObjectType::Directory,
                    hctr2_flags,
                    fidl_fuchsia_io::FscryptFilenamesMode::from_primitive_allow_unknown(99),
                )
                .unwrap_err(),
            zx::Status::NOT_SUPPORTED
        );

        // HCTR2 with Standard, IV_INO_LBLK_32, DIRECT_KEY, or non-PAD_16 is rejected.
        for object_type in [ObjectType::Directory, ObjectType::File] {
            for flags in [
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
                fidl_fuchsia_io::FscryptPolicyFlags::DIRECT_KEY,
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_8
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_8
                    | fidl_fuchsia_io::FscryptPolicyFlags::PAD_16
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
                fidl_fuchsia_io::FscryptPolicyFlags::from_bits_retain(0x80),
            ] {
                assert_eq!(
                    service
                        .create_key_with_id(
                            11,
                            key_id,
                            object_type,
                            flags,
                            fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
                        )
                        .unwrap_err(),
                    zx::Status::NOT_SUPPORTED,
                    "object_type={object_type:?} flags={flags:?}"
                );
            }
        }

        // Mutually exclusive mode flags are rejected.
        for flags in [
            fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64
                | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
            fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64
                | fidl_fuchsia_io::FscryptPolicyFlags::DIRECT_KEY,
        ] {
            assert_eq!(
                service
                    .create_key_with_id(
                        12,
                        key_id,
                        ObjectType::Directory,
                        flags,
                        fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
                    )
                    .unwrap_err(),
                zx::Status::INVALID_ARGS
            );
        }

        // IV_INO_LBLK_64 requires 32-bit inode numbers.
        assert_eq!(
            service
                .create_key_with_id(
                    u64::from(u32::MAX) + 1,
                    key_id,
                    ObjectType::Directory,
                    hctr2_flags,
                    fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
                )
                .unwrap_err(),
            zx::Status::INVALID_ARGS
        );

        // AES-256-HCTR2 requires at least a 32-byte master key.
        let short_key_id =
            service.add_wrapping_key(&[0x11; 16], 1).expect("add short wrapping key failed");
        assert_eq!(
            service
                .create_key_with_id(
                    13,
                    short_key_id,
                    ObjectType::Directory,
                    hctr2_flags,
                    fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
                )
                .unwrap_err(),
            zx::Status::INVALID_ARGS
        );
    }

    #[test]
    fn test_key_generation_tracks_active_key_transitions() {
        let service = CryptService::new(&[0x11u8; 32], &[0x22u8; 32], None);
        let raw_key = [0x33u8; 64];
        let other_key = [0x44u8; 64];
        let key_id = derive_lblk32_wrapping_key_id(&raw_key);

        assert_eq!(service.key_generation(key_id), None);

        // Adding a new key transitions absent -> present with a per-key generation.
        assert_eq!(service.add_wrapping_key(&raw_key, 0), Ok(key_id));
        let gen_after_add = service.key_generation(key_id).expect("key should be present");
        assert_eq!(gen_after_add, 1);

        // Attaching or detaching a second UID while the key remains present keeps its generation.
        assert_eq!(service.add_wrapping_key(&raw_key, 1000), Ok(key_id));
        assert_eq!(service.key_generation(key_id), Some(gen_after_add));
        assert_eq!(service.forget_wrapping_key(key_id, 1000), Ok(()));
        assert_eq!(service.key_generation(key_id), Some(gen_after_add));

        // Adding and removing an unrelated key must leave this key's generation unchanged.
        let other_id = service.add_wrapping_key(&other_key, 1).expect("add unrelated key");
        assert_ne!(other_id, key_id);
        assert_eq!(service.key_generation(key_id), Some(gen_after_add));
        assert_eq!(service.forget_wrapping_key(other_id, 1), Ok(()));
        assert_eq!(service.key_generation(key_id), Some(gen_after_add));

        // Removing the last UID makes the key absent.
        assert_eq!(service.forget_wrapping_key(key_id, 0), Ok(()));
        assert_eq!(service.key_generation(key_id), None);

        // Re-adding the same key assigns a fresh generation so ABA is observable.
        assert_eq!(service.add_wrapping_key(&raw_key, 0), Ok(key_id));
        let gen_after_readd = service.key_generation(key_id).expect("key should be present again");
        assert_ne!(gen_after_readd, gen_after_add);
    }
}
