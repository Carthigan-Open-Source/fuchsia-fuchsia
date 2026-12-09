// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `fuchsia.hardware.bootslot/Device` server for UFS boot-LU selection (`bBootLunEn`, UFS 4.0
//! section 13.1, section 13.2.3, and Table 14.28).

use crate::DriverMmio;
use crate::constants::{BOOT_LUN_A, BOOT_LUN_B, BOOT_LUN_DISABLED, LU_ENABLED};
use crate::device_manager::DiscoveredUnit;
use crate::inspect::DeviceFlags;
use crate::query::{Attribute, QueryUpiu};
use crate::transfer_request_processor::{ClientTransactionGuard, TransferRequestProcessor};
use fidl_fuchsia_hardware_bootslot as fbootslot;
use futures::StreamExt;
use futures::lock::Mutex as AsyncMutex;
use log::{info, warn};
use mmio::Mmio;
use std::fmt;
use std::sync::Arc;

/// Computes the bitmask of enabled boot logical units from the discovered Unit Descriptors
/// (UFS 4.0 sections 10.8.5 and 13.2.3): bit 0 for Boot LU A (`0x01`), bit 1 for Boot LU B
/// (`0x02`).
pub fn enabled_boot_lun_mask(units: &[DiscoveredUnit]) -> u8 {
    let mut mask = 0u8;
    for unit in units {
        if unit.descriptor.lu_enable != LU_ENABLED {
            continue;
        }
        let boot_lun_id = u32::from(unit.descriptor.boot_lun_id);
        if boot_lun_id == BOOT_LUN_A || boot_lun_id == BOOT_LUN_B {
            mask |= 1u8 << (boot_lun_id - 1);
        }
    }
    mask
}

/// Server for `fuchsia.hardware.bootslot/Device`, published only when `bBootEnable` is `0x01`
/// (bootable) or `0x02` (UFS 4.1 permanent-bootable).
pub struct UfsBootSlotServer<M: Mmio = DriverMmio> {
    processor: Arc<TransferRequestProcessor<M>>,
    flags: Arc<DeviceFlags>,
    /// Bitmask of enabled boot LUs discovered at startup:
    /// bit 0 -> `bBootLunID == 0x01` (`Slot::A`), bit 1 -> `bBootLunID == 0x02` (`Slot::B`).
    enabled_boot_lun_mask: u8,
    /// Serializes concurrent `SetActiveSlot` and `UfsServer` flag/attribute writes and Inspect
    /// updates.
    write_lock: Arc<AsyncMutex<()>>,
}

impl<M: Mmio> fmt::Debug for UfsBootSlotServer<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UfsBootSlotServer")
            .field("enabled_boot_lun_mask", &self.enabled_boot_lun_mask)
            .finish_non_exhaustive()
    }
}

impl<M: Mmio> UfsBootSlotServer<M> {
    /// Creates a `BootSlot` server backed by `processor`, `flags`, shared `write_lock`, and cached
    /// `enabled_boot_lun_mask`.
    pub fn new(
        processor: Arc<TransferRequestProcessor<M>>,
        flags: Arc<DeviceFlags>,
        write_lock: Arc<AsyncMutex<()>>,
        enabled_boot_lun_mask: u8,
    ) -> Self {
        Self { processor, flags, enabled_boot_lun_mask, write_lock }
    }

    /// Serves incoming `fuchsia.hardware.bootslot/Device` requests until `stream` closes.
    pub async fn serve(self: Arc<Self>, mut stream: fbootslot::DeviceRequestStream) {
        while let Some(request) = stream.next().await {
            let request = match request {
                Ok(request) => request,
                Err(err) => {
                    warn!(err:?; "FIDL bootslot DeviceRequestStream error");
                    break;
                }
            };
            match request {
                fbootslot::DeviceRequest::GetActiveSlot { responder } => {
                    let res = self.get_active_slot().await;
                    let _ = responder.send(res.as_ref().map_err(|s| s.into_raw()));
                }
                fbootslot::DeviceRequest::SetActiveSlot { slot, responder } => {
                    let res = self.set_active_slot(slot).await;
                    let _ = responder.send(res.map_err(|s| s.into_raw()));
                }
                fbootslot::DeviceRequest::_UnknownMethod { ordinal, .. } => {
                    warn!(ordinal; "Unknown bootslot Device ordinal");
                }
            }
        }
    }

    async fn send_checked_query(
        &self,
        tx_guard: &ClientTransactionGuard<'_, M>,
        req: &QueryUpiu,
    ) -> Result<QueryUpiu, zx::Status> {
        let resp = tx_guard.send_query_upiu(req).await.map_err(|err| {
            if self.processor.requests().is_closing_or_stopped() {
                zx::Status::BAD_STATE
            } else {
                zx::Status::from(err)
            }
        })?;
        if resp.header.response != 0 {
            warn!(
                opcode = req.opcode,
                idn = req.idn,
                response = resp.header.response;
                "BootSlot query request returned non-zero response"
            );
            return Err(zx::Status::IO);
        }
        Ok(resp)
    }

    async fn read_boot_lun_en(
        &self,
        tx_guard: &ClientTransactionGuard<'_, M>,
    ) -> Result<u32, zx::Status> {
        let req = QueryUpiu::read_attribute(Attribute::BootLunEn, 0);
        Ok(self.send_checked_query(tx_guard, &req).await?.value())
    }

    async fn get_active_slot(&self) -> Result<fbootslot::DeviceGetActiveSlotResponse, zx::Status> {
        let tx_guard = self.processor.begin_bootslot_transaction().await?;
        let boot_lun = self.read_boot_lun_en(&tx_guard).await?;
        let active_slot = match boot_lun {
            BOOT_LUN_DISABLED => None,
            BOOT_LUN_A => Some(fbootslot::Slot::A),
            BOOT_LUN_B => Some(fbootslot::Slot::B),
            other => {
                warn!(
                    boot_lun = other;
                    "Unexpected reserved bBootLunEn attribute value; reporting no active slot"
                );
                None
            }
        };
        Ok(fbootslot::DeviceGetActiveSlotResponse { active_slot, ..Default::default() })
    }

    async fn set_active_slot(&self, slot: fbootslot::Slot) -> Result<(), zx::Status> {
        let target_boot_lun = match slot {
            fbootslot::Slot::A => BOOT_LUN_A,
            fbootslot::Slot::B => BOOT_LUN_B,
            fbootslot::Slot::__SourceBreaking { unknown_ordinal } => {
                warn!(unknown_ordinal; "Unsupported BootSlot value");
                return Err(zx::Status::INVALID_ARGS);
            }
        };
        let slot_bit = 1u8 << (target_boot_lun - 1);
        if (self.enabled_boot_lun_mask & slot_bit) == 0 {
            warn!(
                target_boot_lun,
                enabled_boot_lun_mask = self.enabled_boot_lun_mask;
                "No enabled logical unit configured for requested BootSlot"
            );
            return Err(zx::Status::NOT_FOUND);
        }

        let tx_guard = self.processor.begin_bootslot_transaction().await?;
        let _write = self.write_lock.lock().await;
        let current = self.read_boot_lun_en(&tx_guard).await?;
        self.flags.set_boot_lun_en(current);
        if current == target_boot_lun {
            return Ok(());
        }

        let req = QueryUpiu::write_attribute(Attribute::BootLunEn, 0, target_boot_lun);
        self.send_checked_query(&tx_guard, &req).await?;
        self.flags.set_boot_lun_en(target_boot_lun);
        info!(from = current, to = target_boot_lun; "Updated bBootLunEn");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::ADMIN_SLOT;
    use crate::descriptors::UnitDescriptor;
    use crate::device_manager::DeviceManager;
    use crate::power::{PowerControl, PowerState};
    use crate::power_worker::{PowerWorker, PowerWorkerParams};
    use crate::query::QueryOpcode;
    use crate::quirks::HostQuirks;
    use crate::registers::{HostControllerEnableReg, PowerModeStatus};
    use crate::scsi::StartStopPowerCondition;
    use crate::testing::fake_ufs::{
        HCS_ACTIVE_LINK, HCS_DEVICE_PRESENT, hcs_power_mode_status, uic_hardware,
    };
    use crate::testing::{
        OCS_SUCCESS, answer_admin_query_val, answer_runtime_sleep_entry, answer_sleep_resume,
        answer_system_suspend, create_test_processor, fake_utp, wait_async,
    };
    use crate::upiu::UpiuTransactionCode;
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::{create_proxy, create_proxy_and_stream};
    use fidl_fuchsia_io as fio;
    use fuchsia_async as fasync;
    use fuchsia_component::client::Service;
    use fuchsia_component::server::ServiceFs;
    use fuchsia_inspect::Inspector;
    use mmio::Register as _;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc as sync_mpsc;
    use std::thread;
    use zerocopy::IntoBytes;
    use zerocopy::byteorder::big_endian::U32;

    fn unit_with_boot_id(lun: u8, lu_enable: u8, boot_lun_id: u8) -> DiscoveredUnit {
        DiscoveredUnit {
            lun,
            descriptor: UnitDescriptor { lu_enable, boot_lun_id, ..UnitDescriptor::default() },
        }
    }

    #[fuchsia::test]
    fn test_enabled_boot_lun_mask_ignores_disabled_and_sparse_units() {
        let units = [
            unit_with_boot_id(0, LU_ENABLED, 0),
            unit_with_boot_id(2, LU_ENABLED, BOOT_LUN_A as u8),
            unit_with_boot_id(5, LU_ENABLED, BOOT_LUN_B as u8),
            unit_with_boot_id(6, LU_ENABLED, 0x03),
        ];
        assert_eq!(enabled_boot_lun_mask(&units), 0b11);

        // Disabled Slot B LU must not set bit 1 even with no enabled Slot B LU present.
        let only_a = [
            unit_with_boot_id(1, 0, BOOT_LUN_B as u8),
            unit_with_boot_id(3, LU_ENABLED, BOOT_LUN_A as u8),
        ];
        assert_eq!(enabled_boot_lun_mask(&only_a), 0b01);
    }

    #[fuchsia::test]
    async fn test_bootslot_get_set_fast_path_and_reserved_overwrite() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);

        let inspector = Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);
        let flags = Arc::clone(mgr.flags());

        let boot_lun_attr = Arc::new(AtomicU32::new(BOOT_LUN_A));
        let query_count = Arc::new(AtomicU32::new(0));
        let write_count = Arc::new(AtomicU32::new(0));
        let fail_next_query = Arc::new(AtomicU32::new(0));
        let fail_next_write = Arc::new(AtomicU32::new(0));
        let (stop_tx, stop_rx) = sync_mpsc::channel();

        let attr_for_hw = Arc::clone(&boot_lun_attr);
        let queries_for_hw = Arc::clone(&query_count);
        let writes_for_hw = Arc::clone(&write_count);
        let fail_for_hw = Arc::clone(&fail_next_query);
        let fail_write_for_hw = Arc::clone(&fail_next_write);
        let hardware = thread::spawn(move || {
            while stop_rx.try_recv().is_err() {
                if (utp.regs.load32(crate::registers::UtrListDoorBellReg::OFFSET)
                    & (1u32 << ADMIN_SLOT))
                    == 0
                {
                    thread::sleep(std::time::Duration::from_millis(1));
                    continue;
                }
                queries_for_hw.fetch_add(1, Ordering::AcqRel);
                let req: QueryUpiu = utp.request(ADMIN_SLOT);
                assert_eq!(req.idn, Attribute::BootLunEn as u8);
                let mut resp = req;
                resp.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
                if fail_for_hw.swap(0, Ordering::AcqRel) != 0 {
                    resp.header.response = 0xFE;
                } else if req.opcode == QueryOpcode::ReadAttribute as u8 {
                    resp.value = U32::new(attr_for_hw.load(Ordering::Acquire));
                } else if req.opcode == QueryOpcode::WriteAttribute as u8 {
                    if fail_write_for_hw.swap(0, Ordering::AcqRel) != 0 {
                        resp.header.response = 0xFE;
                    } else {
                        attr_for_hw.store(req.value.get(), Ordering::Release);
                        writes_for_hw.fetch_add(1, Ordering::AcqRel);
                    }
                } else {
                    panic!("Unexpected query opcode {}", req.opcode);
                }
                utp.complete(ADMIN_SLOT, resp.as_bytes(), OCS_SUCCESS);
            }
        });

        let units = [
            unit_with_boot_id(0, LU_ENABLED, BOOT_LUN_A as u8),
            unit_with_boot_id(4, LU_ENABLED, BOOT_LUN_B as u8),
        ];
        let mask = enabled_boot_lun_mask(&units);
        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            flags,
            Arc::new(AsyncMutex::new(())),
            mask,
        ));
        let (proxy, stream) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        let scope = fasync::Scope::new();
        scope.spawn(server.serve(stream));

        // 1. Read initial Slot::A, confirm 1-UPIU fast path refreshes Inspect from 0 -> Slot::A
        //    without writing, switch to Slot::B, and verify repeat Set skips a second write.
        assert_eq!(
            proxy.get_active_slot().await.unwrap(),
            Ok(fbootslot::DeviceGetActiveSlotResponse {
                active_slot: Some(fbootslot::Slot::A),
                ..Default::default()
            })
        );
        assert_eq!(proxy.set_active_slot(fbootslot::Slot::A).await.unwrap(), Ok(()));
        assert_eq!(write_count.load(Ordering::Acquire), 0);
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    attributes: contains {
                        bBootLunEn: u64::from(BOOT_LUN_A),
                    }
                }
            }
        });

        assert_eq!(proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(), Ok(()));
        assert_eq!(write_count.load(Ordering::Acquire), 1);
        assert_eq!(boot_lun_attr.load(Ordering::Acquire), BOOT_LUN_B);
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    attributes: contains {
                        bBootLunEn: u64::from(BOOT_LUN_B),
                    }
                }
            }
        });

        assert_eq!(proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(), Ok(()));
        assert_eq!(write_count.load(Ordering::Acquire), 1);

        // 2. Disabled (0x00) and reserved (0x03, 0xff) values report active_slot: None and do not
        //    block SetActiveSlot from overwriting them.
        for non_slot in [BOOT_LUN_DISABLED, 0x03u32, 0xffu32] {
            boot_lun_attr.store(non_slot, Ordering::Release);
            assert_eq!(
                proxy.get_active_slot().await.unwrap(),
                Ok(fbootslot::DeviceGetActiveSlotResponse {
                    active_slot: None,
                    ..Default::default()
                })
            );
            assert_eq!(proxy.set_active_slot(fbootslot::Slot::A).await.unwrap(), Ok(()));
            assert_eq!(boot_lun_attr.load(Ordering::Acquire), BOOT_LUN_A);
        }
        assert_eq!(write_count.load(Ordering::Acquire), 4);

        // 3. Unknown Slot ordinal is rejected with INVALID_ARGS without issuing any bus traffic.
        let queries_before_invalid = query_count.load(Ordering::Acquire);
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::from_primitive_allow_unknown(99)).await.unwrap(),
            Err(zx::Status::INVALID_ARGS.into_raw())
        );
        assert_eq!(query_count.load(Ordering::Acquire), queries_before_invalid);
        assert_eq!(write_count.load(Ordering::Acquire), 4);

        // 4. Query error maps to ZX_ERR_IO on both GetActiveSlot and SetActiveSlot, and a failed
        //    write leaves Inspect `bBootLunEn` at the previously read slot.
        fail_next_query.store(1, Ordering::Release);
        assert_eq!(proxy.get_active_slot().await.unwrap(), Err(zx::Status::IO.into_raw()));

        fail_next_write.store(1, Ordering::Release);
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(),
            Err(zx::Status::IO.into_raw())
        );
        assert_eq!(boot_lun_attr.load(Ordering::Acquire), BOOT_LUN_A);
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    attributes: contains {
                        bBootLunEn: u64::from(BOOT_LUN_A),
                    }
                }
            }
        });

        drop(proxy);
        scope.join().await;
        stop_tx.send(()).unwrap();
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_bootslot_missing_boot_lu_and_service_gating_on_boot_enable() {
        let (_mmio_vmo, processor) = create_test_processor();
        let flags = Arc::new(DeviceFlags::new());

        // Only Slot::A is enabled; Slot::B is disabled (`lu_enable == 0`).
        let units = [
            unit_with_boot_id(0, LU_ENABLED, BOOT_LUN_A as u8),
            unit_with_boot_id(1, 0, BOOT_LUN_B as u8),
        ];
        let mask = enabled_boot_lun_mask(&units);
        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            Arc::clone(&flags),
            Arc::new(AsyncMutex::new(())),
            mask,
        ));
        let (proxy, stream) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        let scope = fasync::Scope::new();
        scope.spawn(server.serve(stream));

        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(),
            Err(zx::Status::NOT_FOUND.into_raw())
        );
        drop(proxy);

        // Exercise UfsDriver::add_controller_outgoing_services directly: disabled (0x00) and
        // reserved (0x03) bBootEnable values publish fuchsia.hardware.ufs.Service while omitting
        // fuchsia.hardware.bootslot.Service; bootable (0x01) and UFS 4.1 permanent-bootable (0x02)
        // publish a single "default" BootSlot instance.
        for (boot_enable, expect_bootslot) in [
            (0x00, false),
            (0x03, false),
            (crate::constants::BOOT_ENABLE, true),
            (crate::constants::BOOT_ENABLE_PERMANENT, true),
        ] {
            let mut fs = ServiceFs::new();
            let server = crate::UfsDriver::add_controller_outgoing_services(
                &mut fs,
                boot_enable,
                &processor,
                &flags,
                Arc::new(AsyncMutex::new(())),
                &units,
            );
            assert_eq!(server.is_some(), expect_bootslot, "boot_enable={boot_enable:#x}");
            let (out_dir, out_server) = create_proxy::<fio::DirectoryMarker>();
            fs.serve_connection(out_server).unwrap();
            scope.spawn(fs.for_each_concurrent(None, |_| async {}));
            let svc_dir = fuchsia_component::directory::open_directory_async(
                &out_dir,
                "svc",
                fio::R_STAR_DIR,
            )
            .unwrap();
            assert_eq!(
                Service::open_from_dir(&svc_dir, fidl_fuchsia_hardware_ufs::ServiceMarker)
                    .unwrap()
                    .enumerate()
                    .await
                    .unwrap()
                    .len(),
                1
            );
            let bootslot_enum = Service::open_from_dir(&svc_dir, fbootslot::ServiceMarker)
                .unwrap()
                .enumerate()
                .await;
            if expect_bootslot {
                assert_eq!(bootslot_enum.unwrap().len(), 1, "boot_enable={boot_enable:#x}");
            } else {
                assert!(bootslot_enum.is_err(), "boot_enable={boot_enable:#x}");
            }
        }

        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_bootslot_wakes_runtime_sleep_and_rejects_suspended_or_stopping() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let scope = fasync::Scope::new();
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let flags = Arc::clone(mgr.flags());
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));

        // Enter runtime sleep directly before spawning PowerWorker.
        let sleep_hw = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            (utp, uic_regs)
        });
        assert_eq!(power.lock().await.enter_runtime_sleep().await, Ok(()));
        let (mut utp, mut uic_regs) = sleep_hw.join().unwrap();
        assert_eq!(power.lock().await.power().mode, PowerState::RuntimeSleep);

        let worker = PowerWorker::spawn(
            &scope,
            PowerWorkerParams {
                power: Arc::clone(&power),
                link_idle_timeout: zx::MonotonicDuration::from_seconds(60),
                runtime_sleep_timeout: zx::MonotonicDuration::from_seconds(60),
            },
        );

        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            flags,
            Arc::new(AsyncMutex::new(())),
            0b11,
        ));
        let (proxy, stream) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        scope.spawn(server.serve(stream));

        // 1. GetActiveSlot wakes the device from RuntimeSleep and returns Slot::B.
        let wake_hw = thread::spawn(move || {
            answer_sleep_resume(&mut utp, &mut uic_regs);
            answer_admin_query_val(
                &mut utp,
                QueryOpcode::ReadAttribute,
                Attribute::BootLunEn as u8,
                BOOT_LUN_B,
            );
            (utp, uic_regs)
        });
        assert_eq!(
            proxy.get_active_slot().await.unwrap(),
            Ok(fbootslot::DeviceGetActiveSlotResponse {
                active_slot: Some(fbootslot::Slot::B),
                ..Default::default()
            })
        );
        let (mut utp, _) = wake_hw.join().unwrap();
        assert!(wait_async(|| processor.requests().power().mode == PowerState::Active).await);

        // 2. System suspend (`SystemSleep`) causes BootSlot calls to fail immediately with
        //    UNAVAILABLE rather than blocking indefinitely.
        let mut uic_regs = uic_hardware(&mmio_vmo, HCS_ACTIVE_LINK);
        let suspend_hw = thread::spawn(move || {
            answer_system_suspend(&mut utp, &mut uic_regs, StartStopPowerCondition::Sleep);
            (utp, uic_regs)
        });
        assert_eq!(worker.suspend().await, Ok(()));
        let (mut utp, mut uic_regs) = suspend_hw.join().unwrap();
        assert_eq!(proxy.get_active_slot().await.unwrap(), Err(zx::Status::UNAVAILABLE.into_raw()));
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::A).await.unwrap(),
            Err(zx::Status::UNAVAILABLE.into_raw())
        );

        // 3. Stopping mid-call (after begin_bootslot_transaction succeeds and ReadAttribute
        //    completes, before WriteAttribute reserves the admin slot) returns BAD_STATE rather
        //    than IO; subsequent calls after close_submissions also return BAD_STATE.
        worker.shutdown().await;
        let resume_hw = thread::spawn(move || {
            answer_sleep_resume(&mut utp, &mut uic_regs);
            utp
        });
        power.lock().await.resume().await;
        let mut utp = resume_hw.join().unwrap();
        let proc_mid_stop = Arc::clone(&processor);
        let mid_stop_hw = thread::spawn(move || {
            assert!(utp.wait_for_doorbell(ADMIN_SLOT));
            let mut q: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(q.opcode, QueryOpcode::ReadAttribute as u8);
            assert_eq!(q.idn, Attribute::BootLunEn as u8);
            q.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
            q.value = U32::new(BOOT_LUN_A);
            proc_mid_stop.close_submissions();
            utp.complete(ADMIN_SLOT, q.as_bytes(), OCS_SUCCESS);
        });
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );
        mid_stop_hw.join().unwrap();

        assert_eq!(proxy.get_active_slot().await.unwrap(), Err(zx::Status::BAD_STATE.into_raw()));
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::A).await.unwrap(),
            Err(zx::Status::BAD_STATE.into_raw())
        );

        drop(proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_bootslot_parked_in_runtime_sleep_wakes_with_unavailable_on_system_suspend() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal) | HCS_DEVICE_PRESENT;
        let mut uic_regs = uic_hardware(&mmio_vmo, hcs);

        let scope = fasync::Scope::new();
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.power_down_supported = false;
        let flags = Arc::clone(mgr.flags());
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));

        // Enter RuntimeSleep (`Admission::RequestWake`) without spawning PowerWorker so a
        // BootSlot call stays parked waiting for wake when SystemSuspend arrives.
        let sleep_hw = thread::spawn(move || {
            answer_runtime_sleep_entry(&mut utp, &mut uic_regs);
            (utp, uic_regs)
        });
        assert_eq!(power.lock().await.enter_runtime_sleep().await, Ok(()));
        let (_utp, _uic_regs) = sleep_hw.join().unwrap();
        assert_eq!(power.lock().await.power().mode, PowerState::RuntimeSleep);

        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            flags,
            Arc::new(AsyncMutex::new(())),
            0b11,
        ));
        let (proxy, stream) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        scope.spawn(server.serve(stream));

        let req_fut = proxy.get_active_slot();
        assert!(wait_async(|| processor.requests().blocked_on_admission() == 1).await);

        // Transition RuntimeSleep -> SystemSleep (`Admission::RequestWake -> Admission::Wait`)
        // with no hardware UTP commands. The parked BootSlot future must wake immediately and fail
        // with UNAVAILABLE, releasing its `blocked_on_admission` count.
        assert_eq!(power.lock().await.suspend().await, Ok(()));
        assert_eq!(req_fut.await.unwrap(), Err(zx::Status::UNAVAILABLE.into_raw()));
        assert_eq!(processor.requests().blocked_on_admission(), 0);

        drop(proxy);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_bootslot_stays_parked_during_runtime_needs_reset_recovery() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        let mut utp = fake_utp(&mmio_vmo, &processor);

        let scope = fasync::Scope::new();
        let mgr = DeviceManager::new(HostQuirks::default());
        let flags = Arc::clone(mgr.flags());
        let power = Arc::new(PowerControl::new(mgr, Arc::clone(&processor), None, ()));

        // Record `RuntimeSleep` (`Admission::RequestWake`) directly without blocking MMIO
        // register access or spawning PowerWorker so the first BootSlot call stays parked.
        power.lock().await.set_state(PowerState::RuntimeSleep, false);

        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            flags,
            Arc::new(AsyncMutex::new(())),
            0b11,
        ));
        let (proxy1, stream1) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        let (proxy2, stream2) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        scope.spawn(Arc::clone(&server).serve(stream1));
        scope.spawn(server.serve(stream2));

        let mut req1 = std::pin::pin!(proxy1.get_active_slot());
        assert!(futures::poll!(req1.as_mut()).is_pending());
        assert!(wait_async(|| processor.requests().blocked_on_admission() == 1).await);

        // Entering runtime recovery sets `needs_reset = true` on `RuntimeSleep` (which moves
        // admission to `Admission::Wait` while staying in a runtime mode). Both the parked call
        // and a newly-arriving call must stay parked until recovery completes rather than failing
        // with UNAVAILABLE.
        power.lock().await.set_state(PowerState::RuntimeSleep, true);
        assert_eq!(processor.requests().power().admission, crate::power::Admission::Wait);
        assert!(!processor.requests().power().is_system_suspended());

        let mut req2 = std::pin::pin!(proxy2.get_active_slot());
        assert!(futures::poll!(req2.as_mut()).is_pending());
        assert!(wait_async(|| processor.requests().blocked_on_admission() == 2).await);
        assert!(futures::poll!(req1.as_mut()).is_pending());
        assert!(futures::poll!(req2.as_mut()).is_pending());

        let answer_hw = thread::spawn(move || {
            for _ in 0..2 {
                answer_admin_query_val(
                    &mut utp,
                    QueryOpcode::ReadAttribute,
                    Attribute::BootLunEn as u8,
                    BOOT_LUN_A,
                );
            }
        });
        power.lock().await.set_state(PowerState::Active, false);

        let expected = Ok(fbootslot::DeviceGetActiveSlotResponse {
            active_slot: Some(fbootslot::Slot::A),
            ..Default::default()
        });
        assert_eq!(req1.await.unwrap(), expected);
        assert_eq!(req2.await.unwrap(), expected);
        assert_eq!(processor.requests().blocked_on_admission(), 0);
        answer_hw.join().unwrap();

        drop(proxy1);
        drop(proxy2);
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_bootslot_admin_timeout_returns_timed_out() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| mmio.store32(HostControllerEnableReg::OFFSET, 1));
        processor.set_timeout(zx::MonotonicDuration::from_nanos(1));
        let utp = fake_utp(&mmio_vmo, &processor);
        let flags = Arc::new(DeviceFlags::new());

        let scope = fasync::Scope::new();
        let server = Arc::new(UfsBootSlotServer::new(
            Arc::clone(&processor),
            flags,
            Arc::new(AsyncMutex::new(())),
            0b11,
        ));
        let (proxy, stream) = create_proxy_and_stream::<fbootslot::DeviceMarker>();
        scope.spawn(server.serve(stream));

        // 1. A stuck admin query times out and returns ZX_ERR_TIMED_OUT while quarantining
        //    ADMIN_SLOT.
        let req_fut = proxy.get_active_slot();
        assert!(
            wait_async(|| {
                (utp.regs.load32(crate::registers::UtrListDoorBellReg::OFFSET)
                    & (1u32 << ADMIN_SLOT))
                    != 0
            })
            .await
        );
        fasync::Timer::new(zx::MonotonicDuration::from_millis(1)).await;
        processor.handle_expired_slots().await;
        assert_eq!(req_fut.await.unwrap(), Err(zx::Status::TIMED_OUT.into_raw()));

        // 2. While ADMIN_SLOT stays quarantined, subsequent SetActiveSlot calls also fail fast
        //    with ZX_ERR_TIMED_OUT.
        assert_eq!(
            proxy.set_active_slot(fbootslot::Slot::B).await.unwrap(),
            Err(zx::Status::TIMED_OUT.into_raw())
        );

        drop(proxy);
        scope.cancel().await;
    }
}
