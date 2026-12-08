// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Iris [`BootManager`] implementation backed by the `devinfo` partition and UFS `bBootLunEn`.

use crate::devinfo::{
    DEVINFO_PARTITION_NAME, IRIS_ABR_METADATA_OFFSET, IRIS_DEVINFO_HEADER_SIZE, IrisAbData,
    IrisSlotState, SlotIndex,
};
use crate::ufs::{ServiceUfsBootLunController, UfsBootLunController};
use async_trait::async_trait;
use fidl_next_fuchsia_paver as fpaver;
use futures::lock::Mutex;
use paver_core::block::boot_manager_open_partition;
use paver_core::boot_manager::{BootManager, parse_current_configuration};
use paver_core::partition::PartitionClient;
use std::rc::Rc;
use zerocopy::IntoBytes as _;

/// [`BootManager`] implementation for Iris using `devinfo` A/B metadata and UFS `bBootLunEn`.
pub struct IrisBootManager<U = ServiceUfsBootLunController> {
    current_configuration: fpaver::Configuration,
    devinfo_client: Box<dyn PartitionClient>,
    ufs_controller: U,
    // Serializes read-modify-write updates across the `devinfo` partition and UFS `bBootLunEn`
    // attribute across concurrent `FindBootManager` connections.
    lock: Rc<Mutex<()>>,
}

impl<U> std::fmt::Debug for IrisBootManager<U> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrisBootManager")
            .field("current_configuration", &self.current_configuration)
            .finish_non_exhaustive()
    }
}

impl IrisBootManager<ServiceUfsBootLunController> {
    /// Creates an [`IrisBootManager`] from structured configuration, opening the `devinfo`
    /// partition under `/block/bootmanager` and sharing `lock` across connections to serialize
    /// read-modify-write updates.
    ///
    /// # Errors
    ///
    /// - Returns `Err(zx::Status::NOT_SUPPORTED)` if `config` does not specify a supported current
    ///   boot slot.
    /// - Propagates any error from [`boot_manager_open_partition`] when opening `devinfo`.
    pub async fn from_config(
        config: &paver_core::PaverConfig,
        lock: Rc<Mutex<()>>,
    ) -> Result<Self, zx::Status> {
        let current_configuration = parse_current_configuration(config)?;
        let devinfo_client = boot_manager_open_partition(DEVINFO_PARTITION_NAME).await?;
        Ok(Self {
            current_configuration,
            devinfo_client: Box::new(devinfo_client),
            ufs_controller: ServiceUfsBootLunController,
            lock,
        })
    }
}

impl<U: UfsBootLunController> IrisBootManager<U> {
    async fn read_devinfo(&self) -> Result<IrisAbData, zx::Status> {
        let mut header_bytes = [0u8; IRIS_DEVINFO_HEADER_SIZE];
        self.devinfo_client.read_at(&mut header_bytes, 0).await.map_err(|status| {
            log::error!(status:?; "Failed to read devinfo partition");
            zx::Status::IO
        })?;
        IrisAbData::parse_header(&header_bytes).inspect_err(|status| {
            log::error!(status:?; "Failed to parse devinfo header");
        })
    }

    /// Writes and flushes `devinfo` when changed, then updates UFS `bBootLunEn` if `devinfo`
    /// changed or `bBootLunEn` does not already match `active_slot`.
    ///
    /// `bBootLunEn` takes precedence and is the source of truth for the active slot, so it is
    /// committed last without rolling back `devinfo` on error.
    async fn sync_ab_data(
        &self,
        old_ab_data: IrisAbData,
        ab_data: IrisAbData,
        active_slot: SlotIndex,
    ) -> Result<(), zx::Status> {
        if ab_data != old_ab_data {
            self.devinfo_client
                .write_at(ab_data.as_bytes(), IRIS_ABR_METADATA_OFFSET as u64)
                .await
                .map_err(|status| {
                    log::error!(status:?; "Failed to write devinfo partition");
                    zx::Status::IO
                })?;
            self.devinfo_client.flush().await.map_err(|status| {
                log::error!(status:?; "Failed to flush devinfo partition");
                zx::Status::IO
            })?;
            self.ufs_controller.set_active_slot(active_slot).await
        } else if self.ufs_controller.active_slot().await != Ok(Some(active_slot)) {
            self.ufs_controller.set_active_slot(active_slot).await
        } else {
            Ok(())
        }
    }

    async fn configuration_state(
        &self,
        configuration: fpaver::Configuration,
    ) -> Result<IrisSlotState, zx::Status> {
        let slot_index = SlotIndex::try_from(configuration)?;
        let _guard = self.lock.lock().await;
        let ab_data = self.read_devinfo().await?;
        Ok(ab_data.slot_state(slot_index, self.current_configuration))
    }
}

#[async_trait(?Send)]
impl<U: UfsBootLunController> BootManager for IrisBootManager<U> {
    async fn query_current_configuration(&mut self) -> Result<fpaver::Configuration, zx::Status> {
        Ok(self.current_configuration)
    }

    async fn query_active_configuration(&mut self) -> Result<fpaver::Configuration, zx::Status> {
        let _guard = self.lock.lock().await;
        let mut ab_data = self.read_devinfo().await?;
        // Best effort to match the bootloader's next-boot behavior without writing back to
        // `devinfo`: override the in-memory `active` bit from UFS `bBootLunEn` when valid, or
        // fall back to `devinfo` if `bBootLunEn` is disabled (`None`) or unreadable.
        match self.ufs_controller.active_slot().await {
            Ok(Some(ufs_slot)) => {
                let devinfo_slot = ab_data.last_set_active_slot();
                if ufs_slot != devinfo_slot {
                    log::warn!(
                        ufs_slot:?,
                        devinfo_slot:?;
                        "UFS bBootLunEn disagrees with devinfo active slot; using UFS"
                    );
                    ab_data.slot_mut(ufs_slot).set_active(true);
                    ab_data.slot_mut(ufs_slot.other()).set_active(false);
                }
            }
            Ok(None) => {}
            Err(status) => {
                log::warn!(status:?; "Failed to read UFS bBootLunEn; falling back to devinfo");
            }
        }
        ab_data.active_bootable_slot().map(Into::into).ok_or(zx::Status::NOT_SUPPORTED)
    }

    async fn query_configuration_last_set_active(
        &mut self,
    ) -> Result<fpaver::Configuration, zx::Status> {
        let _guard = self.lock.lock().await;
        let ab_data = self.read_devinfo().await?;
        Ok(ab_data.last_set_active_slot().into())
    }

    async fn query_configuration_status(
        &mut self,
        configuration: fpaver::Configuration,
    ) -> Result<fpaver::ConfigurationStatus, zx::Status> {
        Ok(self.configuration_state(configuration).await?.into())
    }

    async fn query_configuration_status_and_boot_attempts(
        &mut self,
        configuration: fpaver::Configuration,
    ) -> Result<fpaver::BootManagerQueryConfigurationStatusAndBootAttemptsResponse, zx::Status>
    {
        let response = match self.configuration_state(configuration).await? {
            IrisSlotState::Healthy => {
                fpaver::BootManagerQueryConfigurationStatusAndBootAttemptsResponse {
                    status: Some(fpaver::ConfigurationStatus::Healthy),
                    boot_attempts: None,
                    unbootable_reason: None,
                }
            }
            IrisSlotState::Pending { boot_attempts } => {
                fpaver::BootManagerQueryConfigurationStatusAndBootAttemptsResponse {
                    status: Some(fpaver::ConfigurationStatus::Pending),
                    boot_attempts: Some(boot_attempts),
                    unbootable_reason: None,
                }
            }
            IrisSlotState::Unbootable => {
                fpaver::BootManagerQueryConfigurationStatusAndBootAttemptsResponse {
                    status: Some(fpaver::ConfigurationStatus::Unbootable),
                    boot_attempts: None,
                    // On-disk Iris `devinfo` metadata does not persist unbootable reasons.
                    unbootable_reason: Some(fpaver::UnbootableReason::None),
                }
            }
        };
        Ok(response)
    }

    async fn set_configuration_active(
        &mut self,
        configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        let config_num = u32::from(configuration);
        log::info!("Setting configuration {config_num} as active");

        let slot_index = SlotIndex::try_from(configuration)?;
        let _guard = self.lock.lock().await;
        let old_ab_data = self.read_devinfo().await?;
        let mut ab_data = old_ab_data;

        ab_data.mark_slot_active(slot_index);
        self.sync_ab_data(old_ab_data, ab_data, slot_index).await?;

        log::info!("Set active configuration to {config_num}");
        Ok(())
    }

    async fn set_configuration_unbootable(
        &mut self,
        configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        let config_num = u32::from(configuration);
        log::info!("Setting configuration {config_num} as unbootable");

        let slot_index = SlotIndex::try_from(configuration)?;
        let _guard = self.lock.lock().await;
        let old_ab_data = self.read_devinfo().await?;
        let mut ab_data = old_ab_data;

        let active_slot = ab_data.mark_slot_unbootable(slot_index);
        self.sync_ab_data(old_ab_data, ab_data, active_slot).await?;

        // Load-bearing log message in the firmware test suite.
        log::info!("Set {config_num} configuration as unbootable");
        Ok(())
    }

    async fn set_configuration_healthy(
        &mut self,
        configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        let config_num = u32::from(configuration);
        log::info!("Setting configuration {config_num} as healthy");

        let slot_index = SlotIndex::try_from(configuration)?;
        let _guard = self.lock.lock().await;
        let old_ab_data = self.read_devinfo().await?;
        let mut ab_data = old_ab_data;

        let from_unbootable_ok =
            ab_data.is_final_boot_attempt(slot_index, self.current_configuration);
        if from_unbootable_ok {
            log::info!("Last boot attempt; allowing unbootable -> success");
        }

        let active_slot =
            ab_data.mark_slot_healthy(slot_index, from_unbootable_ok).inspect_err(|_| {
                log::error!("Cannot mark unbootable configuration {config_num} as healthy")
            })?;
        self.sync_ab_data(old_ab_data, ab_data, active_slot).await?;

        // Load-bearing log message in the firmware test suite.
        log::info!("Set configuration {config_num} healthy");
        Ok(())
    }

    async fn set_one_shot_recovery(&mut self) -> Result<(), zx::Status> {
        log::warn!("IrisBootManager::set_one_shot_recovery not supported on iris");
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn flush(&mut self) -> Result<(), zx::Status> {
        // `sync_ab_data` already flushes every metadata change; re-flush under `lock` to
        // serialize with concurrent RMW updates and uphold the `BootManager.Flush` contract.
        let _guard = self.lock.lock().await;
        self.devinfo_client.flush().await.map_err(|status| {
            log::error!(status:?; "Failed to flush devinfo partition");
            zx::Status::IO
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devinfo::{
        IRIS_ABR_METADATA_SIZE, IRIS_DEVINFO_MAGIC, IRIS_MAX_RETRY_COUNT, IrisSlotData,
    };
    use futures::channel::oneshot;
    use std::cell::{Cell, RefCell};

    const TEST_DEVINFO_SIZE: usize = 8192;

    #[derive(Clone)]
    struct FakeDevinfoPartition {
        data: Rc<RefCell<Vec<u8>>>,
        read_error: Rc<Cell<Option<zx::Status>>>,
        write_error: Rc<Cell<Option<zx::Status>>>,
        flush_error: Rc<Cell<Option<zx::Status>>>,
        flushes: Rc<Cell<u32>>,
    }

    impl FakeDevinfoPartition {
        fn new_raw(magic: u32, ab_data: IrisAbData) -> Self {
            let mut buf = vec![0x5au8; TEST_DEVINFO_SIZE];
            buf[..4].copy_from_slice(&magic.to_le_bytes());
            buf[IRIS_ABR_METADATA_OFFSET..IRIS_ABR_METADATA_OFFSET + IRIS_ABR_METADATA_SIZE]
                .copy_from_slice(ab_data.as_bytes());
            Self {
                data: Rc::new(RefCell::new(buf)),
                read_error: Rc::new(Cell::new(None)),
                write_error: Rc::new(Cell::new(None)),
                flush_error: Rc::new(Cell::new(None)),
                flushes: Rc::new(Cell::new(0)),
            }
        }

        fn new(ab_data: IrisAbData) -> Self {
            Self::new_raw(IRIS_DEVINFO_MAGIC, ab_data)
        }

        fn bytes(&self) -> Vec<u8> {
            self.data.borrow().clone()
        }

        fn ab_data(&self) -> IrisAbData {
            IrisAbData::parse_header(&self.data.borrow()).expect("valid devinfo in fake partition")
        }
    }

    #[async_trait(?Send)]
    impl PartitionClient for FakeDevinfoPartition {
        fn partition_size(&self) -> Result<u64, zx::Status> {
            Ok(self.data.borrow().len() as u64)
        }

        async fn read_vmo(
            &self,
            vmo: &zx::Vmo,
            vmo_offset: u64,
            dev_offset: u64,
            size: u64,
        ) -> Result<(), zx::Status> {
            if let Some(err) = self.read_error.get() {
                return Err(err);
            }
            let start = dev_offset as usize;
            let end = start + size as usize;
            vmo.write(&self.data.borrow()[start..end], vmo_offset)
        }

        async fn write_vmo(
            &self,
            vmo: &zx::Vmo,
            vmo_offset: u64,
            dev_offset: u64,
            size: u64,
        ) -> Result<(), zx::Status> {
            if let Some(err) = self.write_error.get() {
                return Err(err);
            }
            let start = dev_offset as usize;
            let end = start + size as usize;
            vmo.read(&mut self.data.borrow_mut()[start..end], vmo_offset)
        }

        async fn flush(&self) -> Result<(), zx::Status> {
            if let Some(err) = self.flush_error.get() {
                return Err(err);
            }
            self.flushes.set(self.flushes.get() + 1);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeUfsController {
        active: Cell<Option<SlotIndex>>,
        read_error: Cell<Option<zx::Status>>,
        set_calls: RefCell<Vec<SlotIndex>>,
        set_error: Cell<Option<zx::Status>>,
    }

    impl FakeUfsController {
        fn new() -> Rc<Self> {
            Rc::new(Self::default())
        }

        fn set_calls(&self) -> Vec<SlotIndex> {
            self.set_calls.borrow().clone()
        }
    }

    impl UfsBootLunController for Rc<FakeUfsController> {
        async fn active_slot(&self) -> Result<Option<SlotIndex>, zx::Status> {
            if let Some(status) = self.read_error.get() {
                return Err(status);
            }
            Ok(self.active.get())
        }

        async fn set_active_slot(&self, slot: SlotIndex) -> Result<(), zx::Status> {
            self.set_calls.borrow_mut().push(slot);
            if let Some(status) = self.set_error.get() {
                return Err(status);
            }
            self.active.set(Some(slot));
            Ok(())
        }
    }

    fn slot(retry_count: u8, unbootable: bool, successful: bool, active: bool) -> IrisSlotData {
        let mut slot_data = IrisSlotData::default();
        slot_data.set_retry_count(retry_count);
        slot_data.set_unbootable(unbootable);
        slot_data.set_successful(successful);
        slot_data.set_active(active);
        slot_data
    }

    fn make_ab_data(slot_a: IrisSlotData, slot_b: IrisSlotData) -> IrisAbData {
        let mut ab = IrisAbData::default();
        *ab.slot_mut(SlotIndex::A) = slot_a;
        *ab.slot_mut(SlotIndex::B) = slot_b;
        ab
    }

    fn new_test_bm(
        current: fpaver::Configuration,
        devinfo: &FakeDevinfoPartition,
        ufs: &Rc<FakeUfsController>,
    ) -> IrisBootManager<Rc<FakeUfsController>> {
        IrisBootManager {
            current_configuration: current,
            devinfo_client: Box::new(devinfo.clone()),
            ufs_controller: Rc::clone(ufs),
            lock: Rc::new(Mutex::new(())),
        }
    }

    #[fuchsia::test]
    async fn test_invalid_devinfo_magic_returns_bad_state() {
        let devinfo = FakeDevinfoPartition::new_raw(0, IrisAbData::default());
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Err(zx::Status::BAD_STATE));
        assert_eq!(
            bm.query_configuration_status(fpaver::Configuration::A).await,
            Err(zx::Status::BAD_STATE)
        );
        assert_eq!(
            bm.set_configuration_active(fpaver::Configuration::B).await,
            Err(zx::Status::BAD_STATE)
        );
        assert!(ufs.set_calls().is_empty());
    }

    #[fuchsia::test]
    async fn test_devinfo_read_error_returns_io() {
        let devinfo = FakeDevinfoPartition::new(IrisAbData::default());
        devinfo.read_error.set(Some(zx::Status::PEER_CLOSED));
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Err(zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_query_configurations() {
        let ab = make_ab_data(slot(0, false, true, true), slot(2, false, false, false));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_current_configuration().await, Ok(fpaver::Configuration::A));
        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::A));
        assert_eq!(bm.query_configuration_last_set_active().await, Ok(fpaver::Configuration::A));
        assert_eq!(
            bm.query_configuration_status(fpaver::Configuration::A).await,
            Ok(fpaver::ConfigurationStatus::Healthy)
        );

        let status_a = bm
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::A)
            .await
            .expect("query A");
        assert_eq!(status_a.status, Some(fpaver::ConfigurationStatus::Healthy));
        assert_eq!(status_a.boot_attempts, None);
        assert_eq!(status_a.unbootable_reason, None);

        let status_b = bm
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::B)
            .await
            .expect("query B");
        assert_eq!(status_b.status, Some(fpaver::ConfigurationStatus::Pending));
        assert_eq!(status_b.boot_attempts, Some(1));
        assert_eq!(status_b.unbootable_reason, None);
    }

    #[fuchsia::test]
    async fn test_queries_reject_recovery() {
        let devinfo = FakeDevinfoPartition::new(IrisAbData::default());
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(
            bm.query_configuration_status(fpaver::Configuration::Recovery).await,
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            bm.query_configuration_status_and_boot_attempts(fpaver::Configuration::Recovery).await,
            Err(zx::Status::INVALID_ARGS)
        );
    }

    #[fuchsia::test]
    async fn test_setters_reject_recovery() {
        let devinfo = FakeDevinfoPartition::new(IrisAbData::default());
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_active(fpaver::Configuration::Recovery).await,
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            bm.set_configuration_unbootable(fpaver::Configuration::Recovery).await,
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(
            bm.set_configuration_healthy(fpaver::Configuration::Recovery).await,
            Err(zx::Status::INVALID_ARGS)
        );
        assert!(ufs.set_calls().is_empty());
    }

    #[fuchsia::test]
    async fn test_query_active_configuration_prefers_ufs_boot_lun() {
        let both_bootable = make_ab_data(slot(0, false, true, false), slot(3, false, false, true));
        let devinfo = FakeDevinfoPartition::new(both_bootable);
        let ufs = FakeUfsController::new();
        ufs.active.set(Some(SlotIndex::A));
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::A));
    }

    #[fuchsia::test]
    async fn test_query_active_configuration_falls_back_when_ufs_disabled() {
        let both_bootable = make_ab_data(slot(0, false, true, false), slot(3, false, false, true));
        let devinfo = FakeDevinfoPartition::new(both_bootable);
        let ufs = FakeUfsController::new();
        ufs.active.set(None);
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::B));
    }

    #[fuchsia::test]
    async fn test_query_active_configuration_falls_back_on_ufs_read_error() {
        let both_bootable = make_ab_data(slot(0, false, true, false), slot(3, false, false, true));
        let devinfo = FakeDevinfoPartition::new(both_bootable);
        let ufs = FakeUfsController::new();
        ufs.read_error.set(Some(zx::Status::BAD_STATE));
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::B));
    }

    #[fuchsia::test]
    async fn test_query_active_configuration_skips_unbootable_ufs_slot() {
        let a_unbootable = make_ab_data(slot(0, true, false, false), slot(0, false, true, true));
        let devinfo = FakeDevinfoPartition::new(a_unbootable);
        let ufs = FakeUfsController::new();
        ufs.active.set(Some(SlotIndex::A));
        let mut bm = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::B));
    }

    #[fuchsia::test]
    async fn test_set_configuration_active_persists_offset_48_and_flushes() {
        let ab = make_ab_data(slot(0, false, true, true), slot(0, true, false, false));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        bm.set_configuration_active(fpaver::Configuration::B).await.expect("set B active");
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B]);
        assert_eq!(devinfo.flushes.get(), 1);

        bm.flush().await.expect("flush");
        assert_eq!(devinfo.flushes.get(), 2);

        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::B));
        assert_eq!(bm.query_configuration_last_set_active().await, Ok(fpaver::Configuration::B));

        // Verify bytes outside `[48..56)` in `devinfo` were not modified.
        let raw_buf = devinfo.bytes();
        assert_eq!(&raw_buf[4..IRIS_ABR_METADATA_OFFSET], &[0x5au8; IRIS_ABR_METADATA_OFFSET - 4]);
        assert_eq!(
            &raw_buf[IRIS_ABR_METADATA_OFFSET + IRIS_ABR_METADATA_SIZE..],
            &[0x5au8; TEST_DEVINFO_SIZE - IRIS_ABR_METADATA_OFFSET - IRIS_ABR_METADATA_SIZE]
        );
    }

    #[fuchsia::test]
    async fn test_set_configuration_unbootable_switches_ufs_and_persists() {
        let ab = make_ab_data(slot(0, false, true, false), slot(3, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        let mut bm1 = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);

        bm1.set_configuration_unbootable(fpaver::Configuration::B).await.expect("set B unbootable");
        assert_eq!(ufs.set_calls(), vec![SlotIndex::A]);
        assert_eq!(bm1.query_active_configuration().await, Ok(fpaver::Configuration::A));

        // Repeated call when metadata is already unbootable skips redundant UFS/disk writes.
        bm1.set_configuration_unbootable(fpaver::Configuration::B)
            .await
            .expect("set B unbootable again");
        assert_eq!(ufs.set_calls(), vec![SlotIndex::A]);

        // Persisted `unbootable` flag reports `UnbootableReason::None` (since `devinfo` does not
        // store reasons) and rejects `set_configuration_healthy` even on a separate connection.
        let mut bm2 = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);
        let status_b = bm2
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::B)
            .await
            .expect("query B on bm2");
        assert_eq!(status_b.status, Some(fpaver::ConfigurationStatus::Unbootable));
        assert_eq!(status_b.unbootable_reason, Some(fpaver::UnbootableReason::None));
        assert_eq!(
            bm2.set_configuration_healthy(fpaver::Configuration::B).await,
            Err(zx::Status::INVALID_ARGS)
        );

        // Reactivating B clears the persisted `unbootable` flag across connections.
        bm2.set_configuration_active(fpaver::Configuration::B).await.expect("reactivate B");
        assert_eq!(
            bm1.query_configuration_status(fpaver::Configuration::B).await,
            Ok(fpaver::ConfigurationStatus::Pending)
        );
    }

    #[fuchsia::test]
    async fn test_set_configuration_healthy_persists_and_handles_final_boot_attempt() {
        // Final boot attempt on B (retry_count = 0, !unbootable) while A is unbootable.
        let ab = make_ab_data(slot(0, true, false, false), slot(0, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);

        let status_b = bm
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::B)
            .await
            .expect("query B");
        assert_eq!(status_b.status, Some(fpaver::ConfigurationStatus::Pending));
        assert_eq!(status_b.boot_attempts, Some(IRIS_MAX_RETRY_COUNT));

        assert_eq!(
            bm.set_configuration_healthy(fpaver::Configuration::A).await,
            Err(zx::Status::INVALID_ARGS)
        );

        bm.set_configuration_healthy(fpaver::Configuration::B).await.expect("set B healthy");
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B]);
        assert_eq!(
            bm.query_configuration_status(fpaver::Configuration::B).await,
            Ok(fpaver::ConfigurationStatus::Healthy)
        );

        // Re-marking healthy when metadata is unchanged skips redundant writes.
        bm.set_configuration_healthy(fpaver::Configuration::B).await.expect("set B healthy again");
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B]);
    }

    #[fuchsia::test]
    async fn test_both_slots_unbootable() {
        let ab = make_ab_data(slot(0, true, false, false), slot(0, true, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::Recovery, &devinfo, &ufs);

        assert_eq!(bm.query_active_configuration().await, Err(zx::Status::NOT_SUPPORTED));
        assert_eq!(bm.query_configuration_last_set_active().await, Ok(fpaver::Configuration::B));
        let status_a = bm
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::A)
            .await
            .expect("query A");
        assert_eq!(status_a.status, Some(fpaver::ConfigurationStatus::Unbootable));
        assert_eq!(status_a.boot_attempts, None);
        assert_eq!(status_a.unbootable_reason, Some(fpaver::UnbootableReason::None));
    }

    #[fuchsia::test]
    async fn test_set_one_shot_recovery_unsupported() {
        let devinfo = FakeDevinfoPartition::new(IrisAbData::default());
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(bm.set_one_shot_recovery().await, Err(zx::Status::NOT_SUPPORTED));
    }

    #[fuchsia::test]
    async fn test_query_final_boot_attempt_uses_current_configuration() {
        let ab = make_ab_data(slot(0, true, false, false), slot(0, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();

        let mut bm_b = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);
        let status_b = bm_b
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::B)
            .await
            .expect("query B while booted on B");
        assert_eq!(status_b.status, Some(fpaver::ConfigurationStatus::Pending));
        assert_eq!(status_b.boot_attempts, Some(IRIS_MAX_RETRY_COUNT));
        assert_eq!(status_b.unbootable_reason, None);

        let mut bm_a = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);
        assert_eq!(
            bm_a.query_configuration_status(fpaver::Configuration::B).await,
            Ok(fpaver::ConfigurationStatus::Unbootable)
        );
    }

    #[fuchsia::test]
    async fn test_devinfo_write_error_returns_io_and_skips_ufs() {
        let initial_ab = make_ab_data(slot(0, false, true, true), slot(0, true, false, false));
        let devinfo = FakeDevinfoPartition::new(initial_ab);
        devinfo.write_error.set(Some(zx::Status::PEER_CLOSED));
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_active(fpaver::Configuration::B).await,
            Err(zx::Status::IO)
        );
        assert!(ufs.set_calls().is_empty());
        assert_eq!(devinfo.flushes.get(), 0);
        assert_eq!(devinfo.ab_data(), initial_ab);
    }

    #[fuchsia::test]
    async fn test_devinfo_flush_error_returns_io_and_skips_ufs() {
        let initial_ab = make_ab_data(slot(0, false, true, true), slot(0, true, false, false));
        let devinfo = FakeDevinfoPartition::new(initial_ab);
        devinfo.flush_error.set(Some(zx::Status::IO_REFUSED));
        let ufs = FakeUfsController::new();
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_active(fpaver::Configuration::B).await,
            Err(zx::Status::IO)
        );
        assert!(ufs.set_calls().is_empty());
        assert_eq!(bm.flush().await, Err(zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_ufs_set_active_slot_error_propagates_and_retry_resyncs() {
        let initial_ab = make_ab_data(slot(0, false, true, true), slot(0, true, false, false));
        let devinfo = FakeDevinfoPartition::new(initial_ab);
        let ufs = FakeUfsController::new();
        ufs.active.set(Some(SlotIndex::A));
        ufs.set_error.set(Some(zx::Status::BAD_STATE));
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_active(fpaver::Configuration::B).await,
            Err(zx::Status::BAD_STATE)
        );
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(devinfo.ab_data().active_bootable_slot(), Some(SlotIndex::B));
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B]);
        // `bBootLunEn` is still A, so active configuration continues to report A.
        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::A));

        // Retrying re-syncs `bBootLunEn` without rewriting unchanged `devinfo`.
        ufs.set_error.set(None);
        bm.set_configuration_active(fpaver::Configuration::B).await.expect("retry set B active");
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B, SlotIndex::B]);
        assert_eq!(bm.query_active_configuration().await, Ok(fpaver::Configuration::B));
    }

    #[fuchsia::test]
    async fn test_set_configuration_unbootable_retry_resyncs_ufs() {
        let ab = make_ab_data(slot(0, false, true, false), slot(3, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        ufs.active.set(Some(SlotIndex::B));
        ufs.set_error.set(Some(zx::Status::BAD_STATE));
        let mut bm = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_unbootable(fpaver::Configuration::B).await,
            Err(zx::Status::BAD_STATE)
        );
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(ufs.set_calls(), vec![SlotIndex::A]);

        // Retry with `devinfo` already updated must still re-sync stale `bBootLunEn`.
        ufs.set_error.set(None);
        bm.set_configuration_unbootable(fpaver::Configuration::B)
            .await
            .expect("retry set B unbootable");
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(ufs.set_calls(), vec![SlotIndex::A, SlotIndex::A]);
        assert_eq!(ufs.active.get(), Some(SlotIndex::A));
    }

    #[fuchsia::test]
    async fn test_set_configuration_healthy_retry_resyncs_ufs() {
        let ab = make_ab_data(slot(0, true, false, false), slot(2, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let ufs = FakeUfsController::new();
        ufs.active.set(Some(SlotIndex::A));
        ufs.set_error.set(Some(zx::Status::BAD_STATE));
        let mut bm = new_test_bm(fpaver::Configuration::B, &devinfo, &ufs);

        assert_eq!(
            bm.set_configuration_healthy(fpaver::Configuration::B).await,
            Err(zx::Status::BAD_STATE)
        );
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B]);

        // Retry with `devinfo` already updated must still re-sync stale `bBootLunEn`.
        ufs.set_error.set(None);
        bm.set_configuration_healthy(fpaver::Configuration::B).await.expect("retry set B healthy");
        assert_eq!(devinfo.flushes.get(), 1);
        assert_eq!(ufs.set_calls(), vec![SlotIndex::B, SlotIndex::B]);
        assert_eq!(ufs.active.get(), Some(SlotIndex::B));
    }

    #[fuchsia::test]
    async fn test_concurrent_rmw_and_query_serialize_on_lock() {
        struct PausedWritePartition {
            inner: FakeDevinfoPartition,
            write_started_tx: RefCell<Option<oneshot::Sender<()>>>,
            allow_write_finish_rx: RefCell<Option<oneshot::Receiver<()>>>,
        }

        #[async_trait(?Send)]
        impl PartitionClient for PausedWritePartition {
            fn partition_size(&self) -> Result<u64, zx::Status> {
                self.inner.partition_size()
            }

            async fn read_vmo(
                &self,
                vmo: &zx::Vmo,
                vmo_offset: u64,
                dev_offset: u64,
                size: u64,
            ) -> Result<(), zx::Status> {
                self.inner.read_vmo(vmo, vmo_offset, dev_offset, size).await
            }

            async fn write_vmo(
                &self,
                vmo: &zx::Vmo,
                vmo_offset: u64,
                dev_offset: u64,
                size: u64,
            ) -> Result<(), zx::Status> {
                self.inner.write_vmo(vmo, vmo_offset, dev_offset, size).await?;
                if let Some(tx) = self.write_started_tx.borrow_mut().take() {
                    let _ = tx.send(());
                }
                let rx = self.allow_write_finish_rx.borrow_mut().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                Ok(())
            }

            async fn flush(&self) -> Result<(), zx::Status> {
                self.inner.flush().await
            }
        }

        let initial_ab = make_ab_data(slot(0, false, true, true), slot(0, true, false, false));
        let devinfo = FakeDevinfoPartition::new(initial_ab);
        let (write_started_tx, write_started_rx) = oneshot::channel();
        let (allow_write_finish_tx, allow_write_finish_rx) = oneshot::channel();
        let paused_devinfo = PausedWritePartition {
            inner: devinfo.clone(),
            write_started_tx: RefCell::new(Some(write_started_tx)),
            allow_write_finish_rx: RefCell::new(Some(allow_write_finish_rx)),
        };

        let ufs = FakeUfsController::new();
        let shared_lock = Rc::new(Mutex::new(()));
        let mut bm1 = IrisBootManager {
            current_configuration: fpaver::Configuration::A,
            devinfo_client: Box::new(paused_devinfo),
            ufs_controller: Rc::clone(&ufs),
            lock: Rc::clone(&shared_lock),
        };
        let mut bm2 = IrisBootManager {
            current_configuration: fpaver::Configuration::A,
            devinfo_client: Box::new(devinfo.clone()),
            ufs_controller: Rc::clone(&ufs),
            lock: Rc::clone(&shared_lock),
        };
        let mut bm3 = IrisBootManager {
            current_configuration: fpaver::Configuration::A,
            devinfo_client: Box::new(devinfo.clone()),
            ufs_controller: Rc::clone(&ufs),
            lock: shared_lock,
        };

        let (set_res, ()) =
            futures::join!(bm1.set_configuration_active(fpaver::Configuration::B), async {
                // Wait until `bm1` has written Slot B active to `devinfo` (before `flush`).
                write_started_rx.await.expect("bm1 entered write_vmo");
                assert_eq!(devinfo.flushes.get(), 0);

                // Concurrent query and flush on sibling managers must block on the shared lock
                // rather than observing unflushed state.
                let mut query_fut = std::pin::pin!(bm2.query_active_configuration());
                let mut flush_fut = std::pin::pin!(bm3.flush());
                assert!(futures::poll!(&mut query_fut).is_pending());
                assert!(futures::poll!(&mut flush_fut).is_pending());

                allow_write_finish_tx.send(()).expect("release bm1 write_vmo");
                assert_eq!(query_fut.await, Ok(fpaver::Configuration::B));
                assert!(devinfo.flushes.get() >= 1);
                flush_fut.await.expect("bm3 flush");
                assert_eq!(devinfo.flushes.get(), 2);
            });
        set_res.expect("bm1 set B active");
    }
}
