// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Iris [`BootManager`] implementation backed by the `devinfo` partition.

use crate::devinfo::{
    DEVINFO_PARTITION_NAME, IRIS_DEVINFO_HEADER_SIZE, IrisAbData, IrisSlotState, SlotIndex,
};
use async_trait::async_trait;
use fidl_next_fuchsia_paver as fpaver;
use futures::lock::Mutex;
use paver_core::block::boot_manager_open_partition;
use paver_core::boot_manager::{BootManager, parse_current_configuration};
use paver_core::partition::PartitionClient;
use std::rc::Rc;

/// [`BootManager`] implementation for Iris backed by `devinfo` A/B metadata.
pub struct IrisBootManager {
    current_configuration: fpaver::Configuration,
    devinfo_client: Box<dyn PartitionClient>,
    // Serializes `devinfo` reads and writes across concurrent `FindBootManager` connections.
    lock: Rc<Mutex<()>>,
}

impl std::fmt::Debug for IrisBootManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrisBootManager")
            .field("current_configuration", &self.current_configuration)
            .finish_non_exhaustive()
    }
}

impl IrisBootManager {
    /// Creates an [`IrisBootManager`] from structured configuration, opening the `devinfo`
    /// partition under `/block/bootmanager` and sharing `lock` across connections to serialize
    /// metadata access.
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
        Ok(Self { current_configuration, devinfo_client: Box::new(devinfo_client), lock })
    }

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
impl BootManager for IrisBootManager {
    async fn query_current_configuration(&mut self) -> Result<fpaver::Configuration, zx::Status> {
        Ok(self.current_configuration)
    }

    async fn query_active_configuration(&mut self) -> Result<fpaver::Configuration, zx::Status> {
        // Reports `devinfo`'s view only; UFS `bBootLunEn` takes precedence as the source of truth
        // at boot.
        let _guard = self.lock.lock().await;
        let ab_data = self.read_devinfo().await?;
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
        _configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/588443180): Implement write operations in follow-up CL.
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn set_configuration_unbootable(
        &mut self,
        _configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/588443180): Implement write operations in follow-up CL.
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn set_configuration_healthy(
        &mut self,
        _configuration: fpaver::Configuration,
    ) -> Result<(), zx::Status> {
        // TODO(https://fxbug.dev/588443180): Implement write operations in follow-up CL.
        Err(zx::Status::NOT_SUPPORTED)
    }

    async fn set_one_shot_recovery(&mut self) -> Result<(), zx::Status> {
        log::warn!("IrisBootManager::set_one_shot_recovery not supported on iris");
        Err(zx::Status::NOT_SUPPORTED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devinfo::{
        IRIS_ABR_METADATA_OFFSET, IRIS_ABR_METADATA_SIZE, IRIS_DEVINFO_MAGIC, IRIS_MAX_RETRY_COUNT,
        IrisSlotData,
    };
    use std::cell::{Cell, RefCell};
    use zerocopy::IntoBytes as _;

    const TEST_DEVINFO_SIZE: usize = 8192;

    #[derive(Clone)]
    struct FakeDevinfoPartition {
        data: Rc<RefCell<Vec<u8>>>,
        read_error: Rc<Cell<Option<zx::Status>>>,
    }

    impl FakeDevinfoPartition {
        fn new_raw(magic: u32, ab_data: IrisAbData) -> Self {
            let mut buf = vec![0x5au8; TEST_DEVINFO_SIZE];
            buf[..4].copy_from_slice(&magic.to_le_bytes());
            buf[IRIS_ABR_METADATA_OFFSET..IRIS_ABR_METADATA_OFFSET + IRIS_ABR_METADATA_SIZE]
                .copy_from_slice(ab_data.as_bytes());
            Self { data: Rc::new(RefCell::new(buf)), read_error: Rc::new(Cell::new(None)) }
        }

        fn new(ab_data: IrisAbData) -> Self {
            Self::new_raw(IRIS_DEVINFO_MAGIC, ab_data)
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
            _vmo: &zx::Vmo,
            _vmo_offset: u64,
            _dev_offset: u64,
            _size: u64,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        async fn flush(&self) -> Result<(), zx::Status> {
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
    ) -> IrisBootManager {
        IrisBootManager {
            current_configuration: current,
            devinfo_client: Box::new(devinfo.clone()),
            lock: Rc::new(Mutex::new(())),
        }
    }

    #[fuchsia::test]
    async fn test_invalid_devinfo_magic_returns_bad_state() {
        let devinfo = FakeDevinfoPartition::new_raw(0, IrisAbData::default());
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo);

        assert_eq!(bm.query_active_configuration().await, Err(zx::Status::BAD_STATE));
        assert_eq!(
            bm.query_configuration_status(fpaver::Configuration::A).await,
            Err(zx::Status::BAD_STATE)
        );
    }

    #[fuchsia::test]
    async fn test_devinfo_read_error_returns_io() {
        let devinfo = FakeDevinfoPartition::new(IrisAbData::default());
        devinfo.read_error.set(Some(zx::Status::PEER_CLOSED));
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo);

        assert_eq!(bm.query_active_configuration().await, Err(zx::Status::IO));
    }

    #[fuchsia::test]
    async fn test_query_configurations() {
        let ab = make_ab_data(slot(0, false, true, true), slot(2, false, false, false));
        let devinfo = FakeDevinfoPartition::new(ab);
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo);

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
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo);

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
    async fn test_both_slots_unbootable() {
        let ab = make_ab_data(slot(0, true, false, false), slot(0, true, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);
        let mut bm = new_test_bm(fpaver::Configuration::Recovery, &devinfo);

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
        let mut bm = new_test_bm(fpaver::Configuration::A, &devinfo);

        assert_eq!(bm.set_one_shot_recovery().await, Err(zx::Status::NOT_SUPPORTED));
    }

    #[fuchsia::test]
    async fn test_query_final_boot_attempt_uses_current_configuration() {
        let ab = make_ab_data(slot(0, true, false, false), slot(0, false, false, true));
        let devinfo = FakeDevinfoPartition::new(ab);

        let mut bm_b = new_test_bm(fpaver::Configuration::B, &devinfo);
        let status_b = bm_b
            .query_configuration_status_and_boot_attempts(fpaver::Configuration::B)
            .await
            .expect("query B while booted on B");
        assert_eq!(status_b.status, Some(fpaver::ConfigurationStatus::Pending));
        assert_eq!(status_b.boot_attempts, Some(IRIS_MAX_RETRY_COUNT));
        assert_eq!(status_b.unbootable_reason, None);

        let mut bm_a = new_test_bm(fpaver::Configuration::A, &devinfo);
        assert_eq!(
            bm_a.query_configuration_status(fpaver::Configuration::B).await,
            Ok(fpaver::ConfigurationStatus::Unbootable)
        );
    }
}
