// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod fxfs;

use crypt_policy::{KeySource, Policy, TeeDerivedKeySource, format_sources};

/// Attempts to rotate the legacy TEE hardware-derived key on a best-effort basis.
///
/// Hardware-derived keys are not rotatable on all devices (those without secure storage return
/// `TeeCommandNotSupported`), so failures are logged as warnings rather than aborting format.
pub async fn rotate_tee_derived_key(tee: &TeeDerivedKeySource) {
    log::info!("Rotating hardware derived key before formatting");
    // Hardware derived keys are not rotatable on certain devices.
    // TODO(https://fxbug.dev/271166111): Assert hard fail when we know rotating the key should
    // work.
    match tee.rotate_key().await {
        Ok(()) => {}
        Err(kms_stateless::Error::TeeCommandNotSupported(
            kms_stateless::TaKeysafeCommand::RotateHardwareDerivedKey,
        )) => {
            log::warn!("The device does not support rotatable hardware keys.");
        }
        Err(err) => {
            log::warn!(err:?; "Rotate hardware key failed.");
        }
    }
}

/// Attempts to rotate the hardware-derived key for `policy` before formatting a new data volume,
/// if `policy` uses a TEE-derived key source.
pub async fn rotate_hardware_derived_key(policy: Policy) {
    for source in format_sources(policy) {
        if let KeySource::TeeDerived(tee) = source {
            rotate_tee_derived_key(&tee).await;
            break;
        }
    }
}
