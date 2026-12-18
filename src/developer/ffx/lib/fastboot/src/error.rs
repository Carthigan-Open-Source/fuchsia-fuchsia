// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use safe_string::TermSafe;
use std::path::PathBuf;
use thiserror::Error;

/// Formats [`FfxFastbootError::HardwareMismatch`] with terminal control characters escaped.
///
/// `expected` and `found` use [`TermSafe::from_str_escaped`]; `attempted_products` and
/// `found_product` rely on `str::Debug` escaping (`{:?}`).
fn format_hardware_mismatch(
    expected: &str,
    found: &str,
    attempted_products: &[String],
    found_product: &Option<String>,
) -> String {
    let safe_expected = TermSafe::from_str_escaped(expected);
    let safe_found = TermSafe::from_str_escaped(found);
    if attempted_products.is_empty() {
        format!(
            "Hardware mismatch! Trying to flash images built for '{safe_expected}' but found '{safe_found}'"
        )
    } else {
        format!(
            "Hardware mismatch! Trying to flash images built for 'hw-revision {safe_expected} / product {attempted_products:?}' but found 'hw-revision {safe_found} / product {found_product:?}'"
        )
    }
}

/// Errors returned by high-level `ffx_fastboot` operations.
///
/// Device-supplied strings inside [`Self::HardwareMismatch`] retain raw values in struct fields
/// and are escaped during [`std::fmt::Display`].
#[derive(Error, Debug)]
pub enum FfxFastbootError {
    #[error("Fastboot interface error: {0}")]
    Interface(#[from] ffx_fastboot_interface::fastboot_interface::FastbootError),

    #[error("Flash manifest error: {0}")]
    FlashManifest(#[source] ffx_flash_manifest::FlashManifestError),

    /// File resolution error from [`ffx_fastboot_plan::FileResolveError`].
    ///
    /// Untrusted paths and archive names are escaped with [`TermSafe::from_str_escaped`] inside
    /// `FileResolveError`'s [`std::fmt::Display`] implementation.
    #[error(transparent)]
    FileResolve(#[from] ffx_fastboot_plan::FileResolveError),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Failed to open file {path}: {source}")]
    FileOpen { path: PathBuf, source: std::io::Error },

    #[error("Failed to get metadata for file {path}: {source}")]
    FileMetadata { path: PathBuf, source: std::io::Error },

    #[error("File read ended early: expected {expected} bytes, got {actual}")]
    FileRead { expected: u64, actual: u64 },

    #[error("Sparse image error: {0}")]
    Sparse(#[from] sparse::SparseError),

    #[error("Async task join error: {0}")]
    JoinError(#[from] tokio::task::JoinError),

    #[error("{}", format_hardware_mismatch(expected, found, attempted_products, found_product))]
    HardwareMismatch {
        expected: String,
        found: String,
        attempted_products: Vec<String>,
        found_product: Option<String>,
    },

    #[error("Could not verify hardware revision of target device")]
    HardwareVerificationFailure,

    #[error("Failed to canonicalize path {path}: {source}")]
    CanonicalizePath { path: PathBuf, source: std::io::Error },

    #[error("SDK context error: {0}")]
    SdkContext(#[from] ffx_config::environment::ContextError),

    #[error("Failed to open zip archive: {0}")]
    ZipArchiveOpen(#[source] zip::result::ZipError),

    #[error("Failed to read zip archive entries: {0}")]
    ZipArchiveRead(#[source] zip::result::ZipError),

    #[error("Failed to load product bundle from PBMS: {0}")]
    LoadProductBundlePbms(#[from] pbms::PbmsError),

    #[error("Failed to load product bundle: {0}")]
    ProductBundleLoad(#[source] product_bundle::ProductBundleLoadError),

    #[error(
        "Attempting to flash using a Product Bundle file with unsupported extension: {extension}"
    )]
    UnsupportedProductBundleExtension { extension: String },

    #[error(
        "Device returned a file with invalid unlock challenge length. Expected {expected} bytes but found {found} bytes."
    )]
    InvalidUnlockChallengeLength { expected: u64, found: u64 },

    #[error("Failed to decode base64 key: {0}")]
    CryptoKeyBase64Decode(#[from] base64::DecodeError),

    #[error("Failed to parse RSA private key: {0:?}")]
    CryptoKeyRejected(ring::error::KeyRejected),

    #[error("Invalid certificate length. Expected {expected} bytes but found {found} bytes.")]
    InvalidCertificateLength { expected: usize, found: u64 },

    #[error("No credentials given. Could not unlock device.")]
    NoCredentialsGiven,

    #[error("Key mismatch. Credentials given could not unlock the device.")]
    UnlockKeyMismatch,

    #[error("Could not sign unlocking keys: {0:?}")]
    CryptoSigningError(ring::error::Unspecified),

    #[error("Could not unlock device.")]
    UnlockFailed,

    #[error("Could not reboot device.")]
    ContinueBootFailed(#[source] ffx_fastboot_interface::fastboot_interface::FastbootError),

    #[error("Manifest does not contain product: {0}")]
    MissingProduct(String),

    #[error(
        "--skip-partition '{name}' has a slot suffix; pass the base name '{base_name}' instead, \
         which skips every slot"
    )]
    SlottedSkipPartition { name: String, base_name: String },

    #[error("--skip-partition '{name}' does not match any partition. Partitions: {available:?}")]
    UnknownSkipPartition { name: String, available: Vec<String> },

    #[error(
        "--no-wipe is not supported with standalone flash manifests. Pass a product bundle instead."
    )]
    NoWipeRequiresProductBundle,

    #[error("--no-wipe is not supported: the product has no Fxfs image")]
    NoWipeMissingFxfs,

    #[error(
        "--no-wipe is not supported: the device did not enter userspace fastboot after \
         reboot-fastboot; the recovery image must include userspace fastboot"
    )]
    NoWipeNotInUserspaceFastboot,

    #[error("Could not find matching partition {missing} for slot {slot}")]
    MatchingPartitionsNotFound { slot: String, missing: String },

    #[error(
        "This manifest does not support unlocking target devices. \nPlease update to a newer version of manifest and try again."
    )]
    UnlockNotSupported,

    #[error("The product requires the target to be unlocked. Please unlock target and try again.")]
    UnlockRequired,

    #[error("Did not receive reboot signal")]
    RebootSignalMissing,

    #[error("Manifest \"{path}\" is not a file.")]
    ManifestNotAFile { path: PathBuf },

    #[error("Unknown SDK type")]
    UnknownSdkType,

    #[error("Messenger error: {0}")]
    Messenger(#[from] tokio::sync::mpsc::error::SendError<crate::util::Event>),

    #[error("Integer conversion error: {0}")]
    Conversion(#[from] std::num::TryFromIntError),

    #[error("Integer parse error: {0}")]
    IntegerParse(#[from] std::num::ParseIntError),

    #[error("manifest or product_bundle must be specified")]
    ManifestOrProductBundleRequired,

    #[error(
        "Please supply the `--product-bundle` option to identify which product bundle to flash"
    )]
    ProductBundleRequired,

    #[error(
        "The flash manifest is missing the credential files to unlock this device.\nPlease unlock the target and try again."
    )]
    MissingCredentials,

    #[error("Target is already unlocked.")]
    AlreadyUnlocked,

    #[error("Only UTF-8 strings are currently supported for paths")]
    NonUtf8Path,

    #[error("Could not get file to upload: no parent directory")]
    NoParentDirectory,

    #[error("File not found in archive: {file}")]
    FileNotFoundInArchive { file: String },

    #[error("Invalid temporary file name")]
    InvalidTempFileName,

    #[error("Target is already locked.")]
    AlreadyLocked,

    #[error("Cannot lock ephemeral devices. Reboot the device to unlock.")]
    CannotLockEphemeral,

    #[error("Invalid tar archive")]
    InvalidTarArchive,

    #[error("Could not locate flash manifest in archive: {path}")]
    FlashManifestNotFoundInArchive { path: PathBuf },

    #[error("Invalid archive file name")]
    InvalidArchiveFileName,

    #[error(
        "Upload prefix '{}' ({} bytes) leaves no room for data within max command size {max_len} ({} bytes available after 4-byte \"oem \" prefix)",
        TermSafe::from_str_escaped(prefix),
        prefix.len(),
        max_len.saturating_sub(4)
    )]
    InlineUploadOverflow { prefix: String, max_len: usize },

    // TODO(b/563409803) Add more helpful fields or discriminants to
    // FfxFastbootError::StreamingFlash
    #[error("Fastboot streaming flash error: {message}")]
    StreamingFlash { message: String },

    #[error("File path '{path}' is outside the allowed directory '{root}'")]
    PathOutsideDirectory { path: PathBuf, root: PathBuf },
}

impl From<ffx_flash_manifest::FlashManifestError> for FfxFastbootError {
    fn from(err: ffx_flash_manifest::FlashManifestError) -> Self {
        match err {
            ffx_flash_manifest::FlashManifestError::MissingProduct(p) => Self::MissingProduct(p),
            ffx_flash_manifest::FlashManifestError::SlottedSkipPartition { name, base_name } => {
                Self::SlottedSkipPartition { name, base_name }
            }
            ffx_flash_manifest::FlashManifestError::UnknownSkipPartition { name, available } => {
                Self::UnknownSkipPartition { name, available }
            }
            ffx_flash_manifest::FlashManifestError::MatchingPartitionsNotFound {
                slot,
                missing,
            } => Self::MatchingPartitionsNotFound { slot, missing },
            ffx_flash_manifest::FlashManifestError::UnlockNotSupported => Self::UnlockNotSupported,
            other => Self::FlashManifest(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_hardware_mismatch_escapes_control_characters() {
        let err = FfxFastbootError::HardwareMismatch {
            expected: "rev\x1b[31m-a".to_string(),
            found: "rev\x1b[2J\nforged\u{009b}H".to_string(),
            attempted_products: vec![],
            found_product: None,
        };
        assert_eq!(
            err.to_string(),
            "Hardware mismatch! Trying to flash images built for 'rev\\u{1b}[31m-a' but found 'rev\\u{1b}[2J\\nforged\\u{9b}H'"
        );

        let with_products = FfxFastbootError::HardwareMismatch {
            expected: "rev\n1".to_string(),
            found: "rev\r2\x7f".to_string(),
            attempted_products: vec!["prod\x1b[31m".to_string()],
            found_product: Some("other\x07".to_string()),
        };
        assert_eq!(
            with_products.to_string(),
            "Hardware mismatch! Trying to flash images built for 'hw-revision rev\\n1 / product [\"prod\\u{1b}[31m\"]' but found 'hw-revision rev\\r2\\u{7f} / product Some(\"other\\u{7}\")'"
        );
    }

    #[fuchsia::test]
    fn test_file_resolve_and_inline_upload_overflow_escape_control_characters() {
        let resolve_err: FfxFastbootError =
            ffx_fastboot_plan::FileResolveError::PathOutsideDirectory {
                path: PathBuf::from("escape\x1b[31m\n"),
                root: PathBuf::from("/root\x07"),
            }
            .into();
        assert_eq!(
            resolve_err.to_string(),
            "File path 'escape\\u{1b}[31m\\n' is outside the allowed directory '/root\\u{7}'"
        );

        let overflow_err = FfxFastbootError::InlineUploadOverflow {
            prefix: "cmd\x1b[31m".to_string(),
            max_len: 10,
        };
        assert_eq!(
            overflow_err.to_string(),
            "Upload prefix 'cmd\\u{1b}[31m' (8 bytes) leaves no room for data within max command size 10 (6 bytes available after 4-byte \"oem \" prefix)"
        );
    }
}
