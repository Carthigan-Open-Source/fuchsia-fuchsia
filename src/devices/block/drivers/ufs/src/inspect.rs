// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Inspect properties and lazy counter recording for `ufs_rust`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use fdf_component::Incoming;
use fidl::endpoints::ClientEnd;
use fidl_fuchsia_hardware_ufs as fufs;
use fidl_fuchsia_inspect as finspect;
use fuchsia_async as fasync;
use fuchsia_inspect::{self as inspect, Inspector, Property};
use fuchsia_sync::Mutex;
use inspect_runtime::PublishOptions;
use log::error;
use mmio::Mmio;

use crate::constants::{
    HIGHEST_ACTIVE_ICC_LEVEL, LINK_STATE_ACTIVE, MAX_TRANSFER_BYTES, POWER_CONDITION_ACTIVE,
};
use crate::device_manager::{DeviceManager, UfsPowerMode};
use crate::transfer_request_processor::TransferRequestProcessor;

/// Inspect tree name (`[name=ufs]root/ufs:*`) expected by Sampler and diagnostics selectors.
pub const UFS_INSPECT_TREE_NAME: &str = "ufs";

/// Sentinel stored in [`DeviceFlags::wb_dedicated_lun`] when WriteBooster uses a shared buffer or
/// is disabled, so flag updates are not filtered to a single dedicated LUN index.
const NO_DEDICATED_WB_LUN: u8 = u8::MAX;

/// Connects to `fuchsia.inspect.InspectSink` in `incoming` and publishes `inspector` under tree
/// name [`UFS_INSPECT_TREE_NAME`].
pub fn publish_ufs_inspect(
    incoming: &Incoming,
    inspector: &Inspector,
    scope: fasync::ScopeHandle,
) -> Result<(), zx::Status> {
    let client =
        incoming.connect_protocol::<ClientEnd<finspect::InspectSinkMarker>>().map_err(|err| {
            error!(err:%; "Error connecting to InspectSink");
            zx::Status::INTERNAL
        })?;
    publish_ufs_inspect_with_client(inspector, client, scope)
}

fn publish_ufs_inspect_with_client(
    inspector: &Inspector,
    client: ClientEnd<finspect::InspectSinkMarker>,
    scope: fasync::ScopeHandle,
) -> Result<(), zx::Status> {
    let task = inspect_runtime::publish(
        inspector,
        PublishOptions::default()
            .inspect_tree_name(UFS_INSPECT_TREE_NAME)
            .on_inspect_sink_client(client),
    )
    .ok_or(zx::Status::INTERNAL)?;
    scope.spawn_local(task);
    Ok(())
}

/// Block operation kind and logical byte count recorded in [`BlockIoStats`] on `Ok(())` completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockIoOp {
    Read(u64),
    Write(u64),
    Flush,
    Trim(u64),
}

/// Lock-free block I/O operation and byte counters exported on `root/ufs` via lazy Inspect.
#[derive(Debug, Default)]
pub struct BlockIoStats {
    pub read_ops: AtomicU64,
    pub write_ops: AtomicU64,
    pub flush_ops: AtomicU64,
    pub trim_ops: AtomicU64,
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub trim_bytes: AtomicU64,
}

impl BlockIoStats {
    pub fn record(&self, op: Option<BlockIoOp>) {
        match op {
            Some(BlockIoOp::Read(bytes)) => {
                self.read_ops.fetch_add(1, Ordering::Relaxed);
                self.read_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Some(BlockIoOp::Write(bytes)) => {
                self.write_ops.fetch_add(1, Ordering::Relaxed);
                self.write_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            Some(BlockIoOp::Flush) => {
                self.flush_ops.fetch_add(1, Ordering::Relaxed);
            }
            Some(BlockIoOp::Trim(bytes)) => {
                self.trim_ops.fetch_add(1, Ordering::Relaxed);
                self.trim_bytes.fetch_add(bytes, Ordering::Relaxed);
            }
            None => {}
        }
    }

    pub fn record_inspect(&self, node: &inspect::Node) {
        node.record_uint("block.read.count", self.read_ops.load(Ordering::Relaxed));
        node.record_uint("block.write.count", self.write_ops.load(Ordering::Relaxed));
        node.record_uint("block.flush.count", self.flush_ops.load(Ordering::Relaxed));
        node.record_uint("block.trim.count", self.trim_ops.load(Ordering::Relaxed));
        node.record_uint("block.read.kib", self.read_bytes.load(Ordering::Relaxed) / 1024);
        node.record_uint("block.write.kib", self.write_bytes.load(Ordering::Relaxed) / 1024);
        node.record_uint("block.flush.kib", 0);
        node.record_uint("block.trim.kib", self.trim_bytes.load(Ordering::Relaxed) / 1024);
    }
}

/// Controller status and read-to-clear UIC error registers captured when a slot crosses its
/// deadline. One snapshot is shared across every slot that expires in the same pass.
#[derive(Debug, Clone, Copy)]
pub struct TimeoutRegisterSnapshot {
    /// Host Controller Status (`HCS`).
    pub hcs: u32,
    /// Interrupt Status (`IS`).
    pub is: u32,
    /// UTP Transfer Request List Door Bell (`UTRLDBR`).
    pub utrldbr: u32,
    /// Host UIC Error Code PHY Adapter Layer (`UECPA`).
    pub uecpa: u32,
    /// Host UIC Error Code Data Link Layer (`UECDL`).
    pub uecdl: u32,
    /// Host UIC Error Code Network Layer (`UECN`).
    pub uecn: u32,
    /// Host UIC Error Code Transport Layer (`UECT`).
    pub uect: u32,
    /// Host UIC Error Code DME (`UECDME`).
    pub uecdme: u32,
}

impl TimeoutRegisterSnapshot {
    /// Logs `msg` at `ERROR` with the expired slot and the register snapshot as structured fields.
    pub fn log_error(&self, slot: u8, scsi_opcode: u8, timeout_ms: i64, msg: &str) {
        error!(
            slot,
            scsi_opcode,
            timeout_ms,
            hcs = self.hcs,
            is = self.is,
            utrldbr = self.utrldbr,
            uecpa = self.uecpa,
            uecdl = self.uecdl,
            uecn = self.uecn,
            uect = self.uect,
            uecdme = self.uecdme;
            "{msg}"
        );
    }
}

impl<M: Mmio> TransferRequestProcessor<M> {
    /// Records lazy block I/O counters and timeout state directly on `ufs_node`.
    pub fn record_inspect(self: &Arc<Self>, ufs_node: &inspect::Node)
    where
        M: Send + Sync + 'static,
    {
        let this = Arc::downgrade(self);
        ufs_node.record_lazy_values("io_counters", move || {
            let this = this.clone();
            Box::pin(async move {
                let inspector = Inspector::default();
                if let Some(processor) = this.upgrade() {
                    let root = inspector.root();
                    processor.io_stats().record_inspect(root);
                    root.record_uint("timeout_mask", processor.timeout_mask());
                }
                Ok(inspector)
            })
        });
    }
}

/// Device feature flags the driver last wrote or a `fuchsia.hardware.ufs` client last mutated,
/// cached so power transitions can consult them without an admin query. Shared between
/// `DeviceManager` and `UfsServer`; [`Self::inspect`] serializes flag mutations against
/// [`Self::attach_inspect`] so the cached booleans and Inspect properties never diverge.
#[derive(Debug)]
pub struct DeviceFlags {
    background_ops_enabled: AtomicBool,
    wb_enabled: AtomicBool,
    wb_flush_enabled: AtomicBool,
    wb_flush_hibernate_enabled: AtomicBool,
    wb_dedicated_lun: AtomicU8,
    inspect: Mutex<Option<DeviceFlagsInspect>>,
}

impl Default for DeviceFlags {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug)]
struct DeviceFlagsInspect {
    is_background_op_enabled: inspect::BoolProperty,
    is_write_booster_enabled: inspect::BoolProperty,
    writebooster_buffer_flush_enabled: inspect::BoolProperty,
    writebooster_buffer_flush_during_hibernate: inspect::BoolProperty,
}

impl DeviceFlags {
    pub fn new() -> Self {
        Self {
            background_ops_enabled: AtomicBool::new(false),
            wb_enabled: AtomicBool::new(false),
            wb_flush_enabled: AtomicBool::new(false),
            wb_flush_hibernate_enabled: AtomicBool::new(false),
            wb_dedicated_lun: AtomicU8::new(NO_DEDICATED_WB_LUN),
            inspect: Mutex::new(None),
        }
    }

    /// Creates (or replaces) the flag properties under `controller/background_operations` and
    /// `controller/writebooster`, seeded from the current cached flag states.
    fn attach_inspect(&self, background_op: &inspect::Node, writebooster: &inspect::Node) {
        let mut inspect = self.inspect.lock();
        // ORDERING: Synchronized with `set` under `self.inspect`; atomics allow lock-free reads.
        let bg = self.background_ops_enabled.load(Ordering::Relaxed);
        let wb = self.wb_enabled.load(Ordering::Relaxed);
        let wb_flush = self.wb_flush_enabled.load(Ordering::Relaxed);
        let wb_hib = self.wb_flush_hibernate_enabled.load(Ordering::Relaxed);
        *inspect = Some(DeviceFlagsInspect {
            is_background_op_enabled: background_op.create_bool("is_background_op_enabled", bg),
            is_write_booster_enabled: writebooster.create_bool("is_write_booster_enabled", wb),
            writebooster_buffer_flush_enabled: writebooster
                .create_bool("writebooster_buffer_flush_enabled", wb_flush),
            writebooster_buffer_flush_during_hibernate: writebooster
                .create_bool("writebooster_buffer_flush_during_hibernate", wb_hib),
        });
    }

    /// Records the active `LuDedicated` WriteBooster buffer LUN (`None` for shared or disabled),
    /// scoping client WriteBooster flag updates in [`Self::set_from_query`] to that LUN.
    pub fn set_wb_dedicated_lun(&self, lun: Option<u8>) {
        // ORDERING: Synchronized by `DeviceManager::configure_features` before serving queries, or
        // standalone configuration state read on client flag updates.
        self.wb_dedicated_lun.store(lun.unwrap_or(NO_DEDICATED_WB_LUN), Ordering::Relaxed);
    }

    /// Records a client flag mutation at query `index`, ignoring per-LU WriteBooster flag updates
    /// that target a different LUN than the active `LuDedicated` buffer.
    pub fn set_from_query(&self, flag: fufs::FlagType, index: u8, enabled: bool) {
        if matches!(
            flag,
            fufs::FlagType::WriteBoosterEn
                | fufs::FlagType::WriteBoosterBufferFlushEn
                | fufs::FlagType::WriteBoosterBufferFlushHibernate
        ) {
            // ORDERING: Reads the dedicated WriteBooster LUN index configured by `DeviceManager`.
            let dedicated_lun = self.wb_dedicated_lun.load(Ordering::Relaxed);
            if dedicated_lun != NO_DEDICATED_WB_LUN && index != dedicated_lun {
                return;
            }
        }
        self.set(flag, enabled);
    }

    /// Records that `flag` now reads `enabled`. Flags the driver never consults are ignored.
    pub fn set(&self, flag: fufs::FlagType, enabled: bool) {
        let inspect = self.inspect.lock();
        match flag {
            fufs::FlagType::BackgroundOpsEn => {
                self.background_ops_enabled.store(enabled, Ordering::Relaxed);
                if let Some(i) = inspect.as_ref() {
                    i.is_background_op_enabled.set(enabled);
                }
            }
            fufs::FlagType::WriteBoosterEn => {
                self.wb_enabled.store(enabled, Ordering::Relaxed);
                if let Some(i) = inspect.as_ref() {
                    i.is_write_booster_enabled.set(enabled);
                }
            }
            fufs::FlagType::WriteBoosterBufferFlushEn => {
                self.wb_flush_enabled.store(enabled, Ordering::Relaxed);
                if let Some(i) = inspect.as_ref() {
                    i.writebooster_buffer_flush_enabled.set(enabled);
                }
            }
            fufs::FlagType::WriteBoosterBufferFlushHibernate => {
                self.wb_flush_hibernate_enabled.store(enabled, Ordering::Relaxed);
                if let Some(i) = inspect.as_ref() {
                    i.writebooster_buffer_flush_during_hibernate.set(enabled);
                }
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub fn background_ops_enabled(&self) -> bool {
        // ORDERING: Standalone cached feature flag read by unit tests.
        self.background_ops_enabled.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn wb_enabled(&self) -> bool {
        // ORDERING: Standalone cached feature flag read by unit tests.
        self.wb_enabled.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub fn wb_flush_enabled(&self) -> bool {
        // ORDERING: Standalone cached feature flag read by unit tests.
        self.wb_flush_enabled.load(Ordering::Relaxed)
    }
}

/// Inspect nodes and properties owned by [`DeviceManager`] under `root/ufs/controller`.
#[derive(Debug, Default)]
pub struct DeviceInspect {
    _controller_node: inspect::Node,
    _attributes_node: inspect::Node,
    _unipro_node: inspect::Node,
    _background_op_node: inspect::Node,
    _writebooster_node: inspect::Node,
    _max_transfer_bytes: inspect::UintProperty,
    pub logical_unit_count: inspect::UintProperty,
    pub reference_clock: inspect::StringProperty,
    pub power_condition: inspect::UintProperty,
    pub link_state: inspect::UintProperty,
    pub b_boot_lun_en: inspect::UintProperty,
    pub b_current_power_mode: inspect::UintProperty,
    pub b_active_icc_level: inspect::UintProperty,
    pub remote_version: inspect::UintProperty,
    pub local_version: inspect::UintProperty,
    pub host_t_activate: inspect::UintProperty,
    pub device_t_activate: inspect::UintProperty,
    pub host_granularity: inspect::UintProperty,
    pub device_granularity: inspect::UintProperty,
    pub pa_active_tx_data_lanes: inspect::UintProperty,
    pub pa_active_rx_data_lanes: inspect::UintProperty,
    pub pa_max_rx_hs_gear: inspect::UintProperty,
    pub pa_tx_gear: inspect::UintProperty,
    pub pa_rx_gear: inspect::UintProperty,
    pub tx_termination: inspect::BoolProperty,
    pub rx_termination: inspect::BoolProperty,
    pub pa_hs_series: inspect::UintProperty,
    pub power_mode: inspect::UintProperty,
    pub write_booster_buffer_type: inspect::UintProperty,
    pub user_space_configuration_option: inspect::UintProperty,
    pub write_booster_dedicated_lu: inspect::UintProperty,
    pub write_booster_buffer_size_in_bytes: inspect::UintProperty,
}

impl DeviceInspect {
    pub fn new(ufs_node: &inspect::Node, flags: &DeviceFlags) -> Self {
        let controller_node = ufs_node.create_child("controller");
        let attributes_node = controller_node.create_child("attributes");
        let unipro_node = controller_node.create_child("unipro");
        let background_op_node = controller_node.create_child("background_operations");
        let writebooster_node = controller_node.create_child("writebooster");
        flags.attach_inspect(&background_op_node, &writebooster_node);
        Self {
            _max_transfer_bytes: controller_node
                .create_uint("max_transfer_bytes", MAX_TRANSFER_BYTES),
            logical_unit_count: controller_node.create_uint("logical_unit_count", 0),
            reference_clock: controller_node.create_string("reference_clock", ""),
            power_condition: controller_node.create_uint("PowerCondition", POWER_CONDITION_ACTIVE),
            link_state: controller_node.create_uint("LinkState", LINK_STATE_ACTIVE),
            b_boot_lun_en: attributes_node.create_uint("bBootLunEn", 0),
            b_current_power_mode: attributes_node
                .create_uint("bCurrentPowerMode", UfsPowerMode::Active as u64),
            b_active_icc_level: attributes_node
                .create_uint("bActiveICCLevel", u64::from(HIGHEST_ACTIVE_ICC_LEVEL)),
            remote_version: unipro_node.create_uint("remote_version", 0),
            local_version: unipro_node.create_uint("local_version", 0),
            host_t_activate: unipro_node.create_uint("host_t_activate", 0),
            device_t_activate: unipro_node.create_uint("device_t_activate", 0),
            host_granularity: unipro_node.create_uint("host_granularity", 0),
            device_granularity: unipro_node.create_uint("device_granularity", 0),
            pa_active_tx_data_lanes: unipro_node.create_uint("PA_ActiveTxDataLanes", 0),
            pa_active_rx_data_lanes: unipro_node.create_uint("PA_ActiveRxDataLanes", 0),
            pa_max_rx_hs_gear: unipro_node.create_uint("PA_MaxRxHSGear", 0),
            pa_tx_gear: unipro_node.create_uint("PA_TxGear", 0),
            pa_rx_gear: unipro_node.create_uint("PA_RxGear", 0),
            tx_termination: unipro_node.create_bool("tx_termination", false),
            rx_termination: unipro_node.create_bool("rx_termination", false),
            pa_hs_series: unipro_node.create_uint("PA_HSSeries", 0),
            power_mode: unipro_node.create_uint("power_mode", 0),
            write_booster_buffer_type: writebooster_node
                .create_uint("write_booster_buffer_type", 0),
            user_space_configuration_option: writebooster_node
                .create_uint("user_space_configuration_option", 0),
            write_booster_dedicated_lu: writebooster_node
                .create_uint("write_booster_dedicated_lu", 0),
            write_booster_buffer_size_in_bytes: writebooster_node
                .create_uint("write_booster_buffer_size_in_bytes", 0),
            _controller_node: controller_node,
            _attributes_node: attributes_node,
            _unipro_node: unipro_node,
            _background_op_node: background_op_node,
            _writebooster_node: writebooster_node,
        }
    }
}

impl DeviceManager {
    /// Attaches the `controller` Inspect subtree and properties under `ufs_node`.
    pub fn init_inspect(&mut self, ufs_node: &inspect::Node) {
        self.set_inspect(DeviceInspect::new(ufs_node, self.flags()));
    }

    /// Records the number of bound logical units in `controller/logical_unit_count`.
    pub fn record_logical_unit_count(&self, count: usize) {
        self.inspect().logical_unit_count.set(count as u64);
    }
}

#[cfg(test)]
mod tests {
    use diagnostics_assertions::assert_data_tree;
    use fidl::endpoints::create_endpoints;
    use fuchsia_inspect as inspect;
    use futures::StreamExt;
    use mmio::{Mmio, Register};

    use super::*;
    use crate::constants::{FAST_PWR_MODE, HS_SERIES_B};
    use crate::device_manager::Quirks;
    use crate::registers::{CapabilityReg, PowerModeStatus, VersionReg};
    use crate::testing::fake_ufs::{CAP_AUTO_HIBERNATE_SUPPORT, hcs_power_mode_status};
    use crate::testing::{
        POWER_MODE_CHANGE_UIC_COMMANDS_G4, create_test_processor, fake_uic_device,
        link_capabilities,
    };

    #[fuchsia::test]
    async fn test_publish_ufs_inspect_sets_ufs_tree_name() {
        let inspector = inspect::Inspector::default();
        inspector.root().record_uint("probe", 42);
        let scope = fasync::Scope::new();
        let (client, server) = create_endpoints::<finspect::InspectSinkMarker>();
        publish_ufs_inspect_with_client(&inspector, client, scope.to_handle()).unwrap();

        let mut stream = server.into_stream();
        match stream.next().await {
            Some(Ok(finspect::InspectSinkRequest::Publish { payload, .. })) => {
                assert_eq!(payload.name.as_deref(), Some(UFS_INSPECT_TREE_NAME));
                assert!(payload.tree.is_some());
            }
            other => panic!("expected InspectSink::Publish request, got {other:?}"),
        }
        scope.cancel().await;
    }

    #[fuchsia::test]
    async fn test_device_flags_sync_before_and_across_reattach() {
        let flags = DeviceFlags::new();
        flags.set(fufs::FlagType::BackgroundOpsEn, true);
        flags.set(fufs::FlagType::WriteBoosterEn, true);
        flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, true);
        flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, true);

        let inspector1 = inspect::Inspector::default();
        let ufs1 = inspector1.root().create_child("ufs");
        let _dev1 = DeviceInspect::new(&ufs1, &flags);
        inspector1.root().record(ufs1);
        assert_data_tree!(inspector1, root: contains {
            ufs: contains {
                controller: contains {
                    background_operations: {
                        is_background_op_enabled: true,
                    },
                    writebooster: contains {
                        is_write_booster_enabled: true,
                        writebooster_buffer_flush_enabled: true,
                        writebooster_buffer_flush_during_hibernate: true,
                    },
                },
            },
        });

        // Re-attaching to a second Inspector replaces the bound properties and preserves cached
        // state, and subsequent mutations update the newly attached Inspector.
        let inspector2 = inspect::Inspector::default();
        let ufs2 = inspector2.root().create_child("ufs");
        let _dev2 = DeviceInspect::new(&ufs2, &flags);
        inspector2.root().record(ufs2);
        flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, false);
        assert_data_tree!(inspector2, root: contains {
            ufs: contains {
                controller: contains {
                    background_operations: {
                        is_background_op_enabled: true,
                    },
                    writebooster: contains {
                        is_write_booster_enabled: true,
                        writebooster_buffer_flush_enabled: true,
                        writebooster_buffer_flush_during_hibernate: false,
                    },
                },
            },
        });
    }

    #[fuchsia::test]
    async fn test_inspect_hierarchy_recording() {
        let (mmio_vmo, processor) = create_test_processor();
        processor.controller().with_mmio(|mmio| {
            mmio.store32(VersionReg::OFFSET, 4 << 8);
            mmio.store32(
                CapabilityReg::OFFSET,
                CAP_AUTO_HIBERNATE_SUPPORT | (1 << 24) | (7 << 16) | (15 << 8) | 31,
            );
        });
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        processor.controller().record_inspect(&ufs_node);
        processor.record_inspect(&ufs_node);
        processor.io_stats().record(Some(BlockIoOp::Read(8192)));
        processor.io_stats().record(Some(BlockIoOp::Write(4096)));
        processor.io_stats().record(Some(BlockIoOp::Flush));
        processor.io_stats().record(Some(BlockIoOp::Trim(16384)));

        let mut device_manager = DeviceManager::new(Quirks::default());
        device_manager.init_inspect(&ufs_node);
        device_manager.record_logical_unit_count(3);

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(4, 4),
        );
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        hardware.join().unwrap();
        inspector.root().record(ufs_node);

        assert_data_tree!(inspector, root: {
            ufs: {
                version: {
                    major_version_number: 4u64,
                    minor_version_number: 0u64,
                    version_suffix: 0u64,
                },
                capabilities: {
                    crypto_support: false,
                    uic_dme_test_mode_command_supported: false,
                    out_of_order_data_delivery_supported: false,
                    "64_bit_addressing_supported": true,
                    auto_hibernation_support: true,
                    number_of_utp_task_management_request_slots: 7u64,
                    number_of_outstanding_rtt_requests_supported: 15u64,
                    number_of_utp_transfer_request_slots: 31u64,
                },
                uic_error_count: 0u64,
                fatal_error_count: 0u64,
                auto_hibern8_error_count: 0u64,
                "block.read.count": 1u64,
                "block.write.count": 1u64,
                "block.flush.count": 1u64,
                "block.trim.count": 1u64,
                "block.read.kib": 8u64,
                "block.write.kib": 4u64,
                "block.flush.kib": 0u64,
                "block.trim.kib": 16u64,
                timeout_mask: 0u64,
                controller: {
                    max_transfer_bytes: MAX_TRANSFER_BYTES,
                    logical_unit_count: 3u64,
                    reference_clock: "",
                    PowerCondition: 1u64,
                    LinkState: 1u64,
                    attributes: {
                        bBootLunEn: 0u64,
                        bCurrentPowerMode: UfsPowerMode::Active as u64,
                        bActiveICCLevel: u64::from(HIGHEST_ACTIVE_ICC_LEVEL),
                    },
                    unipro: {
                        remote_version: 0u64,
                        local_version: 0u64,
                        host_t_activate: 0u64,
                        device_t_activate: 0u64,
                        host_granularity: 0u64,
                        device_granularity: 0u64,
                        PA_ActiveTxDataLanes: 2u64,
                        PA_ActiveRxDataLanes: 2u64,
                        PA_MaxRxHSGear: 4u64,
                        PA_TxGear: 4u64,
                        PA_RxGear: 4u64,
                        tx_termination: true,
                        rx_termination: true,
                        PA_HSSeries: u64::from(HS_SERIES_B),
                        power_mode: u64::from(FAST_PWR_MODE),
                    },
                    background_operations: {
                        is_background_op_enabled: false,
                    },
                    writebooster: {
                        is_write_booster_enabled: false,
                        writebooster_buffer_flush_during_hibernate: false,
                        writebooster_buffer_flush_enabled: false,
                        write_booster_buffer_type: 0u64,
                        user_space_configuration_option: 0u64,
                        write_booster_dedicated_lu: 0u64,
                        write_booster_buffer_size_in_bytes: 0u64,
                    },
                },
            }
        });
    }
}
