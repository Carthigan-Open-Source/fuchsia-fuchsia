// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::boot::boot_files;
use crate::common::crypto::unlock_device_files;
use crate::common::{
    flash_resolved_partitions, is_locked, is_userspace_fastboot, lock_device, reboot_bootloader,
    reboot_fastboot, upload_resolved_file, verify_hardware, verify_variable_value,
};
use crate::error::FfxFastbootError;
use crate::lock::lock;
use crate::util::{Event, UnlockEvent};
use ffx_fastboot_interface::fastboot_interface::{FastbootError, FastbootInterface};
use ffx_fastboot_plan::{
    FlashFile, FlashOp, FlashPlan, LockMode, PartitionFlash, TargetCondition, UnlockMode,
};
use futures::try_join;
use std::num::NonZeroU64;
use tokio::sync::mpsc::{self, Sender};

type Result<T> = std::result::Result<T, FfxFastbootError>;

/// Wire-level execution tuning for [`flash_target`].
#[derive(Debug, Clone, PartialEq)]
pub struct FlashConfig {
    pub min_timeout_secs: u64,
    pub timeout_rate_mb_per_second: f64,
    pub streaming_flash: bool,
    pub stream_max_chunk_bytes: Option<u64>,
    pub override_max_download_size: Option<NonZeroU64>,
}

impl Default for FlashConfig {
    fn default() -> Self {
        Self {
            min_timeout_secs: 60,
            timeout_rate_mb_per_second: 2.0,
            streaming_flash: true,
            stream_max_chunk_bytes: None,
            override_max_download_size: None,
        }
    }
}

struct ExecutionState<'a> {
    product_name: Option<&'a str>,
    partition_count: usize,
    product_announced: bool,
    suppress_final_product_announce: bool,
    activated_slot: Option<String>,
}

impl<'a> ExecutionState<'a> {
    fn new<F>(plan: &'a FlashPlan<F>) -> Self {
        Self {
            product_name: plan.product_name.as_deref(),
            partition_count: plan.partition_count(),
            product_announced: false,
            suppress_final_product_announce: false,
            activated_slot: None,
        }
    }

    async fn announce_product_if_needed(&mut self, messenger: &Sender<Event>) -> Result<()> {
        if !self.product_announced
            && let Some(product_name) = self.product_name
        {
            self.product_announced = true;
            messenger
                .send(Event::FlashProduct {
                    product_name: product_name.to_owned(),
                    partition_count: self.partition_count,
                })
                .await?;
        }
        Ok(())
    }
}

/// Executes an ordered [`FlashPlan`] against a target [`FastbootInterface`].
pub async fn flash_target<T, F>(
    plan: &FlashPlan<F>,
    fastboot_interface: &mut T,
    config: &FlashConfig,
    messenger: &Sender<Event>,
) -> Result<()>
where
    T: FastbootInterface,
    F: FlashFile,
{
    let mut state = ExecutionState::new(plan);
    let mut stack = vec![plan.ops.iter()];

    while let Some(iter) = stack.last_mut() {
        let Some(op) = iter.next() else {
            stack.pop();
            continue;
        };

        match op {
            FlashOp::VerifyHardware { hw_revision, product_matches } => {
                verify_hardware(hw_revision, product_matches, fastboot_interface).await?;
            }
            FlashOp::RequireUnlocked => {
                if is_locked(fastboot_interface).await? {
                    return Err(FfxFastbootError::UnlockRequired);
                }
            }
            FlashOp::Unlock { credentials, mode } => match mode {
                UnlockMode::IfLocked => {
                    if is_locked(fastboot_interface).await? {
                        if credentials.is_empty() {
                            return Err(FfxFastbootError::MissingCredentials);
                        }
                        unlock_device_files(messenger, credentials, fastboot_interface).await?;
                    }
                }
                UnlockMode::RequireLocked => {
                    if !is_locked(fastboot_interface).await? {
                        return Err(FfxFastbootError::AlreadyUnlocked);
                    }
                    if credentials.is_empty() {
                        return Err(FfxFastbootError::MissingCredentials);
                    }
                    unlock_device_files(messenger, credentials, fastboot_interface).await?;
                    messenger.send(Event::Unlock(UnlockEvent::Done)).await?;
                }
            },
            FlashOp::Lock { mode } => {
                state.announce_product_if_needed(messenger).await?;
                match mode {
                    LockMode::IfUnlocked => {
                        if !is_locked(fastboot_interface).await? {
                            lock_device(fastboot_interface).await?;
                        }
                    }
                    LockMode::RequireUnlockedAndLockable => {
                        lock(fastboot_interface).await?;
                    }
                }
            }
            FlashOp::FlashPartitions(partitions) => {
                state.announce_product_if_needed(messenger).await?;
                let resolved = resolve_partition_flashes(partitions, fastboot_interface).await?;
                flash_resolved_partitions(
                    messenger,
                    resolved,
                    fastboot_interface,
                    config.min_timeout_secs,
                    config.timeout_rate_mb_per_second,
                    config.streaming_flash,
                    config.stream_max_chunk_bytes,
                    config.override_max_download_size,
                )
                .await?;
            }
            FlashOp::When { condition, ops: nested_ops } => {
                if eval_condition(condition, fastboot_interface).await? {
                    stack.push(nested_ops.iter());
                }
            }
            FlashOp::EnsureSlotActive { slot, erase_misc } => {
                state.announce_product_if_needed(messenger).await?;
                if state.activated_slot.as_deref() != Some(slot.as_str()) {
                    if *erase_misc && let Err(err) = fastboot_interface.erase("misc").await {
                        if matches!(err, FastbootError::ErasePartitionFailed { .. }) {
                            log::debug!("Could not erase misc partition: {err}");
                        } else {
                            return Err(err.into());
                        }
                    }
                    fastboot_interface.set_active(slot).await?;
                    state.activated_slot = Some(slot.clone());
                }
            }
            FlashOp::RebootBootloader => {
                state.announce_product_if_needed(messenger).await?;
                reboot_bootloader(messenger, fastboot_interface).await?;
            }
            FlashOp::RebootFastboot => {
                state.announce_product_if_needed(messenger).await?;
                reboot_fastboot(messenger, fastboot_interface).await?;
            }
            FlashOp::UploadFile { file, method } => {
                state.announce_product_if_needed(messenger).await?;
                let path = file.resolve().await?;
                let path_str = path.to_str().ok_or(FfxFastbootError::NonUtf8Path)?;
                upload_resolved_file(messenger, path_str, method, fastboot_interface).await?;
            }
            FlashOp::Boot { zbi, vbmeta } => {
                state.suppress_final_product_announce = true;
                let (up_client, mut up_server) = mpsc::channel(100);
                try_join!(
                    boot_files(up_client, zbi, vbmeta.as_ref(), fastboot_interface),
                    async {
                        while let Some(u) = up_server.recv().await {
                            messenger.send(Event::Upload(u)).await?;
                        }
                        Ok(())
                    }
                )?;
            }
            FlashOp::Oem { command } => {
                state.announce_product_if_needed(messenger).await?;
                messenger.send(Event::Oem { oem_command: command.clone() }).await?;
                fastboot_interface.oem(command).await?;
            }
            FlashOp::Erase { partition, ignore_failure } => {
                state.announce_product_if_needed(messenger).await?;
                if let Err(err) = fastboot_interface.erase(partition).await {
                    if *ignore_failure && matches!(err, FastbootError::ErasePartitionFailed { .. })
                    {
                        log::debug!("Ignoring erase failure for partition {partition:?}: {err}");
                    } else {
                        return Err(err.into());
                    }
                }
            }
            FlashOp::ContinueBoot => {
                state.announce_product_if_needed(messenger).await?;
                // LINT.IfChange
                fastboot_interface
                    .continue_boot()
                    .await
                    .map_err(FfxFastbootError::ContinueBootFailed)?;
                // LINT.ThenChange(//tools/lib/ffxutil/flash.go)
            }
        }
    }

    if !state.suppress_final_product_announce {
        state.announce_product_if_needed(messenger).await?;
    }
    Ok(())
}

async fn eval_condition<T: FastbootInterface>(
    condition: &TargetCondition,
    fastboot_interface: &mut T,
) -> Result<bool> {
    match condition {
        TargetCondition::UserspaceFastboot => is_userspace_fastboot(fastboot_interface).await,
        TargetCondition::NotUserspaceFastboot => {
            Ok(!is_userspace_fastboot(fastboot_interface).await?)
        }
        TargetCondition::VariableEquals(cond) => {
            verify_variable_value(&cond.variable, &cond.value, fastboot_interface).await
        }
    }
}

async fn resolve_partition_flashes<'a, F: FlashFile, T: FastbootInterface>(
    partitions: &'a [PartitionFlash<F>],
    fastboot_interface: &mut T,
) -> Result<Vec<(&'a str, String)>> {
    let mut resolved = Vec::new();
    for partition in partitions {
        let should_flash = match &partition.condition {
            Some(cond) => {
                verify_variable_value(&cond.variable, &cond.value, fastboot_interface).await?
            }
            None => true,
        };
        if should_flash {
            let path = partition.image.resolve().await?;
            let path_str = path.to_str().ok_or(FfxFastbootError::NonUtf8Path)?.to_owned();
            resolved.push((partition.name.as_str(), path_str));
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::common::vars::{
        GBL_DISABLE_ASYNC_TASK_COMMAND, GBL_ENABLE_ASYNC_TASK_COMMAND, GBL_SYNC_TASKS_COMMAND,
        IS_USERSPACE_VAR, LOCKED_VAR, MAX_DOWNLOAD_SIZE_VAR, PARTITION_SIZE, PARTITION_START,
        PRODUCT_VAR, REVISION_VAR, STREAM_SEGMENT_SIZE, VERSION_GBL_VAR,
    };
    use byteorder::{ByteOrder, LittleEndian};
    use chrono::Duration;
    use ffx_fastboot_interface::fastboot_interface::{
        Fastboot, FastbootError, RebootEvent, UploadProgress, Variable,
    };
    use ffx_fastboot_interface::stream::StreamCommand;
    use ffx_fastboot_interface::test::{FakeServiceCommands, TestFastbootInterface, setup};
    use ffx_fastboot_plan::{FileResolveError, UploadMethod, VariableCondition};
    use futures::future::BoxFuture;
    use std::collections::HashMap;
    use std::future::Future;
    use std::io::Write;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tempfile::NamedTempFile;
    use zip::CompressionMethod;
    use zip::write::{SimpleFileOptions, ZipWriter};

    // Test-only 2048-bit RSA PKCS#8 DER key (base64-encoded), generated solely for unit tests.
    const TEST_ATX_PUK_PKCS8_B64: &str = concat!(
        "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQC7DD01vbynkRNjxdNoiadGgCAj",
        "fo/Rzqq3zH8XbAjXa4IXtvNvZUpfSxbUW4OpyrODK4yucn0HmNxaklMebcep1OTk9XImAOGxK90G",
        "mrfOYZcZAc1dvje54kyQoZ+vL8lJ4HgIqcHUYw4qQKc2e0HjhlE+kl0W6cZTncVJ4KMf+07iuTEs",
        "qPMpGDVQB4+Suth4Ml8BFOrq570WSex0YdGNcLu+RYibgOoU+oub/foCusAjrONKLUpSIrzTcfKB",
        "pKTUK6hq70fo8DroMa7P9JJJP9zalnftbdTea3MCOgO7nyGkBpyocHfSJPrnUkVygqc5OQqd6swc",
        "Uwe3099yB5ODAgMBAAECggEADNVXo8bLWVHeWzOZACylofQrgFPwKSx9URQCSkiayLDzIY5nYGa6",
        "NhSQUeyfeXhTXbYQtm1bf7hwsfQlKMrObqwRMlZWyR25Xm8MgKX/43SVqd0SSpLA/wt0Rl4YdywX",
        "qu5wPePrzRcowyRhdJ77U9GE5H6lTWuntFf4T8vOVWTKJwZ9EBsHPZ88ox3fe/QcCug9nq1Q7pae",
        "FVyLPqadlTkYo5PkNTOf4aIqdKNiezNexhlQ5MSlFsqTfU7bCtItq2L9KYnXqmhXPsVwNsZGSVo7",
        "cfGygqgOr5pitYmDBZHnCrp8UzkxUoiu0wFZyZbyfjM7i7AnsFPmyi4Vd7MMYQKBgQDiLP7H7XCA",
        "Mqhrht1akjCt10RmXd4U8yHLv9Pm69EiaOwi1cbbGWuQOR520IuVaphRCnHVuRghjupQvNbfCGZD",
        "JLHuHJ6cbHeLuWeqeSu+W4wo4cCkpr7RwJz4sbXVeIz8l2ECMcmnwKu4gj8f2DWEyh5qHKGL7s8x",
        "ptrbXzduYQKBgQDTtmdBVNmUJWhmj0Nk69bTxrBIWUL8Hle12AFUvrAnpqDmo/laPPKWrV7+dahb",
        "2aUC+/Y/61kWsJ9QHLwiYUpsaeTm03tF0VvA6Twcoyk2VIz4tXJdmoONe74Bnt9MhG85XflvNfl6",
        "JKjrpXwWJhZcLy8GBXk5UX3Z/XOrhrpkYwKBgG6/DXojv0RmiaUtAlII5yEYGPvu1oF3k4LKyR13",
        "No4cxhNAjgBWcB7MeShAcTiWW0LDVH4MBc7Yxc8GyEepOzmBTEaFaPy698ZI4IPOlSa+eODDuapl",
        "o2XdZH85tQlz38UG8o86hb1IUE0mKXaUTZBZz46xukBkjLuJMfzcoK3BAoGAHLpqpn3aDHVLBme4",
        "UHCENTaH4zlhko6XflByVcqOYsMEoGdtxaXxkSqzcjoK/3O4JYCFOMU50I9k/tz3Vn73N2DjM8NM",
        "vfubxMChbI1jYUD15CXTAAqggUliThv91wc9hH5RA5tCYCWrWlaZUPQYIqgwbFO/0FxThIoU8RiW",
        "IFsCgYB8HdEU+Og8VqwQTFHi+sJVqDHEPgyg5sRlkQvpU1/jaN76bXre9dzRfUAwXsfxcPRogZv9",
        "BftRq0OWj2pDqO332OD2RD8tmy7fNuPFkO4f9KXTyoLpZdEFInezhZZaerZGroe1+83CjjWZgzUt",
        "6DaZGVGI1KpKoBwGYj5NRsygUQ==",
    );

    #[derive(Debug, Clone)]
    struct CountingFile {
        path: Option<PathBuf>,
        resolve_count: Arc<AtomicUsize>,
    }

    impl CountingFile {
        fn existing(path: PathBuf) -> Self {
            Self { path: Some(path), resolve_count: Arc::new(AtomicUsize::new(0)) }
        }

        fn missing() -> Self {
            Self { path: None, resolve_count: Arc::new(AtomicUsize::new(0)) }
        }

        fn resolves(&self) -> usize {
            self.resolve_count.load(Ordering::SeqCst)
        }
    }

    impl FlashFile for CountingFile {
        fn resolve(
            &self,
        ) -> Pin<Box<dyn Future<Output = std::result::Result<PathBuf, FileResolveError>> + Send + '_>>
        {
            self.resolve_count.fetch_add(1, Ordering::SeqCst);
            let path = self.path.clone();
            Box::pin(async move {
                path.ok_or_else(|| FileResolveError::FileNotFoundInArchive {
                    file: "missing.img".to_string(),
                })
            })
        }
    }

    #[derive(Debug, Clone)]
    enum EraseFailure {
        PartitionFailed(String),
        TransportError(String),
    }

    #[derive(Debug)]
    struct RecordingFastboot {
        inner: TestFastbootInterface,
        state: Arc<Mutex<FakeServiceCommands>>,
        erased_partitions: Vec<String>,
        erase_failures: HashMap<String, EraseFailure>,
        unlock_challenge: Option<Vec<u8>>,
        unlock_on_vx_unlock: bool,
        staged_contents: Vec<(String, Vec<u8>)>,
        stream_chunk_sizes: Vec<u64>,
    }

    impl RecordingFastboot {
        fn new() -> (Arc<Mutex<FakeServiceCommands>>, Self) {
            let (state, inner) = setup();
            let mock = Self {
                inner,
                state: Arc::clone(&state),
                erased_partitions: vec![],
                erase_failures: HashMap::new(),
                unlock_challenge: None,
                unlock_on_vx_unlock: false,
                staged_contents: vec![],
                stream_chunk_sizes: vec![],
            };
            (state, mock)
        }
    }

    impl FastbootInterface for RecordingFastboot {}

    impl Fastboot for RecordingFastboot {
        fn get_var<'a>(
            &'a mut self,
            name: &'a str,
        ) -> BoxFuture<'a, std::result::Result<String, FastbootError>> {
            self.inner.get_var(name)
        }

        fn get_all_vars(
            &mut self,
            listener: Sender<Variable>,
        ) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.get_all_vars(listener)
        }

        fn flash<'a>(
            &'a mut self,
            partition_name: &'a str,
            path: &'a str,
            listener: Sender<UploadProgress>,
            timeout: Duration,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.inner.flash(partition_name, path, listener, timeout)
        }

        fn flash_from_reader<'a>(
            &'a mut self,
            partition_name: &'a str,
            size: u32,
            reader: &'a mut (dyn std::io::Read + Send),
            listener: Sender<UploadProgress>,
            timeout: Duration,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.inner.flash_from_reader(partition_name, size, reader, listener, timeout)
        }

        fn erase<'a>(
            &'a mut self,
            partition_name: &'a str,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.erased_partitions.push(partition_name.to_string());
            let failure = self.erase_failures.get(partition_name).cloned();
            Box::pin(async move {
                match failure {
                    Some(EraseFailure::PartitionFailed(message)) => {
                        Err(FastbootError::ErasePartitionFailed {
                            partition: partition_name.to_string(),
                            message,
                        })
                    }
                    Some(EraseFailure::TransportError(reply)) => {
                        Err(FastbootError::UnexpectedReply {
                            method: format!("erase:{partition_name}"),
                            reply,
                        })
                    }
                    None => Ok(()),
                }
            })
        }

        fn boot(&mut self) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.boot()
        }

        fn reboot(&mut self) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.reboot()
        }

        fn reboot_bootloader(
            &mut self,
            listener: Sender<RebootEvent>,
        ) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.reboot_bootloader(listener)
        }

        fn reboot_fastboot(
            &mut self,
            listener: Sender<RebootEvent>,
        ) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.reboot_fastboot(listener)
        }

        fn continue_boot(&mut self) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.continue_boot()
        }

        fn continue_boot_and_wait(
            &mut self,
            timeout: Duration,
        ) -> BoxFuture<'_, std::result::Result<(), FastbootError>> {
            self.inner.continue_boot_and_wait(timeout)
        }

        fn get_staged<'a>(
            &'a mut self,
            path: &'a str,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            let challenge = self.unlock_challenge.clone();
            Box::pin(async move {
                if let Some(bytes) = challenge {
                    std::fs::write(path, bytes).expect("write unlock challenge");
                }
                Ok(())
            })
        }

        fn stage<'a>(
            &'a mut self,
            path: &'a str,
            listener: Sender<UploadProgress>,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            if let Ok(bytes) = std::fs::read(path) {
                self.staged_contents.push((path.to_string(), bytes));
            }
            self.inner.stage(path, listener)
        }

        fn set_active<'a>(
            &'a mut self,
            slot: &'a str,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.inner.set_active(slot)
        }

        fn oem<'a>(
            &'a mut self,
            command: &'a str,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            if self.unlock_on_vx_unlock && command == "vx-unlock" {
                self.state.lock().unwrap().set_var(LOCKED_VAR.to_string(), "no".to_string());
            }
            self.inner.oem(command)
        }

        fn oem_with_timeout<'a>(
            &'a mut self,
            command: &'a str,
            timeout: Duration,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.inner.oem_with_timeout(command, timeout)
        }

        fn supports_gbl_async_tasks(&self) -> bool {
            self.inner.supports_gbl_async_tasks()
        }

        fn stream<'a>(
            &'a mut self,
            partition_name: &'a str,
            stream_command: StreamCommand,
            listener: &'a Sender<UploadProgress>,
            timeout: Duration,
        ) -> BoxFuture<'a, std::result::Result<(), FastbootError>> {
            self.stream_chunk_sizes.push(stream_command.length_bytes().get());
            self.inner.stream(partition_name, stream_command, listener, timeout)
        }
    }

    fn build_valid_unlock_credential_zip(product_id_hash: &[u8; 32]) -> NamedTempFile {
        let zip_file = NamedTempFile::new().unwrap();
        let file = std::fs::File::create(zip_file.path()).unwrap();
        let mut zip = ZipWriter::new(file);
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        zip.start_file("puk.pem", opts).unwrap();
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{TEST_ATX_PUK_PKCS8_B64}\n-----END PRIVATE KEY-----\n"
        );
        zip.write_all(pem.as_bytes()).unwrap();

        let pik_cert = vec![0xAAu8; 1620];
        zip.start_file("pik_certificate.bin", opts).unwrap();
        zip.write_all(&pik_cert).unwrap();

        let mut puk_cert = vec![0u8; 1620];
        // Matches CERT_SUBJECT_OFFSET (4 + 1032) and CERT_SUBJECT_LENGTH (32) in common/crypto.rs.
        puk_cert[1036..1068].copy_from_slice(product_id_hash);
        zip.start_file("puk_certificate.bin", opts).unwrap();
        zip.write_all(&puk_cert).unwrap();

        zip.finish().unwrap();
        zip_file
    }

    fn build_unlock_challenge_bytes(product_id_hash: &[u8; 32]) -> Vec<u8> {
        let mut buf = vec![0u8; 52];
        LittleEndian::write_u32(&mut buf[..4], 1);
        buf[4..36].copy_from_slice(product_id_hash);
        buf[36..52].copy_from_slice(&[0x5Au8; 16]);
        buf
    }

    fn extract_milestones(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .filter_map(|ev| match ev {
                Event::FlashPartitionFinished { partition_name, .. } => {
                    Some(format!("flash:{partition_name}"))
                }
                Event::RebootStarted => Some("reboot_bootloader".to_string()),
                _ => None,
            })
            .collect()
    }

    #[fuchsia::test]
    async fn test_flash_target_bootloader_reboot_deduplicates_set_active() {
        let bl = NamedTempFile::new().unwrap();
        let prod = NamedTempFile::new().unwrap();
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(REVISION_VAR.to_string(), "rev-b4".to_string());
            s.set_var(IS_USERSPACE_VAR.to_string(), "no".to_string());
            s.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
        }

        let plan = FlashPlan::new(
            Some("fuchsia".to_string()),
            vec![
                FlashOp::VerifyHardware { hw_revision: "rev".to_string(), product_matches: vec![] },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "bootloader".to_string(),
                    image: bl.path().to_path_buf(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::NotUserspaceFastboot,
                    ops: vec![
                        FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                        FlashOp::RebootBootloader,
                    ],
                },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: prod.path().to_path_buf(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::UserspaceFastboot,
                    ops: vec![FlashOp::RebootBootloader],
                },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ],
        );

        let (tx, mut rx) = mpsc::channel(64);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        drop(tx);

        let mut events = vec![];
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(matches!(
            events.first(),
            Some(Event::FlashProduct { product_name, partition_count: 2 })
                if product_name == "fuchsia"
        ));
        assert_eq!(
            extract_milestones(&events),
            vec!["flash:bootloader", "reboot_bootloader", "flash:zircon_a"]
        );

        let s = state.lock().unwrap();
        assert_eq!(s.bootloader_reboots, 1);
        assert_eq!(s.set_actives, vec!["a".to_string()]);
        assert_eq!(s.continue_boots, 1);
    }

    #[fuchsia::test]
    async fn test_flash_target_userspace_fastboot_reboots_after_product_partitions() {
        let bl = NamedTempFile::new().unwrap();
        let prod = NamedTempFile::new().unwrap();
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(IS_USERSPACE_VAR.to_string(), "yes".to_string());
            s.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
        }

        let plan = FlashPlan::new(
            Some("fuchsia".to_string()),
            vec![
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "bootloader".to_string(),
                    image: bl.path().to_path_buf(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::NotUserspaceFastboot,
                    ops: vec![
                        FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                        FlashOp::RebootBootloader,
                    ],
                },
                FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: prod.path().to_path_buf(),
                    condition: None,
                }]),
                FlashOp::When {
                    condition: TargetCondition::UserspaceFastboot,
                    ops: vec![FlashOp::RebootBootloader],
                },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::ContinueBoot,
            ],
        );

        let (tx, mut rx) = mpsc::channel(64);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        drop(tx);

        let mut events = vec![];
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert_eq!(
            extract_milestones(&events),
            vec!["flash:bootloader", "flash:zircon_a", "reboot_bootloader"]
        );

        let s = state.lock().unwrap();
        assert_eq!(s.bootloader_reboots, 1);
        assert_eq!(s.set_actives, vec!["a".to_string()]);
        assert_eq!(s.continue_boots, 1);
    }

    #[fuchsia::test]
    async fn test_flash_target_skips_resolving_unmatched_conditional_partitions() {
        let matched_img = NamedTempFile::new().unwrap();
        let unmatched_file = CountingFile::missing();
        let matched_file = CountingFile::existing(matched_img.path().to_path_buf());

        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var("var1".to_string(), "nope".to_string());
            s.set_var("var2".to_string(), "yes".to_string());
            s.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
        }

        let plan = FlashPlan::new(
            Some("prod".to_string()),
            vec![FlashOp::FlashPartitions(vec![
                PartitionFlash {
                    name: "skipped_part".to_string(),
                    image: unmatched_file.clone(),
                    condition: Some(VariableCondition {
                        variable: "var1".to_string(),
                        value: "match".to_string(),
                    }),
                },
                PartitionFlash {
                    name: "flashed_part".to_string(),
                    image: matched_file.clone(),
                    condition: Some(VariableCondition {
                        variable: "var2".to_string(),
                        value: "yes".to_string(),
                    }),
                },
            ])],
        );

        let (tx, mut rx) = mpsc::channel(64);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        drop(tx);

        assert_eq!(unmatched_file.resolves(), 0);
        assert_eq!(matched_file.resolves(), 1);

        let mut flashed = vec![];
        while let Some(ev) = rx.recv().await {
            if let Event::FlashPartition { partition_name } = ev {
                flashed.push(partition_name);
            }
        }
        assert_eq!(flashed, vec!["flashed_part".to_string()]);
    }

    #[fuchsia::test]
    async fn test_flash_target_unlock_and_lock_modes() {
        let (state, mut proxy) = RecordingFastboot::new();
        let product_id_hash = [0x42u8; 32];
        proxy.unlock_challenge = Some(build_unlock_challenge_bytes(&product_id_hash));
        proxy.unlock_on_vx_unlock = true;
        let valid_cred = build_valid_unlock_credential_zip(&product_id_hash);

        let (tx, mut rx) = mpsc::channel(64);

        // V1 RequireUnlocked fails when locked.
        state.lock().unwrap().set_var(LOCKED_VAR.to_string(), "yes".to_string());
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::RequireUnlocked),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::UnlockRequired));

        // Locked Unlock(IfLocked) with empty creds fails with MissingCredentials.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Unlock {
                credentials: vec![],
                mode: UnlockMode::IfLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::MissingCredentials));

        // Locked Unlock(RequireLocked) with empty creds fails with MissingCredentials.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Unlock {
                credentials: vec![],
                mode: UnlockMode::RequireLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::MissingCredentials));

        // Locked Unlock(IfLocked) with valid creds runs unlock_device_files and omits UnlockEvent::Done.
        flash_target(
            &FlashPlan::single(FlashOp::Unlock {
                credentials: vec![valid_cred.path().to_path_buf()],
                mode: UnlockMode::IfLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();
        let mut if_locked_events = vec![];
        while let Ok(ev) = rx.try_recv() {
            if let Event::Unlock(u) = ev {
                if_locked_events.push(u);
            }
        }
        assert!(if_locked_events.iter().any(|u| matches!(u, UnlockEvent::FoundCredentials(_))));
        assert!(!if_locked_events.iter().any(|u| matches!(u, UnlockEvent::Done)));

        // V1 RequireUnlocked succeeds when unlocked.
        flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::RequireUnlocked),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();

        // V2+ Unlock(IfLocked) with empty creds succeeds if device is ALREADY unlocked.
        flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Unlock {
                credentials: vec![],
                mode: UnlockMode::IfLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();

        // Unlock(RequireLocked) fails with AlreadyUnlocked if not locked.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Unlock {
                credentials: vec![valid_cred.path().to_path_buf()],
                mode: UnlockMode::RequireLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::AlreadyUnlocked));

        // Locked Unlock(RequireLocked) with valid creds unlocks and emits UnlockEvent::Done.
        state.lock().unwrap().set_var(LOCKED_VAR.to_string(), "yes".to_string());
        flash_target(
            &FlashPlan::single(FlashOp::Unlock {
                credentials: vec![valid_cred.path().to_path_buf()],
                mode: UnlockMode::RequireLocked,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();
        let mut require_locked_events = vec![];
        while let Ok(ev) = rx.try_recv() {
            if let Event::Unlock(u) = ev {
                require_locked_events.push(u);
            }
        }
        assert!(require_locked_events.iter().any(|u| matches!(u, UnlockEvent::Done)));

        // Lock(IfUnlocked) sends oem vx-lock when unlocked...
        let oem_before_lock = state.lock().unwrap().oem_commands.len();
        flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Lock { mode: LockMode::IfUnlocked }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();
        {
            let s = state.lock().unwrap();
            assert_eq!(s.oem_commands.len(), oem_before_lock + 1);
            assert_eq!(s.oem_commands.last().unwrap(), "oem vx-lock");
        }

        // ...and skips oem vx-lock when already locked.
        state.lock().unwrap().set_var(LOCKED_VAR.to_string(), "yes".to_string());
        let oem_while_locked = state.lock().unwrap().oem_commands.len();
        flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Lock { mode: LockMode::IfUnlocked }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(state.lock().unwrap().oem_commands.len(), oem_while_locked);

        // Lock(RequireUnlockedAndLockable) rejects already-locked devices.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Lock {
                mode: LockMode::RequireUnlockedAndLockable,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::AlreadyLocked));

        // Lock(RequireUnlockedAndLockable) rejects ephemeral devices.
        {
            let mut s = state.lock().unwrap();
            s.set_var(LOCKED_VAR.to_string(), "no".to_string());
            s.set_var("vx-unlockable".to_string(), "ephemeral".to_string());
        }
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Lock {
                mode: LockMode::RequireUnlockedAndLockable,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::CannotLockEphemeral));

        // Lock(RequireUnlockedAndLockable) succeeds when unlocked and lockable.
        state.lock().unwrap().set_var("vx-unlockable".to_string(), "yes".to_string());
        let oem_before_explicit_lock = state.lock().unwrap().oem_commands.len();
        flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Lock {
                mode: LockMode::RequireUnlockedAndLockable,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap();
        {
            let s = state.lock().unwrap();
            assert_eq!(s.oem_commands.len(), oem_before_explicit_lock + 1);
            assert_eq!(s.oem_commands.last().unwrap(), "oem vx-lock");
        }
    }

    #[fuchsia::test]
    async fn test_flash_target_boot_emits_no_flash_product_event() {
        let mut zbi = NamedTempFile::new().unwrap();
        zbi.write_all(b"ANDROID!preformatted_bootimg").unwrap();
        zbi.flush().unwrap();
        let vbmeta = CountingFile::missing();

        let (state, mut proxy) = setup();
        // Explicitly set `product_name: Some(...)` to exercise product announcement suppression.
        let plan = FlashPlan::new(
            Some("fuchsia".to_string()),
            vec![FlashOp::Boot {
                zbi: CountingFile::existing(zbi.path().to_path_buf()),
                vbmeta: Some(vbmeta.clone()),
            }],
        );

        let (tx, mut rx) = mpsc::channel(32);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        drop(tx);

        // vbmeta should not be resolved when zbi already has ANDROID! header.
        assert_eq!(vbmeta.resolves(), 0);
        while let Some(ev) = rx.recv().await {
            assert!(!matches!(
                ev,
                Event::FlashProduct { .. }
                    | Event::FlashPartition { .. }
                    | Event::FlashPartitionFinished { .. }
            ));
        }

        let s = state.lock().unwrap();
        assert_eq!(s.boots, 1);
        assert_eq!(s.staged_files.len(), 1);
        assert_eq!(s.staged_files[0], zbi.path().to_str().unwrap());
    }

    #[fuchsia::test]
    async fn test_flash_target_boot_raw_zbi_with_vbmeta() {
        let mut zbi = NamedTempFile::new().unwrap();
        zbi.write_all(b"raw-zbi-payload").unwrap();
        zbi.flush().unwrap();
        let mut vbmeta_tmp = NamedTempFile::new().unwrap();
        vbmeta_tmp.write_all(b"-vbmeta-payload").unwrap();
        vbmeta_tmp.flush().unwrap();

        let zbi_file = CountingFile::existing(zbi.path().to_path_buf());
        let vbmeta_file = CountingFile::existing(vbmeta_tmp.path().to_path_buf());

        let (state, mut proxy) = RecordingFastboot::new();
        let plan = FlashPlan::single(FlashOp::Boot {
            zbi: zbi_file.clone(),
            vbmeta: Some(vbmeta_file.clone()),
        });

        let (tx, _rx) = mpsc::channel(32);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();

        assert_eq!(zbi_file.resolves(), 1);
        assert_eq!(vbmeta_file.resolves(), 1);
        assert_eq!(state.lock().unwrap().boots, 1);
        assert_eq!(proxy.staged_contents.len(), 1);
        let (staged_path, staged_bytes) = &proxy.staged_contents[0];
        assert!(staged_path.ends_with("bootimg.bin"), "unexpected staged path: {staged_path}");
        assert_eq!(&staged_bytes[..8], b"ANDROID!");
        // 4096-byte Android v4 header followed by concatenated ZBI + vbmeta bytes.
        let expected_payload = b"raw-zbi-payload-vbmeta-payload";
        assert_eq!(&staged_bytes[4096..4096 + expected_payload.len()], expected_payload);
    }

    #[fuchsia::test]
    async fn test_flash_target_upload_file_staged_inline_and_overflow() {
        let mut ssh_file = NamedTempFile::new().unwrap();
        ssh_file.write_all(b"ssh-ed25519 AAAA").unwrap();
        ssh_file.flush().unwrap();
        let oem_file = NamedTempFile::new().unwrap();

        let (state, mut proxy) = setup();
        let plan = FlashPlan::new(
            None,
            vec![
                FlashOp::UploadFile {
                    file: oem_file.path().to_path_buf(),
                    method: UploadMethod::Staged { command: "oem-stage-cmd".to_string() },
                },
                FlashOp::UploadFile {
                    file: ssh_file.path().to_path_buf(),
                    method: UploadMethod::Inline {
                        command_prefix: "add-key=".to_string(),
                        command_max_length: 64,
                        init_command: Some("init-key".to_string()),
                        finalize_command: Some("done-key".to_string()),
                    },
                },
            ],
        );

        let (tx, _rx) = mpsc::channel(32);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();

        {
            let s = state.lock().unwrap();
            assert_eq!(s.staged_files.len(), 1);
            assert_eq!(s.oem_commands[0], "oem oem-stage-cmd");
            assert_eq!(s.oem_commands[1], "oem init-key");
            assert!(s.oem_commands[2].starts_with("oem add-key="));
            assert_eq!(s.oem_commands.last().unwrap(), "oem done-key");
        }

        // Inline upload whose prefix leaves no room for data returns InlineUploadOverflow.
        let overflow_plan = FlashPlan::single(FlashOp::UploadFile {
            file: ssh_file.path().to_path_buf(),
            method: UploadMethod::Inline {
                command_prefix: "add-key=".to_string(),
                command_max_length: 12,
                init_command: None,
                finalize_command: None,
            },
        });
        let err = flash_target(&overflow_plan, &mut proxy, &FlashConfig::default(), &tx)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            FfxFastbootError::InlineUploadOverflow { prefix, max_len: 12 } if prefix == "add-key="
        ));
    }

    #[fuchsia::test]
    async fn test_flash_target_reboot_fastboot_oem_and_erase_modes() {
        let (state, mut proxy) = RecordingFastboot::new();
        proxy.erase_failures.insert(
            "missing_part".to_string(),
            EraseFailure::PartitionFailed("partition not found".to_string()),
        );
        proxy.erase_failures.insert(
            "transport_part".to_string(),
            EraseFailure::TransportError("broken pipe".to_string()),
        );

        let plan = FlashPlan::<PathBuf>::new(
            Some("fuchsia".to_string()),
            vec![
                FlashOp::RebootFastboot,
                FlashOp::Oem { command: "custom-cmd".to_string() },
                FlashOp::Erase { partition: "ok_part".to_string(), ignore_failure: false },
                FlashOp::Erase { partition: "missing_part".to_string(), ignore_failure: true },
            ],
        );
        let (tx, mut rx) = mpsc::channel(32);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        drop(tx);

        let mut events = vec![];
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }
        assert!(events.iter().any(|ev| matches!(ev, Event::RebootFastbootStarted)));
        assert!(events.iter().any(|ev| matches!(
            ev,
            Event::Oem { oem_command } if oem_command == "custom-cmd"
        )));
        assert_eq!(state.lock().unwrap().fastboot_reboots, 1);
        assert_eq!(state.lock().unwrap().oem_commands, vec!["oem custom-cmd"]);
        assert_eq!(proxy.erased_partitions, vec!["ok_part", "missing_part"]);

        // ErasePartitionFailed propagates when ignore_failure is false.
        let (tx2, _rx2) = mpsc::channel(16);
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Erase {
                partition: "missing_part".to_string(),
                ignore_failure: false,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx2,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            FfxFastbootError::Interface(FastbootError::ErasePartitionFailed { .. })
        ));

        // Transport errors propagate even when ignore_failure is true.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::Erase {
                partition: "transport_part".to_string(),
                ignore_failure: true,
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx2,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::Interface(FastbootError::UnexpectedReply { .. })));
    }

    #[fuchsia::test]
    async fn test_flash_target_variable_equals_and_nested_when_depth_and_slot_switching() {
        let (state, mut proxy) = RecordingFastboot::new();
        {
            let mut s = state.lock().unwrap();
            s.set_var("outer".to_string(), "1".to_string());
            s.set_var("mid".to_string(), "2".to_string());
            s.set_var("inner".to_string(), "3".to_string());
            s.set_var("skipped".to_string(), "no".to_string());
        }

        let plan = FlashPlan::<PathBuf>::new(
            None,
            vec![
                // Depth-3 nested When with ops before and after each nested block to verify order.
                FlashOp::When {
                    condition: TargetCondition::VariableEquals(VariableCondition {
                        variable: "outer".to_string(),
                        value: "1".to_string(),
                    }),
                    ops: vec![
                        FlashOp::Oem { command: "outer-before".to_string() },
                        FlashOp::When {
                            condition: TargetCondition::VariableEquals(VariableCondition {
                                variable: "mid".to_string(),
                                value: "2".to_string(),
                            }),
                            ops: vec![
                                FlashOp::Oem { command: "mid-before".to_string() },
                                FlashOp::When {
                                    condition: TargetCondition::VariableEquals(VariableCondition {
                                        variable: "inner".to_string(),
                                        value: "3".to_string(),
                                    }),
                                    ops: vec![FlashOp::Oem { command: "inner-leaf".to_string() }],
                                },
                                FlashOp::When {
                                    condition: TargetCondition::VariableEquals(VariableCondition {
                                        variable: "skipped".to_string(),
                                        value: "yes".to_string(),
                                    }),
                                    ops: vec![FlashOp::Oem { command: "must-not-run".to_string() }],
                                },
                                FlashOp::Oem { command: "mid-after".to_string() },
                            ],
                        },
                        FlashOp::Oem { command: "outer-after".to_string() },
                    ],
                },
                // EnsureSlotActive: a (erase_misc=false) -> a (erase_misc=true, no-op)
                //   -> b (erase_misc=true) -> a (erase_misc=false).
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: false },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: true },
                FlashOp::EnsureSlotActive { slot: "b".to_string(), erase_misc: true },
                FlashOp::EnsureSlotActive { slot: "a".to_string(), erase_misc: false },
            ],
        );

        let (tx, _rx) = mpsc::channel(32);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();

        {
            let s = state.lock().unwrap();
            assert_eq!(
                s.oem_commands,
                vec![
                    "oem outer-before",
                    "oem mid-before",
                    "oem inner-leaf",
                    "oem mid-after",
                    "oem outer-after",
                ]
            );
            assert_eq!(s.set_actives, vec!["a", "b", "a"]);
        }
        // Only the `b` activation had `erase_misc: true`; the repeated `a` was skipped.
        assert_eq!(proxy.erased_partitions, vec!["misc"]);

        // VariableEquals propagates missing-variable errors.
        let err = flash_target(
            &FlashPlan::<PathBuf>::single(FlashOp::When {
                condition: TargetCondition::VariableEquals(VariableCondition {
                    variable: "missing_var".to_string(),
                    value: "expected".to_string(),
                }),
                ops: vec![],
            }),
            &mut proxy,
            &FlashConfig::default(),
            &tx,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, FfxFastbootError::Interface(FastbootError::GetVariableError { .. })));
    }

    #[fuchsia::test]
    async fn test_flash_config_streaming_overrides_empty_batch_and_transport_error() {
        let mut img = NamedTempFile::new().unwrap();
        let data: Vec<u8> = (0..8192).map(|i| (i % 251) as u8).collect();
        img.write_all(&data).unwrap();
        img.flush().unwrap();

        // 1. Empty / all-skipped batch skips getvar:stream-segment-size entirely.
        {
            let (state, mut proxy) = RecordingFastboot::new();
            state.lock().unwrap().set_var("cond".to_string(), "no".to_string());
            let plan = FlashPlan::new(
                Some("fuchsia".to_string()),
                vec![FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "skipped".to_string(),
                    image: img.path().to_path_buf(),
                    condition: Some(VariableCondition {
                        variable: "cond".to_string(),
                        value: "yes".to_string(),
                    }),
                }])],
            );
            let (tx, _rx) = mpsc::channel(16);
            flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
            assert_eq!(state.lock().unwrap().get_var_call_count(STREAM_SEGMENT_SIZE), (false, 0));
        }

        // 2. streaming_flash: false skips getvar:stream-segment-size and uses standard flash.
        {
            let (state, mut proxy) = RecordingFastboot::new();
            state.lock().unwrap().set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "16384".to_string());
            let plan = FlashPlan::new(
                Some("fuchsia".to_string()),
                vec![FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: img.path().to_path_buf(),
                    condition: None,
                }])],
            );
            let cfg = FlashConfig { streaming_flash: false, ..Default::default() };
            let (tx, _rx) = mpsc::channel(16);
            flash_target(&plan, &mut proxy, &cfg, &tx).await.unwrap();
            assert_eq!(state.lock().unwrap().get_var_call_count(STREAM_SEGMENT_SIZE), (false, 0));
            assert!(proxy.stream_chunk_sizes.is_empty());
        }

        // 3. Transport error on getvar:stream-segment-size propagates rather than falling back.
        {
            let (state, mut proxy) = RecordingFastboot::new();
            state.lock().unwrap().fail_get_var(STREAM_SEGMENT_SIZE, "usb disconnected");
            let plan = FlashPlan::new(
                Some("fuchsia".to_string()),
                vec![FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: img.path().to_path_buf(),
                    condition: None,
                }])],
            );
            let (tx, _rx) = mpsc::channel(16);
            let err =
                flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap_err();
            assert!(matches!(
                err,
                FfxFastbootError::Interface(FastbootError::UnexpectedReply { .. })
            ));
        }

        // 4. stream_max_chunk_bytes and override_max_download_size take effect on streaming path.
        {
            let (state, mut proxy) = RecordingFastboot::new();
            {
                let mut s = state.lock().unwrap();
                // 4 KiB segment size, 16 KiB partition size, 0 partition start (all hex).
                s.set_var(STREAM_SEGMENT_SIZE.to_string(), "0x1000".to_string());
                s.set_var(format!("{PARTITION_SIZE}:zircon_a"), "0x4000".to_string());
                s.set_var(format!("{PARTITION_START}:zircon_a"), "0x0".to_string());
            }
            let plan = FlashPlan::new(
                Some("fuchsia".to_string()),
                vec![FlashOp::FlashPartitions(vec![PartitionFlash {
                    name: "zircon_a".to_string(),
                    image: img.path().to_path_buf(),
                    condition: None,
                }])],
            );
            let cfg = FlashConfig {
                streaming_flash: true,
                stream_max_chunk_bytes: Some(4096),
                override_max_download_size: NonZeroU64::new(65536),
                ..Default::default()
            };
            let (tx, _rx) = mpsc::channel(32);
            flash_target(&plan, &mut proxy, &cfg, &tx).await.unwrap();
            // override_max_download_size prevents querying max-download-size from target.
            assert_eq!(state.lock().unwrap().get_var_call_count(MAX_DOWNLOAD_SIZE_VAR), (false, 0));
            // 8192-byte image capped at 4096-byte chunks -> two 4096-byte stream commands.
            assert_eq!(proxy.stream_chunk_sizes, vec![4096, 4096]);
        }
    }

    #[fuchsia::test]
    async fn test_flash_target_gbl_async_brackets_entire_partition_batch() {
        let p1 = NamedTempFile::new().unwrap();
        let p2 = NamedTempFile::new().unwrap();
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(VERSION_GBL_VAR.to_string(), "gbl.2026".to_string());
            s.set_var(MAX_DOWNLOAD_SIZE_VAR.to_string(), "8192".to_string());
        }

        let plan = FlashPlan::new(
            Some("fuchsia".to_string()),
            vec![FlashOp::FlashPartitions(vec![
                PartitionFlash {
                    name: "p1".to_string(),
                    image: p1.path().to_path_buf(),
                    condition: None,
                },
                PartitionFlash {
                    name: "p2".to_string(),
                    image: p2.path().to_path_buf(),
                    condition: None,
                },
            ])],
        );

        let (tx, _rx) = mpsc::channel(64);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();

        let s = state.lock().unwrap();
        assert_eq!(
            s.oem_commands,
            vec![
                format!("oem {GBL_ENABLE_ASYNC_TASK_COMMAND}"),
                format!("oem {GBL_SYNC_TASKS_COMMAND}"),
                format!("oem {GBL_DISABLE_ASYNC_TASK_COMMAND}"),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_flash_target_verify_hardware_does_not_announce_product_on_mismatch() {
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(REVISION_VAR.to_string(), "wrong".to_string());
            s.set_var(PRODUCT_VAR.to_string(), "wrong_prod".to_string());
        }
        let plan = FlashPlan::<PathBuf>::new(
            Some("fuchsia".to_string()),
            vec![FlashOp::VerifyHardware {
                hw_revision: "expected".to_string(),
                product_matches: vec!["ok_prod".to_string()],
            }],
        );
        let (tx, mut rx) = mpsc::channel(16);
        let err = flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap_err();
        drop(tx);
        assert!(matches!(err, FfxFastbootError::HardwareMismatch { .. }));
        assert!(rx.recv().await.is_none());
    }

    #[fuchsia::test]
    async fn test_flash_target_verify_hardware_matches_product_list_and_unlock_missing_creds() {
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(REVISION_VAR.to_string(), "wrong_rev".to_string());
            s.set_var(PRODUCT_VAR.to_string(), "ok_prod".to_string());
            s.set_var(LOCKED_VAR.to_string(), "yes".to_string());
        }
        let plan = FlashPlan::<PathBuf>::new(
            Some("fuchsia".to_string()),
            vec![
                FlashOp::VerifyHardware {
                    hw_revision: "expected".to_string(),
                    product_matches: vec!["ok_prod".to_string()],
                },
                FlashOp::Unlock { credentials: vec![], mode: UnlockMode::IfLocked },
            ],
        );
        let (tx, _rx) = mpsc::channel(16);
        let err = flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap_err();
        assert!(matches!(err, FfxFastbootError::MissingCredentials));
    }

    #[test]
    fn test_flash_config_default_matches_ffx_defaults() {
        let cfg = FlashConfig::default();
        assert_eq!(cfg.min_timeout_secs, 60);
        assert_eq!(cfg.timeout_rate_mb_per_second, 2.0);
        assert!(cfg.streaming_flash);
        assert_eq!(cfg.stream_max_chunk_bytes, None);
        assert_eq!(cfg.override_max_download_size, None);
    }

    #[fuchsia::test]
    async fn test_flash_target_when_does_not_announce_product_before_condition_or_verify() {
        let (state, mut proxy) = setup();
        {
            let mut s = state.lock().unwrap();
            s.set_var(REVISION_VAR.to_string(), "wrong".to_string());
            s.set_var(PRODUCT_VAR.to_string(), "wrong_prod".to_string());
        }

        // Case 1: Condition evaluates to an error (missing variable) -> no FlashProduct emitted.
        let plan_cond_err = FlashPlan::<PathBuf>::new(
            Some("fuchsia".to_string()),
            vec![FlashOp::When {
                condition: TargetCondition::VariableEquals(VariableCondition {
                    variable: "missing-var".to_string(),
                    value: "yes".to_string(),
                }),
                ops: vec![],
            }],
        );
        let (tx, mut rx) = mpsc::channel(16);
        assert!(
            flash_target(&plan_cond_err, &mut proxy, &FlashConfig::default(), &tx).await.is_err()
        );
        drop(tx);
        assert!(rx.recv().await.is_none());

        // Case 2: VerifyHardware wrapped in When fails -> no FlashProduct emitted.
        let plan_verify_err = FlashPlan::<PathBuf>::new(
            Some("fuchsia".to_string()),
            vec![FlashOp::When {
                condition: TargetCondition::NotUserspaceFastboot,
                ops: vec![FlashOp::VerifyHardware {
                    hw_revision: "expected".to_string(),
                    product_matches: vec![],
                }],
            }],
        );
        let (tx, mut rx) = mpsc::channel(16);
        let err = flash_target(&plan_verify_err, &mut proxy, &FlashConfig::default(), &tx)
            .await
            .unwrap_err();
        drop(tx);
        assert!(matches!(err, FfxFastbootError::HardwareMismatch { .. }));
        assert!(rx.recv().await.is_none());
    }

    #[fuchsia::test]
    async fn test_flash_target_ensure_slot_active_misc_erase_error_handling() {
        // ErasePartitionFailed on "misc" is ignored and set_active proceeds.
        let (state, mut proxy) = RecordingFastboot::new();
        proxy
            .erase_failures
            .insert("misc".to_string(), EraseFailure::PartitionFailed("unsupported".to_string()));
        let plan = FlashPlan::<PathBuf>::single(FlashOp::EnsureSlotActive {
            slot: "a".to_string(),
            erase_misc: true,
        });
        let (tx, _rx) = mpsc::channel(16);
        flash_target(&plan, &mut proxy, &FlashConfig::default(), &tx).await.unwrap();
        assert_eq!(state.lock().unwrap().set_actives, vec!["a".to_string()]);

        // Non-ErasePartitionFailed error (e.g. transport error) is propagated without set_active.
        let (state2, mut proxy2) = RecordingFastboot::new();
        proxy2
            .erase_failures
            .insert("misc".to_string(), EraseFailure::TransportError("usb reset".to_string()));
        let (tx2, _rx2) = mpsc::channel(16);
        let err =
            flash_target(&plan, &mut proxy2, &FlashConfig::default(), &tx2).await.unwrap_err();
        assert!(matches!(err, FfxFastbootError::Interface(FastbootError::UnexpectedReply { .. })));
        assert!(state2.lock().unwrap().set_actives.is_empty());
    }
}
