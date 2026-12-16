// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::LogSink;
use std::future::Future;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbrConfig {
    A,
    B,
    Recovery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbrSlotStatus {
    Healthy,
    Pending,
    Unbootable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbrUnbootableReason {
    None,
    NoMoreTries,
    OsRequested,
    VerificationFailure,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbrSlotState {
    pub status: AbrSlotStatus,
    pub unbootable_reason: Option<AbrUnbootableReason>,
    pub boot_attempts: u32,
}

#[derive(Debug, Error)]
pub enum PaverError {
    #[error("not booted into Recovery (R) slot: active configuration is {0:?}")]
    NotBootedInRecovery(AbrConfig),

    #[error("ABR Stage-2 fallback loop guard triggered: {0}")]
    LoopGuardTriggered(String),

    #[error("paver failure during {op}: {detail}")]
    Backend { op: &'static str, detail: String },
}

pub trait PaverOps<B>: Send + Sync {
    fn query_current_configuration(
        &self,
    ) -> impl Future<Output = Result<AbrConfig, PaverError>> + Send;

    fn query_last_set_active(
        &self,
    ) -> impl Future<Output = Result<Option<AbrConfig>, PaverError>> + Send;

    fn query_slot_a_state(&self) -> impl Future<Output = Result<AbrSlotState, PaverError>> + Send;

    fn write_zbi_a(&self, buffer: B) -> impl Future<Output = Result<(), PaverError>> + Send;

    fn write_vbmeta_a(&self, buffer: B) -> impl Future<Output = Result<(), PaverError>> + Send;

    fn write_sparse_fvm(&self, buffer: B) -> impl Future<Output = Result<(), PaverError>> + Send;

    fn flush_data_sink(&self) -> impl Future<Output = Result<(), PaverError>> + Send;

    fn set_slot_a_active(&self) -> impl Future<Output = Result<(), PaverError>> + Send;

    fn flush_boot_manager(&self) -> impl Future<Output = Result<(), PaverError>> + Send;
}

pub trait RebootOps: Send + Sync {
    fn reboot_zbi_swap(&self) -> impl Future<Output = Result<(), PaverError>> + Send;
}

/// Guard against an infinite Stage-1 -> Stage-2 panic -> Recovery fallback loop.
///
/// Must run BEFORE writing Slot A or allocating large payloads.
///
/// NOTE on real `libabr` (`src/firmware/lib/abr/flow.c`):
/// `AbrGetSlotLastMarkedActive()` computes `slot_b.priority > slot_a.priority ? B : A` and never
/// returns `Recovery`. On a fresh static loader disk produced by `make-fuchsia-vol --abr-boot r`,
/// both Slot A and Slot B start with `{priority=0, tries_remaining=0, successful_boot=0}`, so
/// `QueryConfigurationLastSetActive()` returns `Configuration::A` even before Stage-1 has ever
/// written Slot A. In real `libabr`, any prior Stage-1 activation + Stage-2 failure leaves Slot A
/// either still bootable (`Healthy` / `Pending`) or marked `Unbootable` with a non-`None`
/// `UnbootableReason` (`NoMoreTries`, `VerificationFailure`, or `OsRequested`). We therefore
/// reject all non-`Recovery` current boots, reject `Healthy` and `Pending` states for Slot A, and
/// reject `Unbootable` whenever `unbootable_reason` indicates a prior boot or verification failure.
pub async fn check_abr_loop_guard<B, P: PaverOps<B>>(
    paver: &P,
    log: &dyn LogSink,
) -> Result<(), PaverError> {
    let current = paver.query_current_configuration().await?;
    if current != AbrConfig::Recovery {
        return Err(PaverError::NotBootedInRecovery(current));
    }

    let slot_a = paver.query_slot_a_state().await?;
    let last_set_active = paver.query_last_set_active().await?;

    log.info(&format!(
        "[gce-netboot] ABR pre-check: current={current:?}, slot_a=({:?}, {:?}), last_set_active={:?}",
        slot_a.status, slot_a.unbootable_reason, last_set_active
    ));

    match slot_a.status {
        AbrSlotStatus::Healthy => {
            return Err(PaverError::LoopGuardTriggered(
                "slot A is already Healthy; refusing re-fetch".to_owned(),
            ));
        }
        AbrSlotStatus::Pending => {
            return Err(PaverError::LoopGuardTriggered(
                "slot A is already Pending (prior Stage-1 activation did not mark Healthy)"
                    .to_owned(),
            ));
        }
        AbrSlotStatus::Unbootable => match slot_a.unbootable_reason {
            Some(AbrUnbootableReason::None) => {
                if last_set_active == Some(AbrConfig::A) {
                    log.info(
                        "[gce-netboot] ABR note: QueryConfigurationLastSetActive returned A with slot A Unbootable(None) (expected for fresh [0,0] libabr recovery disks)",
                    );
                }
            }
            None => {
                return Err(PaverError::LoopGuardTriggered(
                    "slot A unbootable_reason is missing; failing closed".to_owned(),
                ));
            }
            Some(reason) => {
                return Err(PaverError::LoopGuardTriggered(format!(
                    "slot A was marked Unbootable({reason:?}) after prior activation"
                )));
            }
        },
    }

    Ok(())
}
