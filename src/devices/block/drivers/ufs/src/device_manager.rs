// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! UFS device initialization, descriptor/flag/attribute queries, UniPro link configuration and
//! device features.

use std::collections::BTreeMap;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicU64;

use fidl_fuchsia_hardware_inlineencryption as finlineencryption;
use fidl_fuchsia_hardware_ufs as fufs;
use fidl_fuchsia_hardware_ufs_phy as fufs_phy;
use fuchsia_async as fasync;
use fuchsia_inspect::Property;
use log::{Level, error, info, log, warn};
use mmio::Mmio;

use crate::UfsError;
use crate::constants::{
    AUTO_HIBERNATE_TIMER_US, DEVICE_INIT_POLL_INTERVAL, DEVICE_INIT_TIMEOUT,
    DL_AFC0_REQ_TIMEOUT_VAL, DL_FC0_PROTECTION_TIMEOUT_VAL, DL_TC0_REPLAY_TIMEOUT_VAL,
    DME_LOCAL_AFC0_REQ_TIMEOUT_VAL, DME_LOCAL_FC0_PROTECTION_TIMEOUT_VAL,
    DME_LOCAL_TC0_REPLAY_TIMEOUT_VAL, EXTENDED_FEATURE_WRITE_BOOSTER, FAST_PWR_MODE,
    GEOMETRY_SIZE_UNIT, HIGHEST_ACTIVE_ICC_LEVEL, HS_GEAR_ADAPT_MIN, HS_SERIES_B,
    INTEL_PEER_T_ACTIVATE_INCREMENT, INTEL_POST_POWER_MODE_DELAY, LU_ENABLED, LUN_SCAN_COUNT_8,
    LUN_SCAN_COUNT_32, MAX_NUMBER_LU_8, MAX_NUMBER_LU_32, MIN_DEVICE_INIT_QUERY_TIMEOUT,
    MIN_LOGICAL_BLOCK_SIZE, PA_ACTIVERXDATALANES, PA_ACTIVETXDATALANES, PA_AVAILRXDATALANES,
    PA_AVAILTXDATALANES, PA_CONNECTEDRXDATALANES, PA_CONNECTEDTXDATALANES, PA_GRANULARITY,
    PA_HIBERN8TIME, PA_HSSERIES, PA_INITIAL_ADAPT, PA_LOCALVERINFO, PA_MAXRXHSGEAR,
    PA_PWRMODEUSERDATA0, PA_PWRMODEUSERDATA1, PA_PWRMODEUSERDATA2, PA_PWRMODEUSERDATA3,
    PA_PWRMODEUSERDATA4, PA_PWRMODEUSERDATA5, PA_REMOTEVERINFO, PA_RXGEAR, PA_RXTERMINATION,
    PA_TACTIVATE, PA_TXGEAR, PA_TXHSADAPTTYPE, PA_TXTERMINATION, POWER_MODE_CHANGE_TIMEOUT,
    QUERY_TIMEOUT, SEGMENT_SIZE_UNIT, TERMINATION_ON, URGENT_BKOP_THRESHOLD,
    WRITE_BOOSTER_FLUSH_THRESHOLD, WRITE_BOOSTER_LIFETIME_EXCEEDED,
};
use crate::controller::{AutoHibernateHoldGuard, UfsController};
use crate::descriptors::{
    Descriptor, DeviceDescriptor, GeometryDescriptor, UnitDescriptor, WriteBoosterBufferType,
};
use crate::inspect::{DeviceFlags, DeviceInspect, LinkState};
use crate::power::PowerStep;
use crate::query::{Attribute, Flag, QueryUpiu, RefClkFreq};
use crate::quirks::{DeviceQuirks, HostQuirks};
use crate::scsi::StartStopPowerCondition;
use crate::transfer_request_processor::TransferRequestProcessor;
use crate::uic::{UicCommand, UicCommandOpcode};

/// Returns the time left before `deadline`, or `Timeout` once it has passed.
fn remaining_budget(deadline: zx::MonotonicInstant) -> Result<zx::MonotonicDuration, UfsError> {
    let remaining = deadline - fasync::MonotonicInstant::now().into_zx();
    if remaining <= zx::MonotonicDuration::ZERO { Err(UfsError::Timeout) } else { Ok(remaining) }
}

/// Converts a link `PA_Granularity` code (`1..=6`, MIPI UniPro v2.0 section 5.8.3) to
/// microseconds, or `None` if out of range.
fn pa_granularity_to_us(granularity: u32) -> Option<u64> {
    match granularity {
        1 => Some(1),
        2 => Some(4),
        3 => Some(8),
        4 => Some(16),
        5 => Some(32),
        6 => Some(100),
        _ => None,
    }
}

/// UFS device power mode (`bCurrentPowerMode`, UFS 3.1/4.0 sections 13.4 and 14.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UfsPowerMode {
    /// Normal operational state serving commands and background operations (`0x11`).
    Active = 0x11,
    /// Low-power `UFS-Sleep` state with logic retention (`0x22`).
    Sleep = 0x22,
    /// Deepest `UFS-PowerDown` state prepared for rail shutoff (`0x33`).
    PowerDown = 0x33,
}

/// A Unit Descriptor read by [`DeviceManager::discover_unit_descriptors`] together with the LUN
/// it was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiscoveredUnit {
    /// LUN index (`0..lun_scan_count()`).
    pub lun: u8,
    /// The LUN's Unit Descriptor.
    pub descriptor: UnitDescriptor,
}

/// Returns the number of LUNs a device may have, from Geometry `bMaxNumberLU` (UFS 3.1/4.0 section
/// 14.1.4.4: 0 means 8 logical units, 1 means 32), or `None` for a reserved value.
fn lun_scan_count(max_number_lu: u8) -> Option<u8> {
    match max_number_lu {
        MAX_NUMBER_LU_8 => Some(LUN_SCAN_COUNT_8),
        MAX_NUMBER_LU_32 => Some(LUN_SCAN_COUNT_32),
        _ => None,
    }
}

/// Connected TX/RX data lanes, and whether fewer lanes connected than both endpoints support.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectedLanes {
    /// Connected TX data lanes (`PA_ConnectedTxDataLanes`).
    pub tx: u32,
    /// Connected RX data lanes (`PA_ConnectedRxDataLanes`).
    pub rx: u32,
    /// True when either direction connected fewer lanes than `min(local_avail, peer_avail)`.
    pub degraded: bool,
    /// Local available TX lanes (`PA_AvailTxDataLanes`), if readable and non-zero.
    pub local_avail_tx: Option<u32>,
    /// Local available RX lanes (`PA_AvailRxDataLanes`), if readable and non-zero.
    pub local_avail_rx: Option<u32>,
    /// Peer available RX lanes (`DME_PEER_GET(PA_AvailRxDataLanes)`), if queried and non-zero.
    pub peer_avail_rx: Option<u32>,
    /// Peer available TX lanes (`DME_PEER_GET(PA_AvailTxDataLanes)`), if queried and non-zero.
    pub peer_avail_tx: Option<u32>,
}

/// Active lane count and maximum high-speed gears for a power-mode switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LinkCaps {
    /// Symmetric active TX and RX data lanes (`PA_Active{Tx,Rx}DataLanes`).
    active_lanes: u32,
    /// Host maximum supported RX high-speed gear (`PA_MaxRxHSGear`).
    rx_gear: u32,
    /// Device maximum supported RX high-speed gear (`DME_PEER_GET(PA_MaxRxHSGear)`).
    peer_rx_gear: u32,
}

/// UFS device state: quirks, cached descriptors, and power management state.
#[derive(Debug)]
pub struct DeviceManager {
    pub quirks: HostQuirks,
    /// Hardware auto-hibernate idle timer in microseconds (`0` disables auto-hibernate or
    /// indicates `CAP.AUTOH8` is unsupported); restored on return to `Active`.
    pub auto_hibernate_timer_us: u32,
    /// Timeout for holding auto-hibernate, reading available lanes, and committing `PA_PWRMode`.
    pub power_mode_change_timeout: zx::MonotonicDuration,
    /// Total time allowed for `fDeviceInit` to clear during initial bring-up or reset.
    pub device_init_timeout: zx::MonotonicDuration,
    /// Cached Device Descriptor (`IDN = 0x00`).
    device_descriptor: DeviceDescriptor,
    /// Cached Geometry Descriptor (`IDN = 0x07`).
    geometry_descriptor: GeometryDescriptor,
    /// Number of LUNs to scan, derived from Geometry `bMaxNumberLU`.
    lun_scan_count: u8,
    pub power_down_supported: bool,
    /// Shared with [`crate::server::UfsServer`], which records client flag mutations here.
    pub flags: Arc<DeviceFlags>,
    /// LUN index of the active WriteBooster buffer (`0` for shared buffers).
    ///
    /// Per UFS 4.0 section 14.2, Table 14.26, `fWriteBoosterEn`, `fWriteBoosterBufferFlushEn`,
    /// and `fWriteBoosterBufferFlushDuringHibernate` take `Index = 00h` for shared buffers and
    /// `Index = dedicated_lun` for LU-dedicated buffers.
    pub write_booster_buffer_lun: u8,
    /// Disables `LinkIdle` for the rest of this boot after an unsupported or failed PHY request.
    ///
    /// Prevents idle periods from repeating a failing vote. Skipping `LinkIdle` because
    /// auto-hibernate has not settled or client IO arrived leaves this false. Set via
    /// [`Self::disable_link_idle`] (see [`crate::power::PowerGuard::enter_link_idle`]).
    link_idle_disabled: bool,
    /// Turns runtime `Sleep` off until the next boot.
    ///
    /// Set via [`Self::disable_runtime_sleep`] when an entry or exit fails after touching the
    /// hardware. That failure costs a full hardware reset, so without this flag idle would loop on
    /// `reset_hardware`. An entry that is not ready yet waits for the next attempt, and a deferral
    /// query error ends only the current idle period; neither sets it.
    runtime_sleep_disabled: bool,
    /// Bound LUNs (including well-known LUNs such as RPMB) whose Unit Attention state is cleared
    /// after a `PowerDown` resume.
    pub bound_luns: Vec<u8>,
    /// Programmed inline encryption hardware keyslots mapped to their `data_unit_size` in bytes.
    pub crypto_slots: BTreeMap<u8, u32>,
    /// Inline encryption backend proxy used by `PowerGuard::restore_keys` across `PowerDown`
    /// and taken once by `UfsDriver::stop`.
    pub inline_crypto: Option<finlineencryption::ControllerProxy>,
    /// True after the first high-speed switch succeeds; logs that switch at `INFO` and later
    /// ones at `DEBUG`.
    power_mode_logged: bool,
    inspect: DeviceInspect,
    #[cfg(test)]
    pub power_step_stall_warning_count: Arc<AtomicU64>,
    #[cfg(test)]
    pub asymmetric_lane_warning_count: Arc<AtomicU64>,
}

impl DeviceManager {
    /// Creates a `DeviceManager` for a host with `quirks`.
    pub fn new(quirks: HostQuirks) -> Self {
        Self {
            quirks,
            auto_hibernate_timer_us: AUTO_HIBERNATE_TIMER_US,
            power_mode_change_timeout: POWER_MODE_CHANGE_TIMEOUT,
            device_init_timeout: DEVICE_INIT_TIMEOUT,
            device_descriptor: DeviceDescriptor::default(),
            geometry_descriptor: GeometryDescriptor::default(),
            lun_scan_count: 0,
            power_down_supported: false,
            flags: Arc::new(DeviceFlags::new()),
            write_booster_buffer_lun: 0,
            link_idle_disabled: false,
            runtime_sleep_disabled: false,
            bound_luns: Vec::new(),
            crypto_slots: BTreeMap::new(),
            inline_crypto: None,
            power_mode_logged: false,
            inspect: DeviceInspect::default(),
            #[cfg(test)]
            power_step_stall_warning_count: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            asymmetric_lane_warning_count: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Returns the feature flag cache shared with [`crate::server::UfsServer`].
    pub fn flags(&self) -> &Arc<DeviceFlags> {
        &self.flags
    }

    /// Returns the device's Inspect properties.
    pub fn inspect(&self) -> &DeviceInspect {
        &self.inspect
    }

    /// Returns whether `LinkIdle` is disabled until reboot.
    pub fn link_idle_disabled(&self) -> bool {
        self.link_idle_disabled
    }

    /// Returns whether `RuntimeSleep` is disabled until reboot.
    pub fn runtime_sleep_disabled(&self) -> bool {
        self.runtime_sleep_disabled
    }

    /// Disables `LinkIdle` until reboot, updates Inspect, and logs `reason` on the first call.
    pub fn disable_link_idle(&mut self, level: Level, reason: impl std::fmt::Display) {
        if !self.link_idle_disabled {
            self.link_idle_disabled = true;
            self.inspect.link_idle_disabled.set(true);
            log!(level, reason:%; "Runtime LinkIdle disabled until reboot");
        }
    }

    /// Disables `RuntimeSleep` until reboot, updates Inspect, and logs `reason` on the first call.
    pub fn disable_runtime_sleep(&mut self, reason: impl std::fmt::Display) {
        if !self.runtime_sleep_disabled {
            self.runtime_sleep_disabled = true;
            self.inspect.runtime_sleep_disabled.set(true);
            error!(reason:%; "Runtime Sleep disabled until reboot");
        }
    }

    /// Installs the device's Inspect properties.
    pub fn set_inspect(&mut self, inspect: DeviceInspect) {
        self.inspect = inspect;
    }

    /// Makes the next successful high-speed switch log at `INFO` again. Called before a bring-up
    /// retry.
    pub fn reset_power_mode_logged(&mut self) {
        self.power_mode_logged = false;
    }

    /// Returns whether the high-speed power-mode `INFO` log has already been emitted.
    #[cfg(test)]
    pub fn power_mode_logged(&self) -> bool {
        self.power_mode_logged
    }

    /// Returns the cached Device Descriptor.
    pub fn device_descriptor(&self) -> &DeviceDescriptor {
        &self.device_descriptor
    }

    /// Returns the cached Geometry Descriptor.
    pub fn geometry_descriptor(&self) -> &GeometryDescriptor {
        &self.geometry_descriptor
    }

    /// Installs descriptors without reading them from a device.
    #[cfg(test)]
    pub fn set_descriptors(&mut self, device: DeviceDescriptor, geometry: GeometryDescriptor) {
        self.device_descriptor = device;
        self.geometry_descriptor = geometry;
    }

    fn device_quirks(&self) -> DeviceQuirks {
        DeviceQuirks::from_manufacturer_id(self.device_descriptor.manufacturer_id.get())
    }

    /// Returns whether the host or attached device requires link hibernate timing overrides.
    pub fn needs_unipro_timing_quirks(&self) -> bool {
        self.quirks.intel || self.quirks.increment_host_pa_tactivate || self.device_quirks().any()
    }

    /// Returns `bNumberLU` from the cached Device Descriptor.
    #[cfg(test)]
    pub fn logical_unit_count(&self) -> u8 {
        self.device_descriptor.number_lu
    }

    /// Returns the number of LUNs to scan, from Geometry `bMaxNumberLU` (`0` before
    /// [`Self::read_descriptors`]).
    pub fn lun_scan_count(&self) -> u8 {
        self.lun_scan_count
    }

    /// Returns whether the device reports `BARRIER` command support in
    /// `dExtendedUFSFeaturesSupport` bit 14 (UFS 4.0 section 14.1.4.2, Table 14.4;
    /// UFS 4.1 section 14.1.5.2, Table 14.4; command in sections 11.3.29 and 13.4.19).
    pub fn is_barrier_supported(&self) -> bool {
        self.device_descriptor.supports_barrier()
    }

    /// Sends `req`, waits at most `timeout` for the response, and maps a non-zero Query Response to
    /// `IoError`.
    async fn send_checked_query_with_timeout<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        req: &QueryUpiu,
        timeout: zx::MonotonicDuration,
    ) -> Result<QueryUpiu, UfsError> {
        let resp = processor.send_query_upiu_with_timeout(req, timeout).await?;
        if resp.header.response != 0 {
            warn!(
                opcode = req.opcode,
                idn = req.idn,
                index = req.index,
                selector = req.selector,
                response = resp.header.response;
                "Query request failed"
            );
            return Err(UfsError::IoError);
        }
        Ok(resp)
    }

    /// Sends `req` and maps a non-zero Query Response to `IoError`.
    async fn send_checked_query<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        req: &QueryUpiu,
    ) -> Result<QueryUpiu, UfsError> {
        self.send_checked_query_with_timeout(processor, req, QUERY_TIMEOUT).await
    }

    /// Reads a device flag.
    pub async fn read_flag<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        flag: Flag,
    ) -> Result<bool, UfsError> {
        let resp = self.send_checked_query(processor, &QueryUpiu::read_flag(flag)).await?;
        Ok(resp.flag_value())
    }

    /// Sets a device flag at index 0.
    pub async fn set_flag<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        flag: Flag,
    ) -> Result<(), UfsError> {
        self.set_flag_at_index(processor, flag, 0).await
    }

    /// Sets a device flag at `index` (LUN index for LU-dedicated WriteBooster flags).
    pub async fn set_flag_at_index<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        flag: Flag,
        index: u8,
    ) -> Result<(), UfsError> {
        self.send_checked_query(processor, &QueryUpiu::set_flag_at_index(flag, index))
            .await
            .map(|_| ())
    }

    /// Clears a device flag at `index` (LUN index for LU-dedicated WriteBooster flags).
    pub async fn clear_flag_at_index<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        flag: Flag,
        index: u8,
    ) -> Result<(), UfsError> {
        self.send_checked_query(processor, &QueryUpiu::clear_flag_at_index(flag, index))
            .await
            .map(|_| ())
    }

    /// Reads a device attribute.
    pub async fn read_attribute<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        attr: Attribute,
        index: u8,
    ) -> Result<u32, UfsError> {
        let req = QueryUpiu::read_attribute(attr, index);
        let val = self.send_checked_query(processor, &req).await?.value();
        if attr == Attribute::BootLunEn {
            self.flags.set_boot_lun_en(val);
        }
        Ok(val)
    }

    /// Writes a device attribute.
    pub async fn write_attribute<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
        attr: Attribute,
        index: u8,
        value: u32,
    ) -> Result<(), UfsError> {
        let req = QueryUpiu::write_attribute(attr, index, value);
        self.send_checked_query(processor, &req).await.map(|_| ())
    }

    /// Reads and parses a descriptor.
    pub async fn read_descriptor<M: Mmio, D: Descriptor>(
        &self,
        processor: &TransferRequestProcessor<M>,
        index: u8,
    ) -> Result<D, UfsError> {
        let req = QueryUpiu::read_typed_descriptor::<D>(index);
        self.send_checked_query(processor, &req).await?.parse_descriptor::<D>()
    }

    /// Reads the Unit Descriptors of LUNs `0..lun_scan_count()`.
    ///
    /// A LUN that the device rejects with a non-zero Query Response (UFS 4.0 section 10.7.9.3
    /// Table 10.47) is skipped as absent.
    ///
    /// # Errors
    ///
    /// Returns any transport error from [`TransferRequestProcessor::send_query_upiu`]. The admin
    /// slot may then be quarantined; the caller decides whether to reset. Returns
    /// [`UfsError::IoError`] for a malformed Unit Descriptor in a successful Query Response.
    pub async fn discover_unit_descriptors<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<Vec<DiscoveredUnit>, UfsError> {
        let mut units = Vec::new();
        for lun in 0..self.lun_scan_count() {
            let req = QueryUpiu::read_typed_descriptor::<UnitDescriptor>(lun);
            // QEMU's hw/ufs sets OCS = 1 (InvalidCommandTableAttributes) instead of OCS = 0 with
            // Query Response = Invalid INDEX (0xFC) when reading an unpopulated LUN's Unit
            // Descriptor.
            let resp = if self.quirks.qemu {
                processor.send_query_upiu_allow_qemu_reject(&req).await?
            } else {
                processor.send_query_upiu(&req).await?
            };
            if resp.header.response != 0 {
                continue;
            }
            let descriptor = resp.parse_descriptor::<UnitDescriptor>().map_err(|err| {
                warn!(lun, err:%; "Malformed Unit Descriptor in successful Query Response");
                UfsError::IoError
            })?;
            units.push(DiscoveredUnit { lun, descriptor });
        }
        Ok(units)
    }

    /// Returns the logical block size of `unit`, or `None` if `bLogicalBlockSize` is outside
    /// `[max(4096, bMinAddrBlockSize * 512), min(bMaxInBufferSize, bMaxOutBufferSize) * 512]`.
    pub fn logical_block_size(&self, unit: &UnitDescriptor) -> Option<u32> {
        let size = 1u32.checked_shl(unit.logical_block_size.into())?;
        let geometry = &self.geometry_descriptor;
        let min = MIN_LOGICAL_BLOCK_SIZE
            .max(u32::from(geometry.min_addr_block_size) * GEOMETRY_SIZE_UNIT);
        let max = u32::from(geometry.max_in_buffer_size.min(geometry.max_out_buffer_size))
            * GEOMETRY_SIZE_UNIT;
        (min..=max).contains(&size).then_some(size)
    }

    /// Sets `fDeviceInit` and polls until the device clears it (UFS 3.1/4.0 section 14.2).
    ///
    /// Each `ReadFlag(DeviceInit)` query uses a floor of [`MIN_DEVICE_INIT_QUERY_TIMEOUT`] (capped
    /// by [`QUERY_TIMEOUT`] and `device_init_timeout`) so a final wake with sub-millisecond budget
    /// left does not time out a healthy query and quarantine `ADMIN_SLOT`; a hung final query may
    /// therefore overshoot `device_init_timeout` by up to that floor.
    pub async fn device_init<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<(), UfsError> {
        self.set_flag(processor, Flag::DeviceInit).await?;
        let deadline = fasync::MonotonicInstant::now().into_zx() + self.device_init_timeout;
        let query_floor =
            MIN_DEVICE_INIT_QUERY_TIMEOUT.min(QUERY_TIMEOUT).min(self.device_init_timeout);
        let budget = || {
            remaining_budget(deadline).inspect_err(|_| {
                error!("Timed out waiting for fDeviceInit to clear");
            })
        };
        loop {
            let remaining = budget()?;
            let poll_timeout = remaining.max(query_floor).min(QUERY_TIMEOUT);
            let resp = self
                .send_checked_query_with_timeout(
                    processor,
                    &QueryUpiu::read_flag(Flag::DeviceInit),
                    poll_timeout,
                )
                .await?;
            if !resp.flag_value() {
                return Ok(());
            }
            let remaining = budget()?;
            if remaining <= DEVICE_INIT_POLL_INTERVAL {
                error!("Timed out waiting for fDeviceInit to clear");
                return Err(UfsError::Timeout);
            }
            fasync::Timer::new(DEVICE_INIT_POLL_INTERVAL).await;
        }
    }

    /// Ensures `bRefClkFreq` is 19.2 MHz on Intel hosts, else 38.4 MHz, skipping the persistent
    /// attribute write when the device already reports the target frequency. Best-effort: query
    /// failures are logged as warnings so devices that reject `bRefClkFreq` do not abort bring-up
    /// or `PowerDown` resume.
    pub async fn init_reference_clock<M: Mmio>(&self, processor: &TransferRequestProcessor<M>) {
        let (frequency, label) = if self.quirks.intel {
            (RefClkFreq::Freq19_2MHz, "19.2 MHz")
        } else {
            (RefClkFreq::Freq38_4MHz, "38.4 MHz")
        };
        let target = frequency as u32;
        match self.read_attribute(processor, Attribute::RefClkFreq, 0).await {
            Ok(current) if current == target => {}
            Ok(_) => {
                if let Err(e) =
                    self.write_attribute(processor, Attribute::RefClkFreq, 0, target).await
                {
                    warn!(frequency:?, err:? = e; "Failed to write bRefClkFreq");
                    return;
                }
                info!(frequency:?; "bRefClkFreq set");
            }
            Err(e) => {
                warn!(err:? = e; "Failed to read bRefClkFreq");
                return;
            }
        }
        self.inspect.reference_clock.set(label);
    }

    /// Reads and caches the Device and Geometry Descriptors and derives the LUN scan bound.
    ///
    /// # Errors
    ///
    /// Returns `InvalidParameter` if Geometry `bMaxNumberLU` is neither 0 nor 1.
    pub async fn read_descriptors<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<(), UfsError> {
        let device: DeviceDescriptor = self.read_descriptor(processor, 0).await?;
        // UFS 4.0 (JESD220F) section 14.1.4.2, Table 14.4; UFS 4.1 (JESD220G) section 14.1.5.2,
        // Table 14.4. Record BARRIER command support (sections 11.3.29 and 13.4.19) in Inspect for
        // diagnostics without advertising BARRIER_SUPPORT to the block layer.
        let barrier_supported = device.supports_barrier();
        info!(
            number_lu = device.number_lu,
            boot_enable = device.boot_enable,
            spec_version = device.spec_version.get(),
            manufacturer_id = device.manufacturer_id.get(),
            barrier_supported;
            "DeviceDescriptor read"
        );
        self.device_descriptor = device;
        self.inspect.barrier_supported.set(barrier_supported);

        let geometry: GeometryDescriptor = self.read_descriptor(processor, 0).await?;
        info!(
            max_number_lu = geometry.max_number_lu,
            total_raw_device_capacity = geometry.total_raw_device_capacity.get();
            "GeometryDescriptor read"
        );
        self.lun_scan_count = match lun_scan_count(geometry.max_number_lu) {
            Some(count) => count,
            None => {
                error!(value = geometry.max_number_lu; "Invalid Geometry Descriptor bMaxNumberLU");
                return Err(UfsError::InvalidParameter);
            }
        };
        self.geometry_descriptor = geometry;
        Ok(())
    }

    fn warn_if_dme_err<T>(name: &str, res: Result<T, UfsError>) -> Option<T> {
        match res {
            Ok(val) => Some(val),
            Err(err) => {
                warn!(err:%; "Failed to read {name}; continuing");
                None
            }
        }
    }

    /// Reads UniPro link version attributes for Inspect at boot and applies timing quirks.
    pub async fn init_unipro_attributes<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<(), UfsError> {
        let controller = processor.controller();
        let remote_version = controller.dme_get(PA_REMOTEVERINFO, 0).await?;
        let local_version = controller.dme_get(PA_LOCALVERINFO, 0).await?;
        self.inspect.remote_version.set(u64::from(remote_version));
        self.inspect.local_version.set(u64::from(local_version));
        self.apply_unipro_timing_quirks_with_mode(processor, false).await;
        Ok(())
    }

    /// Reads UniPro timing attributes and applies host and device hibernate timing quirks for
    /// `PowerDown` resume.
    ///
    /// Reads fresh attributes on every call instead of caching baselines, because every caller
    /// runs after `reset_and_enable` (`HCE = 1` triggers `DME_RESET`, UFSHCI 4.0 section 7.1.1).
    /// Reads peer `PA_TActivate` and granularities only when peer tuning needs them, and treats
    /// quirk reads and writes as best-effort (warn and continue) so tuning never aborts
    /// `PowerDown` resume.
    ///
    /// 1. Apply any host `PA_TActivate` increment first, because peer wake-margin checks compare
    ///    against the updated host value.
    /// 2. Raise device `PA_TActivate` when required so the device PHY receiver wakes before the
    ///    host finishes transmitting a hibernate-exit burst.
    /// 3. Increment host `PA_Hibern8Time` when required by the device and publish Inspect state.
    pub async fn apply_unipro_timing_quirks<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
    ) {
        self.apply_unipro_timing_quirks_with_mode(processor, true).await;
    }

    async fn apply_unipro_timing_quirks_with_mode<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
        on_resume: bool,
    ) {
        let controller = processor.controller();
        let device_quirks = self.device_quirks();
        let need_host_t_activate = !on_resume
            || self.quirks.increment_host_pa_tactivate
            || self.quirks.intel
            || device_quirks.raise_peer_pa_tactivate;
        let mut host_t_activate = if need_host_t_activate {
            Self::warn_if_dme_err("host PA_TActivate", controller.dme_get(PA_TACTIVATE, 0).await)
        } else {
            None
        };
        // Certain UFSHCI host controllers need +1 PA_Granularity unit on local PA_TActivate so the
        // M-PHY RX has enough wake margin on Hibern8 exit. Apply this before peer PA_TActivate
        // comparisons so peer margins are computed against the updated local value.
        if self.quirks.increment_host_pa_tactivate
            && let Some(t_activate) = host_t_activate
        {
            let new_host_t_activate = t_activate.saturating_add(1);
            match controller.dme_set(PA_TACTIVATE, 0, new_host_t_activate).await {
                Ok(()) => host_t_activate = Some(new_host_t_activate),
                Err(err) => warn!(err:%; "Failed to increment host PA_TActivate; continuing"),
            }
        }
        if self.quirks.intel
            && let Some(t_activate) = host_t_activate
        {
            let t_activate = t_activate.saturating_add(INTEL_PEER_T_ACTIVATE_INCREMENT);
            if let Err(err) = controller.dme_peer_set(PA_TACTIVATE, 0, t_activate).await {
                warn!(err:%; "Failed to apply Intel peer PA_TActivate quirk; continuing");
            }
        }
        let (mut device_t_activate, host_granularity, device_granularity) =
            if !on_resume || (device_quirks.raise_peer_pa_tactivate && host_t_activate.is_some()) {
                (
                    Self::warn_if_dme_err(
                        "peer PA_TActivate",
                        controller.dme_peer_get(PA_TACTIVATE, 0).await,
                    ),
                    Self::warn_if_dme_err(
                        "host PA_Granularity",
                        controller.dme_get(PA_GRANULARITY, 0).await,
                    ),
                    Self::warn_if_dme_err(
                        "peer PA_Granularity",
                        controller.dme_peer_get(PA_GRANULARITY, 0).await,
                    ),
                )
            } else {
                (None, None, None)
            };
        if device_quirks.raise_peer_pa_tactivate
            && let (Some(host_t), Some(device_t), Some(host_gran), Some(device_gran)) =
                (host_t_activate, device_t_activate, host_granularity, device_granularity)
        {
            match (pa_granularity_to_us(host_gran), pa_granularity_to_us(device_gran)) {
                (Some(host_gran_us), Some(peer_gran_us)) => {
                    let host_t_activate_us = u64::from(host_t) * host_gran_us;
                    let peer_t_activate_us = u64::from(device_t) * peer_gran_us;
                    if host_t_activate_us >= peer_t_activate_us {
                        let new_peer = (host_t_activate_us / peer_gran_us) + 1;
                        let new_peer_t_activate = u32::try_from(new_peer).unwrap_or(u32::MAX);
                        match controller.dme_peer_set(PA_TACTIVATE, 0, new_peer_t_activate).await {
                            Ok(()) => device_t_activate = Some(new_peer_t_activate),
                            Err(err) => {
                                warn!(err:%; "Failed to raise peer PA_TActivate; continuing");
                            }
                        }
                    }
                }
                _ => {
                    warn!(
                        host_granularity = host_gran,
                        device_granularity = device_gran;
                        "Invalid link timing granularity; skipping peer activate-time quirk"
                    );
                }
            }
        }
        if device_quirks.bump_host_hibern8_time
            && let Some(base_hibern8_time) = Self::warn_if_dme_err(
                "host PA_Hibern8Time",
                controller.dme_get(PA_HIBERN8TIME, 0).await,
            )
        {
            let new_hibern8_time = base_hibern8_time.saturating_add(1);
            match controller.dme_set(PA_HIBERN8TIME, 0, new_hibern8_time).await {
                Ok(()) => {
                    self.inspect.host_hibern8_time.set(u64::from(new_hibern8_time));
                }
                Err(err) => {
                    warn!(err:%; "Failed to increment host PA_Hibern8Time; continuing");
                }
            }
        }
        if let Some(v) = host_t_activate {
            self.inspect.host_t_activate.set(u64::from(v));
        }
        if let Some(v) = device_t_activate {
            self.inspect.device_t_activate.set(u64::from(v));
        }
        if let Some(v) = host_granularity {
            self.inspect.host_granularity.set(u64::from(v));
        }
        if let Some(v) = device_granularity {
            self.inspect.device_granularity.set(u64::from(v));
        }
    }

    /// Reads a local or peer `PA_Avail{Tx,Rx}DataLanes` attribute.
    ///
    /// Returns `Ok(None)` and warns on `0` or non-timeout errors (best-effort check).
    ///
    /// # Errors
    ///
    /// Propagates [`UfsError::Timeout`] immediately so a stalled link fails fast.
    async fn read_avail_lanes<M: Mmio>(
        &self,
        controller: &UfsController<M>,
        label: &str,
        opcode: UicCommandOpcode,
        attribute: u16,
    ) -> Result<Option<u32>, UfsError> {
        let cmd = UicCommand::dme(opcode, attribute, 0, 0);
        match controller.send_uic_command_with_timeout(&cmd, self.power_mode_change_timeout).await {
            Ok(0) => {
                warn!(attribute = label; "Unexpected zero available lanes during lane check");
                Ok(None)
            }
            Ok(lanes) => Ok(Some(lanes)),
            Err(UfsError::Timeout) => Err(UfsError::Timeout),
            Err(err) => {
                warn!(attribute = label, err:%; "Failed to read available lanes for lane check");
                Ok(None)
            }
        }
    }

    /// Queries connected TX/RX data lanes (`PA_Connected{Tx,Rx}DataLanes`) and compares them
    /// against local and peer available lanes (`PA_Avail{Tx,Rx}DataLanes`).
    ///
    /// Host TX lanes connect to peer RX lanes, and host RX lanes connect to peer TX lanes. So
    /// this compares host TX to `min(local_avail_tx, peer_avail_rx)` and host RX to
    /// `min(local_avail_rx, peer_avail_tx)`. Skips peer DME reads when connected lanes already
    /// match local availability.
    ///
    /// # Errors
    ///
    /// Returns `IoError` if connected TX or RX lanes are zero, `Timeout` if holding auto-hibernate
    /// or reading lane attributes times out, or the DME error from reading connected lanes.
    pub async fn query_connected_lanes<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<ConnectedLanes, UfsError> {
        let controller = processor.controller();
        let hold = controller.hold_auto_hibernate(self.power_mode_change_timeout).await?;
        self.query_connected_lanes_held(controller, &hold).await
    }

    async fn query_connected_lanes_held<M: Mmio>(
        &self,
        controller: &UfsController<M>,
        _hold: &AutoHibernateHoldGuard<'_, M>,
    ) -> Result<ConnectedLanes, UfsError> {
        let tx = controller.dme_get(PA_CONNECTEDTXDATALANES, 0).await?;
        let rx = controller.dme_get(PA_CONNECTEDRXDATALANES, 0).await?;
        if tx == 0 || rx == 0 {
            error!(connected_tx = tx, connected_rx = rx; "Invalid connected data lane count");
            return Err(UfsError::IoError);
        }
        let local_avail_tx = self
            .read_avail_lanes(
                controller,
                "local PA_AvailTxDataLanes",
                UicCommandOpcode::DmeGet,
                PA_AVAILTXDATALANES,
            )
            .await?;
        let local_avail_rx = self
            .read_avail_lanes(
                controller,
                "local PA_AvailRxDataLanes",
                UicCommandOpcode::DmeGet,
                PA_AVAILRXDATALANES,
            )
            .await?;
        // Since `min(local, peer) <= local`, a direction can be degraded only when connected lanes
        // are strictly below local availability.
        let peer_avail_rx = if local_avail_tx.is_some_and(|local| tx < local) {
            self.read_avail_lanes(
                controller,
                "peer PA_AvailRxDataLanes",
                UicCommandOpcode::DmePeerGet,
                PA_AVAILRXDATALANES,
            )
            .await?
        } else {
            None
        };
        let peer_avail_tx = if local_avail_rx.is_some_and(|local| rx < local) {
            self.read_avail_lanes(
                controller,
                "peer PA_AvailTxDataLanes",
                UicCommandOpcode::DmePeerGet,
                PA_AVAILTXDATALANES,
            )
            .await?
        } else {
            None
        };
        let tx_degraded = local_avail_tx
            .zip(peer_avail_rx)
            .is_some_and(|(local, peer_rx)| tx < local.min(peer_rx));
        let rx_degraded = local_avail_rx
            .zip(peer_avail_tx)
            .is_some_and(|(local, peer_tx)| rx < local.min(peer_tx));
        Ok(ConnectedLanes {
            tx,
            rx,
            degraded: tx_degraded || rx_degraded,
            local_avail_tx,
            local_avail_rx,
            peer_avail_rx,
            peer_avail_tx,
        })
    }

    /// Queries host and peer maximum RX high-speed gears and rejects zero.
    async fn query_hs_gears<M: Mmio>(
        controller: &UfsController<M>,
    ) -> Result<(u32, u32), UfsError> {
        let rx_gear = controller.dme_get(PA_MAXRXHSGEAR, 0).await?;
        let peer_rx_gear = controller.dme_peer_get(PA_MAXRXHSGEAR, 0).await?;
        if rx_gear == 0 || peer_rx_gear == 0 {
            error!(
                host_max_gear = rx_gear,
                peer_max_gear = peer_rx_gear;
                "No shared high-speed gear supported"
            );
            return Err(UfsError::IoError);
        }
        Ok((rx_gear, peer_rx_gear))
    }
    /// Programs active lane counts, high-speed gear, termination, Series B, and data-link timeout
    /// attributes before switching to high-speed mode (enabling initial adaptation at Gear 4+).
    async fn set_power_mode_attributes<M: Mmio>(
        controller: &UfsController<M>,
        caps: LinkCaps,
        hs_gear: u32,
    ) -> Result<(), UfsError> {
        let mut settings = vec![
            (PA_ACTIVETXDATALANES, caps.active_lanes),
            (PA_ACTIVERXDATALANES, caps.active_lanes),
            (PA_TXGEAR, hs_gear),
            (PA_RXGEAR, hs_gear),
        ];
        if hs_gear >= HS_GEAR_ADAPT_MIN {
            settings.push((PA_TXHSADAPTTYPE, PA_INITIAL_ADAPT));
        }
        settings.extend([
            (PA_TXTERMINATION, TERMINATION_ON),
            (PA_RXTERMINATION, TERMINATION_ON),
            (PA_HSSERIES, HS_SERIES_B),
            (PA_PWRMODEUSERDATA0, DL_FC0_PROTECTION_TIMEOUT_VAL),
            (PA_PWRMODEUSERDATA1, DL_TC0_REPLAY_TIMEOUT_VAL),
            (PA_PWRMODEUSERDATA2, DL_AFC0_REQ_TIMEOUT_VAL),
            (PA_PWRMODEUSERDATA3, DL_FC0_PROTECTION_TIMEOUT_VAL),
            (PA_PWRMODEUSERDATA4, DL_TC0_REPLAY_TIMEOUT_VAL),
            (PA_PWRMODEUSERDATA5, DL_AFC0_REQ_TIMEOUT_VAL),
            (DME_LOCAL_FC0_PROTECTION_TIMEOUT_VAL, DL_FC0_PROTECTION_TIMEOUT_VAL),
            (DME_LOCAL_TC0_REPLAY_TIMEOUT_VAL, DL_TC0_REPLAY_TIMEOUT_VAL),
            (DME_LOCAL_AFC0_REQ_TIMEOUT_VAL, DL_AFC0_REQ_TIMEOUT_VAL),
        ]);
        for (attribute, value) in settings {
            controller.dme_set(attribute, 0, value).await?;
        }
        Ok(())
    }

    /// Queries connected lanes and switches the link to high-speed mode, continuing with a warning
    /// if fewer lanes connected than both endpoints support.
    ///
    /// Initial bring-up calls [`Self::query_connected_lanes`] first so it can reset once before
    /// touching the PHY or power-mode attributes, then calls
    /// [`Self::init_uic_power_mode_with_lanes`].
    pub async fn init_uic_power_mode<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
        phy: Option<&fufs_phy::UfsPhyProxy>,
    ) -> Result<(), UfsError> {
        let controller = processor.controller();
        let hold = controller.hold_auto_hibernate(self.power_mode_change_timeout).await?;
        let lanes = self.query_connected_lanes_held(controller, &hold).await?;
        self.init_uic_power_mode_with_lanes_held(controller, phy, lanes, &hold).await
    }

    /// Switches the link to high-speed mode using `lanes` from [`Self::query_connected_lanes`].
    ///
    /// 1. Hold auto-hibernate off so the link stays active across DME commands.
    /// 2. Warn if `lanes.degraded` is true and clamp asymmetric lanes to `min(lanes.tx, lanes.rx)`
    ///    (a UFS device supports 1 TX and 1 RX lane, or 2 of each: UFS 4.0 section 9.6.6,
    ///    Table 9.2 note).
    /// 3. Read local and peer max high-speed gears (fail if zero), run PHY `PrePowerModeChange`
    ///    if attached, and write active lanes, gear, termination, Series B, and DL timeouts.
    /// 4. Commit `Fast_Mode` (`PA_PWRMode`, UFSHCI 4.0 section 7.4) once. On failure, the caller
    ///    decides whether to reset the controller and retry.
    /// 5. Record Inspect properties and log the first success at `INFO` and later ones at `DEBUG`.
    ///
    /// # Errors
    ///
    /// Returns `IoError` on zero gear, [`UfsError::PhyError`] on PHY failure, or the `PA_PWRMode`
    /// error (`Timeout`, [`UfsError::UicError`], or [`UfsError::PowerModeError`]) if the switch
    /// fails.
    pub async fn init_uic_power_mode_with_lanes<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
        phy: Option<&fufs_phy::UfsPhyProxy>,
        lanes: ConnectedLanes,
    ) -> Result<(), UfsError> {
        let controller = processor.controller();
        let hold = controller.hold_auto_hibernate(self.power_mode_change_timeout).await?;
        self.init_uic_power_mode_with_lanes_held(controller, phy, lanes, &hold).await
    }

    async fn init_uic_power_mode_with_lanes_held<M: Mmio>(
        &mut self,
        controller: &UfsController<M>,
        phy: Option<&fufs_phy::UfsPhyProxy>,
        lanes: ConnectedLanes,
        _hold: &AutoHibernateHoldGuard<'_, M>,
    ) -> Result<(), UfsError> {
        debug_assert!(lanes.tx > 0 && lanes.rx > 0, "callers validate non-zero connected lanes");
        if lanes.degraded {
            warn!(
                connected_tx = lanes.tx,
                connected_rx = lanes.rx,
                local_avail_tx:? = lanes.local_avail_tx,
                local_avail_rx:? = lanes.local_avail_rx,
                peer_avail_rx:? = lanes.peer_avail_rx,
                peer_avail_tx:? = lanes.peer_avail_tx;
                "Connected lanes below available; continuing on symmetric active lanes"
            );
        }
        // UFS 4.0 (JESD220F) section 9.6.6, Table 9.2 note specifies that a device supports one TX
        // and one RX lane, or two of each. Clamp asymmetric connected counts to the smaller side
        // so we never request an asymmetric power mode.
        let active_lanes = lanes.tx.min(lanes.rx);
        if lanes.tx != lanes.rx {
            warn!(
                connected_tx = lanes.tx,
                connected_rx = lanes.rx,
                active_lanes;
                "Asymmetric connected data lanes; clamping active TX and RX lanes symmetrically"
            );
            #[cfg(test)]
            self.asymmetric_lane_warning_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let (rx_gear, peer_rx_gear) = Self::query_hs_gears(controller).await?;
        let caps = LinkCaps { active_lanes, rx_gear, peer_rx_gear };
        if let Some(phy) = phy
            && let Err(err) = crate::map_phy_result(
                self.run_power_step(PowerStep::PhyPrePowerModeChange, phy.pre_power_mode_change())
                    .await,
            )
        {
            warn!(err:%; "PHY pre-gear-switch preparation failed");
            return Err(err);
        }

        let hs_gear = caps.rx_gear.min(caps.peer_rx_gear);
        Self::set_power_mode_attributes(controller, caps, hs_gear).await?;

        // A host `PA_PWRMode` change ends in `PWR_LOCAL`, `PWR_ERROR_CAP`, or `PWR_FATAL_ERROR`,
        // never `PWR_BUSY` (UFSHCI 4.0 section 7.4). No failure result asks the host to try again,
        // so the driver sends the command once. The caller decides whether to reset the controller
        // and retry.
        controller
            .change_power_mode(FAST_PWR_MODE, self.power_mode_change_timeout)
            .await
            .inspect_err(|e| {
                warn!(
                    gear = hs_gear,
                    tx_lanes = caps.active_lanes,
                    rx_lanes = caps.active_lanes,
                    connected_tx = lanes.tx,
                    connected_rx = lanes.rx,
                    err:% = e;
                    "High-speed gear switch failed"
                );
            })?;

        if self.quirks.intel {
            // Intel workaround: settle the link and clear pending DME errors via a probe.
            fasync::Timer::new(zx::MonotonicInstant::after(INTEL_POST_POWER_MODE_DELAY)).await;
            controller.dme_peer_get(PA_GRANULARITY, 0).await?;
        }
        self.inspect.pa_active_tx_data_lanes.set(u64::from(caps.active_lanes));
        self.inspect.pa_active_rx_data_lanes.set(u64::from(caps.active_lanes));
        self.inspect.pa_max_rx_hs_gear.set(u64::from(caps.rx_gear));
        self.inspect.pa_tx_gear.set(u64::from(hs_gear));
        self.inspect.pa_rx_gear.set(u64::from(hs_gear));
        self.inspect.tx_termination.set(true);
        self.inspect.rx_termination.set(true);
        self.inspect.pa_hs_series.set(u64::from(HS_SERIES_B));
        self.inspect.power_mode.set(u64::from(FAST_PWR_MODE));
        let level = if self.power_mode_logged {
            Level::Debug
        } else {
            self.power_mode_logged = true;
            Level::Info
        };
        log!(
            level,
            gear = hs_gear,
            tx_lanes = caps.active_lanes,
            rx_lanes = caps.active_lanes,
            host_max_gear = caps.rx_gear,
            peer_max_gear = caps.peer_rx_gear;
            "Link switched to high-speed mode"
        );
        Ok(())
    }

    /// Verifies that `bCurrentPowerMode` is `Active`, then sets `bActiveICCLevel` to the highest
    /// level.
    ///
    /// # Errors
    ///
    /// Returns `IoError` if the device is not `Active`, or the query error.
    pub async fn init_ufs_power_mode<M: Mmio>(
        &self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<(), UfsError> {
        let power_mode = self.read_attribute(processor, Attribute::CurrentPowerMode, 0).await?;
        self.inspect.b_current_power_mode.set(u64::from(power_mode));
        if power_mode != UfsPowerMode::Active as u32 {
            error!(power_mode; "Initial bCurrentPowerMode is not Active");
            return Err(UfsError::IoError);
        }
        self.write_attribute(processor, Attribute::ActiveIccLevel, 0, HIGHEST_ACTIVE_ICC_LEVEL)
            .await?;
        self.inspect.b_active_icc_level.set(u64::from(HIGHEST_ACTIVE_ICC_LEVEL));
        self.inspect.power_condition.set(StartStopPowerCondition::Active as u64);
        self.inspect.link_state.set(LinkState::Active as u64);
        Ok(())
    }

    /// Disables WriteBooster and its flush flags. Best-effort: failures are logged and ignored.
    pub async fn disable_write_booster<M: Mmio>(&self, processor: &TransferRequestProcessor<M>) {
        let lun = self.write_booster_buffer_lun;
        if let Err(e) = self.clear_flag_at_index(processor, Flag::WbBufferFlushEn, lun).await {
            warn!(lun, err:? = e; "Failed to clear fWBBufferFlushEn");
        }
        self.flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, false);
        if let Err(e) =
            self.clear_flag_at_index(processor, Flag::WbBufferFlushDuringHibernate, lun).await
        {
            warn!(lun, err:? = e; "Failed to clear fWBBufferFlushDuringHibernate");
        }
        self.flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, false);
        if let Err(e) = self.clear_flag_at_index(processor, Flag::WriteBoosterEn, lun).await {
            warn!(lun, err:? = e; "Failed to clear fWriteBoosterEn");
        }
        self.flags.set(fufs::FlagType::WriteBoosterEn, false);
        self.flags.set_wb_dedicated_lun(None);
        self.inspect.write_booster_dedicated_lu.set(0);
        self.inspect.write_booster_buffer_size_in_bytes.set(0);
    }

    /// Enables background operations and, if supported and usable, WriteBooster. `units` are the
    /// discovered Unit Descriptors (for LU-dedicated WriteBooster buffers).
    pub async fn configure_features<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
        units: &[DiscoveredUnit],
    ) {
        self.flags.set_wb_dedicated_lun(None);
        self.flags.set(fufs::FlagType::BackgroundOpsEn, false);
        self.flags.set(fufs::FlagType::WriteBoosterEn, false);
        self.flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, false);
        self.flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, false);
        self.write_booster_buffer_lun = 0;
        self.inspect.write_booster_dedicated_lu.set(0);
        self.inspect.write_booster_buffer_size_in_bytes.set(0);
        match self.set_flag(processor, Flag::BackgroundOpsEn).await {
            Ok(()) => {
                self.flags.set(fufs::FlagType::BackgroundOpsEn, true);
                info!("Background operations enabled");
            }
            Err(e) => warn!(err:? = e; "Failed to enable fBackgroundOpsEn"),
        }

        let extended_features = self.device_descriptor.extended_ufs_features_support.get();
        if extended_features & EXTENDED_FEATURE_WRITE_BOOSTER == 0 {
            return;
        }

        let raw_buffer_type = self.device_descriptor.write_booster_buffer_type;
        self.inspect.write_booster_buffer_type.set(u64::from(raw_buffer_type));
        self.inspect
            .user_space_configuration_option
            .set(u64::from(self.device_descriptor.write_booster_buffer_preserve_user_space_en));
        let Some(buffer_type) = WriteBoosterBufferType::from_raw(raw_buffer_type) else {
            warn!(buffer_type = raw_buffer_type; "Unsupported WriteBooster buffer type, disabling");
            self.disable_write_booster(processor).await;
            return;
        };
        let (alloc_units, buffer_lun) = match buffer_type {
            WriteBoosterBufferType::Shared => {
                (self.device_descriptor.num_shared_write_booster_buffer_alloc_units.get(), 0)
            }
            WriteBoosterBufferType::LuDedicated => units
                .iter()
                .filter(|unit| unit.descriptor.lu_enable == LU_ENABLED)
                .map(|unit| {
                    (unit.descriptor.lu_num_write_booster_buffer_alloc_units.get(), unit.lun)
                })
                .find(|&(alloc_units, _)| alloc_units > 0)
                .unwrap_or((0, 0)),
        };
        self.write_booster_buffer_lun = buffer_lun;

        if alloc_units == 0 {
            warn!("WriteBooster buffer has no allocation units, disabling");
            self.disable_write_booster(processor).await;
            return;
        }

        match self.read_attribute(processor, Attribute::WbBufferLifeTimeEst, buffer_lun).await {
            Ok(WRITE_BOOSTER_LIFETIME_EXCEEDED) => {
                warn!(lun = buffer_lun; "WriteBooster buffer lifetime exceeded, disabling");
                self.disable_write_booster(processor).await;
                return;
            }
            Err(e) => {
                warn!(
                    lun = buffer_lun,
                    err:% = e;
                    "Failed to read WriteBooster lifetime, disabling",
                );
                self.disable_write_booster(processor).await;
                return;
            }
            Ok(_) => {}
        }

        if let Err(e) = self.set_flag_at_index(processor, Flag::WriteBoosterEn, buffer_lun).await {
            warn!(lun = buffer_lun, err:? = e; "Failed to enable fWriteBoosterEn");
            self.disable_write_booster(processor).await;
            return;
        }
        self.flags.set_wb_dedicated_lun(
            (buffer_type == WriteBoosterBufferType::LuDedicated).then_some(buffer_lun),
        );
        self.flags.set(fufs::FlagType::WriteBoosterEn, true);
        if let Err(e) =
            self.set_flag_at_index(processor, Flag::WbBufferFlushDuringHibernate, buffer_lun).await
        {
            warn!(lun = buffer_lun, err:? = e; "Failed to enable fWBBufferFlushDuringHibernate");
            self.disable_write_booster(processor).await;
            return;
        }
        self.flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, true);
        if buffer_type == WriteBoosterBufferType::LuDedicated {
            self.inspect.write_booster_dedicated_lu.set(u64::from(buffer_lun));
        }

        let buffer_bytes = u64::from(alloc_units)
            .saturating_mul(self.geometry_descriptor.allocation_unit_size.into())
            .saturating_mul(self.geometry_descriptor.segment_size.get().into())
            .saturating_mul(SEGMENT_SIZE_UNIT);
        self.inspect.write_booster_buffer_size_in_bytes.set(buffer_bytes);

        info!(
            buffer_type:? = buffer_type,
            lun = buffer_lun,
            size_mib = buffer_bytes / (1024 * 1024);
            "WriteBooster enabled"
        );
    }

    /// Toggles idle WriteBooster buffer flushing (`fWriteBoosterBufferFlushEn`) and returns
    /// whether a flush is needed.
    ///
    /// Enables flushing when available single-level cell (SLC) buffer space falls below 40%
    /// (`WRITE_BOOSTER_FLUSH_THRESHOLD`, UFS 4.0 sections 13.4.18.1 and 14.3, Table 14.28) and
    /// buffered data is non-zero, keeping the common `>= 40%` path to one attribute read.
    /// Disables WriteBooster permanently if its flash lifetime is exhausted.
    pub async fn update_write_booster_flush<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<bool, UfsError> {
        if !self.flags.wb_enabled() {
            return Ok(false);
        }
        let lun = self.write_booster_buffer_lun;
        let avail = self.read_attribute(processor, Attribute::AvailableWbBufferSize, lun).await?;
        let need_flush = if avail < WRITE_BOOSTER_FLUSH_THRESHOLD {
            let current =
                self.read_attribute(processor, Attribute::CurrentWbBufferSize, lun).await?;
            if current == 0 {
                false
            } else {
                let life =
                    self.read_attribute(processor, Attribute::WbBufferLifeTimeEst, lun).await?;
                if life == WRITE_BOOSTER_LIFETIME_EXCEEDED {
                    warn!(lun; "WriteBooster buffer lifetime exceeded, disabling");
                    self.disable_write_booster(processor).await;
                    return Ok(false);
                }
                true
            }
        } else {
            false
        };
        if need_flush != self.flags.wb_flush_enabled() {
            if need_flush {
                self.set_flag_at_index(processor, Flag::WbBufferFlushEn, lun).await?;
            } else {
                self.clear_flag_at_index(processor, Flag::WbBufferFlushEn, lun).await?;
            }
            self.flags.set(fufs::FlagType::WriteBoosterBufferFlushEn, need_flush);
        }
        Ok(need_flush)
    }

    /// Checks whether the device reports urgent background work, enabling `fBackgroundOpsEn` if
    /// needed (`bBackgroundOpStatus >= 0x02`).
    pub async fn check_urgent_background_ops<M: Mmio>(
        &mut self,
        processor: &TransferRequestProcessor<M>,
    ) -> Result<bool, UfsError> {
        let status = self.read_attribute(processor, Attribute::BackgroundOpStatus, 0).await?;
        let need_bkop = status >= URGENT_BKOP_THRESHOLD;
        if need_bkop && !self.flags.background_ops_enabled() {
            self.set_flag(processor, Flag::BackgroundOpsEn).await?;
            self.flags.set(fufs::FlagType::BackgroundOpsEn, true);
        }
        Ok(need_bkop)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use std::{mem, thread};

    use diagnostics_assertions::assert_data_tree;
    use fuchsia_inspect as inspect;
    use mmio::{ReadableRegister, Register};
    use zerocopy::IntoBytes;
    use zerocopy::byteorder::big_endian::{U16, U32, U64};

    use super::*;
    use crate::UfsError;
    use crate::constants::{
        COMMAND_TIMEOUT, EXTENDED_FEATURE_BARRIER, GOOGLE_UFSHCI_MANUFACTURER_ID,
        PA_AVAILRXDATALANES, PA_AVAILTXDATALANES, PA_CONNECTEDRXDATALANES, PA_CONNECTEDTXDATALANES,
        PA_MAXRXHSGEAR, PA_PWRMODE, SAMSUNG_MANUFACTURER_ID,
    };
    use crate::descriptors::DescriptorType;
    use crate::query::{QueryOpcode, QueryUpiu};
    use crate::registers::{
        HostControllerIdentificationReg, PowerModeStatus, UicCommandArgument1Reg,
        UicCommandArgument3Reg,
    };
    use crate::request_list::SlotState;
    use crate::testing::fake_ufs::{
        complete_uic_command, hcs_power_mode_status, uic_hardware, uic_opcode, wait_until,
    };
    use crate::testing::{
        ADMIN_SLOT, OCS_SUCCESS, POWER_MODE_CHANGE_UIC_COMMANDS_G4, UicRecord, answer_queries,
        create_test_processor, fake_uic_device, fake_utp, link_capabilities, slot_state,
        test_power,
    };
    use crate::uic::UicCommandOpcode;
    use crate::upiu::UpiuTransactionCode;

    #[fuchsia::test]
    fn test_logical_block_size_validation() {
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        // bMinAddrBlockSize = 4 KiB, bMaxIn/OutBufferSize = 8 KiB / 16 KiB.
        device_manager.geometry_descriptor.min_addr_block_size = 8;
        device_manager.geometry_descriptor.max_in_buffer_size = 16;
        device_manager.geometry_descriptor.max_out_buffer_size = 32;
        let unit = |shift| UnitDescriptor { logical_block_size: shift, ..Default::default() };

        assert_eq!(device_manager.logical_block_size(&unit(12)), Some(4096));
        assert_eq!(device_manager.logical_block_size(&unit(13)), Some(8192));
        // Below 4096, above min(bMaxIn, bMaxOut) and shift overflow.
        assert_eq!(device_manager.logical_block_size(&unit(9)), None);
        assert_eq!(device_manager.logical_block_size(&unit(14)), None);
        assert_eq!(device_manager.logical_block_size(&unit(32)), None);
        assert_eq!(device_manager.logical_block_size(&unit(0xFF)), None);

        // bMinAddrBlockSize raises the lower bound.
        device_manager.geometry_descriptor.min_addr_block_size = 16;
        assert_eq!(device_manager.logical_block_size(&unit(12)), None);
        assert_eq!(device_manager.logical_block_size(&unit(13)), Some(8192));
    }

    /// As [`POWER_MODE_CHANGE_UIC_COMMANDS_G4`] for an HS-G3 peer (no `PA_TxHsAdaptType`).
    const POWER_MODE_CHANGE_UIC_COMMANDS_G3: usize = 23;
    /// UIC commands issued by `init_unipro_attributes`: 4 `DME_GET`s and 2 `DME_PEER_GET`s.
    const UNIPRO_ATTRIBUTE_UIC_COMMANDS: usize = 6;
    /// Base UIC commands issued by `apply_unipro_timing_quirks` (skips boot-only version reads).
    const UNIPRO_TIMING_QUIRK_UIC_COMMANDS: usize = 4;

    /// Returns the value written by the `opcode` command of `attribute` in `records`.
    fn uic_written(records: &[UicRecord], opcode: UicCommandOpcode, attribute: u16) -> Option<u32> {
        records
            .iter()
            .find(|r| r.opcode == opcode as u32 && r.attribute == attribute)
            .map(|r| r.arg3)
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(4, 4),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TXGEAR), Some(4));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_RXGEAR), Some(4));
        assert!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TXHSADAPTTYPE).is_some());
        assert_eq!(
            uic_written(&records, UicCommandOpcode::DmeSet, PA_PWRMODE),
            Some(FAST_PWR_MODE)
        );
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_negotiates_symmetric_hs_gear() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A (local > peer): HS-G5 host + HS-G4 device -> symmetric HS-G4 + PA_TxHsAdaptType.
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(5, 4),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TXGEAR), Some(4));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_RXGEAR), Some(4));
        assert_eq!(
            uic_written(&records, UicCommandOpcode::DmeSet, PA_TXHSADAPTTYPE),
            Some(PA_INITIAL_ADAPT)
        );

        // Case B (local < peer): HS-G3 host + HS-G5 device -> symmetric HS-G3, no PA_TxHsAdaptType.
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G3,
            link_capabilities(3, 5),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TXGEAR), Some(3));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_RXGEAR), Some(3));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TXHSADAPTTYPE), None);
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_requires_power_local() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerOk);
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(4, 4),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert!(matches!(
            device_manager.init_uic_power_mode(&processor, None).await,
            Err(UfsError::PowerModeError { .. })
        ));
        assert!(!device_manager.power_mode_logged);
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_requeries_capabilities_on_each_switch() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        // Each switch re-reads all 6 lane and gear attributes (23 commands for an HS-G3 peer).
        // Connected lanes match local availability, so no peer `PA_Avail*` reads run.
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G3 * 2,
            link_capabilities(4, 3),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert!(!device_manager.power_mode_logged);
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        assert!(device_manager.power_mode_logged);
        assert_eq!(device_manager.init_uic_power_mode(&processor, None).await, Ok(()));
        assert!(device_manager.power_mode_logged);
        let records = hardware.join().unwrap();
        let cap_reads: Vec<(usize, u32, u16)> = records
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.opcode == UicCommandOpcode::DmeGet as u32
                    || r.opcode == UicCommandOpcode::DmePeerGet as u32
            })
            .map(|(i, r)| (i, r.opcode, r.attribute))
            .collect();
        let second_start = POWER_MODE_CHANGE_UIC_COMMANDS_G3;
        assert_eq!(
            cap_reads,
            vec![
                (0, UicCommandOpcode::DmeGet as u32, PA_CONNECTEDTXDATALANES),
                (1, UicCommandOpcode::DmeGet as u32, PA_CONNECTEDRXDATALANES),
                (2, UicCommandOpcode::DmeGet as u32, PA_AVAILTXDATALANES),
                (3, UicCommandOpcode::DmeGet as u32, PA_AVAILRXDATALANES),
                (4, UicCommandOpcode::DmeGet as u32, PA_MAXRXHSGEAR),
                (5, UicCommandOpcode::DmePeerGet as u32, PA_MAXRXHSGEAR),
                (second_start, UicCommandOpcode::DmeGet as u32, PA_CONNECTEDTXDATALANES),
                (second_start + 1, UicCommandOpcode::DmeGet as u32, PA_CONNECTEDRXDATALANES),
                (second_start + 2, UicCommandOpcode::DmeGet as u32, PA_AVAILTXDATALANES),
                (second_start + 3, UicCommandOpcode::DmeGet as u32, PA_AVAILRXDATALANES),
                (second_start + 4, UicCommandOpcode::DmeGet as u32, PA_MAXRXHSGEAR),
                (second_start + 5, UicCommandOpcode::DmePeerGet as u32, PA_MAXRXHSGEAR),
            ],
            "full-lane switches must re-query local caps without peer PA_Avail* reads"
        );
        // Both power mode changes negotiate symmetric TX and RX gears capped to min(local, peer).
        let tx_gears: Vec<u32> = records
            .iter()
            .filter(|r| r.opcode == UicCommandOpcode::DmeSet as u32 && r.attribute == PA_TXGEAR)
            .map(|r| r.arg3)
            .collect();
        let rx_gears: Vec<u32> = records
            .iter()
            .filter(|r| r.opcode == UicCommandOpcode::DmeSet as u32 && r.attribute == PA_RXGEAR)
            .map(|r| r.arg3)
            .collect();
        assert_eq!(tx_gears, vec![3, 3]);
        assert_eq!(rx_gears, vec![3, 3]);
    }

    #[fuchsia::test]
    async fn test_restore_config_skips_unipro_attributes() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        // bRefClkFreq read + write, bActiveICCLevel write, plus WriteBoosterEn and
        // WbBufferFlushDuringHibernate (fWBBufferFlushEn is intentionally left cleared).
        let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 5, |_| {});
        // Only the power mode change (24 commands): on a non-Intel host the UniPro attribute
        // reads (`PA_RemoteVerInfo`, `PA_TActivate`, `PA_Granularity`) are not repeated.
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(4, 4),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.flags.set(fufs::FlagType::WriteBoosterEn, true);
        device_manager.flags.set(fufs::FlagType::WriteBoosterBufferFlushHibernate, true);
        device_manager.write_booster_buffer_lun = 1;
        let power =
            crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
        let mut guard = power.lock().await;
        assert_eq!(guard.restore_config().await, Ok(()));
        assert!(!guard.flags.wb_flush_enabled());
        let records = hardware.join().unwrap();
        assert_eq!(records.len(), POWER_MODE_CHANGE_UIC_COMMANDS_G4);
        for attribute in [PA_REMOTEVERINFO, PA_TACTIVATE, PA_GRANULARITY] {
            assert!(
                records.iter().all(|r| r.attribute != attribute),
                "UniPro attribute {attribute:#x} re-read"
            );
        }
        let requests = queries.join().unwrap();
        assert_eq!(
            requests.iter().map(|q| (q.opcode, q.idn)).collect::<Vec<_>>(),
            vec![
                (QueryOpcode::ReadAttribute as u8, Attribute::RefClkFreq as u8),
                (QueryOpcode::WriteAttribute as u8, Attribute::RefClkFreq as u8),
                (QueryOpcode::WriteAttribute as u8, Attribute::ActiveIccLevel as u8),
                (QueryOpcode::SetFlag as u8, Flag::WriteBoosterEn as u8),
                (QueryOpcode::SetFlag as u8, Flag::WbBufferFlushDuringHibernate as u8),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_restore_config_restores_power_on_wp_when_cleared() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // 1. Cleared after power-down (`ReadFlag = 0`): restores `fPowerOnWPEn` first.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 5, |_| {});
            let hardware = fake_uic_device(
                &mmio_vmo,
                hcs,
                POWER_MODE_CHANGE_UIC_COMMANDS_G4,
                link_capabilities(4, 4),
            );
            let device_manager = DeviceManager::new(HostQuirks::default());
            device_manager.flags.set(fufs::FlagType::PowerOnWpEn, true);
            device_manager.flags.clear_volatile_for_power_down();
            assert!(device_manager.flags.power_on_wp_enabled());
            let power =
                crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
            let mut guard = power.lock().await;
            assert_eq!(guard.restore_config().await, Ok(()));
            hardware.join().unwrap();
            let requests = queries.join().unwrap();
            assert_eq!(
                requests.iter().map(|q| (q.opcode, q.idn)).collect::<Vec<_>>(),
                vec![
                    (QueryOpcode::ReadFlag as u8, Flag::PowerOnWpEn as u8),
                    (QueryOpcode::SetFlag as u8, Flag::PowerOnWpEn as u8),
                    (QueryOpcode::ReadAttribute as u8, Attribute::RefClkFreq as u8),
                    (QueryOpcode::WriteAttribute as u8, Attribute::RefClkFreq as u8),
                    (QueryOpcode::WriteAttribute as u8, Attribute::ActiveIccLevel as u8),
                ]
            );
        }

        // 2. Still set (`ReadFlag = 1`): must not issue `SetFlag`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 4, |resp| {
                if resp.opcode == QueryOpcode::ReadFlag as u8 && resp.idn == Flag::PowerOnWpEn as u8
                {
                    resp.value = U32::new(1);
                }
            });
            let hardware = fake_uic_device(
                &mmio_vmo,
                hcs,
                POWER_MODE_CHANGE_UIC_COMMANDS_G4,
                link_capabilities(4, 4),
            );
            let device_manager = DeviceManager::new(HostQuirks::default());
            device_manager.flags.set(fufs::FlagType::PowerOnWpEn, true);
            let power =
                crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
            let mut guard = power.lock().await;
            assert_eq!(guard.restore_config().await, Ok(()));
            hardware.join().unwrap();
            let requests = queries.join().unwrap();
            assert_eq!(
                requests.iter().map(|q| (q.opcode, q.idn)).collect::<Vec<_>>(),
                vec![
                    (QueryOpcode::ReadFlag as u8, Flag::PowerOnWpEn as u8),
                    (QueryOpcode::ReadAttribute as u8, Attribute::RefClkFreq as u8),
                    (QueryOpcode::WriteAttribute as u8, Attribute::RefClkFreq as u8),
                    (QueryOpcode::WriteAttribute as u8, Attribute::ActiveIccLevel as u8),
                ]
            );
        }

        // 3. Refused `SetFlag` fails `restore_config`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 2, |resp| {
                if resp.opcode == QueryOpcode::SetFlag as u8 && resp.idn == Flag::PowerOnWpEn as u8
                {
                    resp.header.response = 0xFF;
                }
            });
            let device_manager = DeviceManager::new(HostQuirks::default());
            device_manager.flags.set(fufs::FlagType::PowerOnWpEn, true);
            let power =
                crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
            let mut guard = power.lock().await;
            assert!(guard.restore_config().await.is_err());
            queries.join().unwrap();
        }
    }

    #[fuchsia::test]
    async fn test_restore_config_fails_when_power_mode_fails() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerOk);
        // Only `bRefClkFreq` read and write run before the failed `PA_PWRMode` change aborts
        // `restore_config` (no `bActiveICCLevel` or `WriteBoosterEn`).
        let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 2, |_| {});
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            link_capabilities(4, 4),
        );
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.flags.set(fufs::FlagType::WriteBoosterEn, true);
        device_manager.write_booster_buffer_lun = 1;
        let power =
            crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
        let mut guard = power.lock().await;
        assert_eq!(
            guard.restore_config().await,
            Err(UfsError::PowerModeError { opcode: UicCommandOpcode::DmeSet as u8, status: 0 })
        );
        hardware.join().unwrap();
        let requests = queries.join().unwrap();
        assert_eq!(
            requests.iter().map(|q| (q.opcode, q.idn)).collect::<Vec<_>>(),
            vec![
                (QueryOpcode::ReadAttribute as u8, Attribute::RefClkFreq as u8),
                (QueryOpcode::WriteAttribute as u8, Attribute::RefClkFreq as u8),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_does_not_retry_on_timeout_or_error() {
        for (reject_first_pwrmode, expected_err) in [
            (false, UfsError::Timeout),
            (true, UfsError::UicError { opcode: UicCommandOpcode::DmeSet as u8, code: 2 }),
        ] {
            let (mmio_vmo, processor) = create_test_processor();
            let hcs = if reject_first_pwrmode {
                hcs_power_mode_status(PowerModeStatus::PowerLocal)
            } else {
                hcs_power_mode_status(PowerModeStatus::PowerOk)
            };
            let done = Arc::new(AtomicBool::new(false));
            let hw_done = Arc::clone(&done);
            let mut regs = uic_hardware(&mmio_vmo, hcs);
            let hardware = thread::spawn(move || {
                let answer = link_capabilities(4, 4);
                let mut pwrmode_sets = 0usize;
                let mut connected_lane_reads = 0usize;
                loop {
                    let opcode = uic_opcode(&regs);
                    if opcode == 0 {
                        if hw_done.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(Duration::from_micros(50));
                        continue;
                    }
                    let attribute = UicCommandArgument1Reg::read(&regs).mib_attribute() as u16;
                    if opcode == UicCommandOpcode::DmeGet as u32
                        && matches!(attribute, PA_CONNECTEDTXDATALANES | PA_CONNECTEDRXDATALANES)
                    {
                        connected_lane_reads += 1;
                    }
                    if opcode == UicCommandOpcode::DmeSet as u32 && attribute == PA_PWRMODE {
                        pwrmode_sets += 1;
                        if reject_first_pwrmode {
                            // Reject only the first write; a second would succeed if retried.
                            let code = if pwrmode_sets == 1 { 2 } else { 0 };
                            complete_uic_command(&mut regs, code, 0, |is| {
                                if code == 0 {
                                    is.set_uic_power_mode_status(true);
                                }
                            });
                        } else {
                            // Omit `IS.UPMS` so `change_power_mode` times out instead of
                            // completing.
                            complete_uic_command(&mut regs, 0, answer(opcode, attribute), |_| {});
                        }
                    } else {
                        complete_uic_command(&mut regs, 0, answer(opcode, attribute), |_| {});
                    }
                }
                (pwrmode_sets, connected_lane_reads)
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_mode_change_timeout = zx::MonotonicDuration::from_millis(500);
            let res = mgr.init_uic_power_mode(&processor, None).await;
            done.store(true, Ordering::Release);
            assert_eq!(res, Err(expected_err));
            // 1 `PA_PWRMode` attempt and 2 upfront `PA_Connected*` reads (0 post-failure reads).
            assert_eq!(hardware.join().unwrap(), (1, 2));
        }
    }

    /// Serves UIC commands until `done` is set, recording every command seen.
    fn fake_uic_device_until_done(
        vmo: &zx::Vmo,
        hcs: u32,
        done: Arc<std::sync::atomic::AtomicBool>,
        answer: impl Fn(u32, u16) -> u32 + Send + 'static,
    ) -> thread::JoinHandle<Vec<UicRecord>> {
        let mut regs = uic_hardware(vmo, hcs);
        thread::spawn(move || {
            let mut records = Vec::new();
            loop {
                let opcode = uic_opcode(&regs);
                if opcode == 0 {
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(std::time::Duration::from_micros(50));
                    continue;
                }
                let attribute = UicCommandArgument1Reg::read(&regs).mib_attribute() as u16;
                let arg3 = UicCommandArgument3Reg::read(&regs).value();
                records.push(UicRecord { opcode, attribute, arg3 });
                let power_mode =
                    opcode == UicCommandOpcode::DmeSet as u32 && attribute == PA_PWRMODE;
                complete_uic_command(&mut regs, 0, answer(opcode, attribute), |is| {
                    if power_mode {
                        is.set_uic_power_mode_status(true);
                    }
                });
            }
            records
        })
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_uses_connected_lanes_not_available() {
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hardware = fake_uic_device_until_done(
            &mmio_vmo,
            hcs,
            Arc::clone(&done),
            |opcode, attr| match attr {
                PA_AVAILTXDATALANES | PA_AVAILRXDATALANES => 2,
                PA_CONNECTEDTXDATALANES => 2,
                PA_CONNECTEDRXDATALANES => 1,
                PA_MAXRXHSGEAR if opcode == UicCommandOpcode::DmePeerGet as u32 => 4,
                PA_MAXRXHSGEAR => 4,
                _ => 0,
            },
        );
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.init_inspect(&ufs_node);
        inspector.root().record(ufs_node);

        let res = device_manager.init_uic_power_mode(&processor, None).await;
        done.store(true, Ordering::Release);
        let records = hardware.join().unwrap();
        assert_eq!(res, Ok(()));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVETXDATALANES), Some(1));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVERXDATALANES), Some(1));
        assert_eq!(device_manager.asymmetric_lane_warning_count.load(Ordering::SeqCst), 1);
        assert_data_tree!(inspector, root: {
            ufs: contains {
                controller: contains {
                    unipro: contains {
                        PA_ActiveTxDataLanes: 1u64,
                        PA_ActiveRxDataLanes: 1u64,
                    },
                },
            }
        });
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_rejects_zero_connected_lanes_or_hs_gear() {
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A: zero connected TX or RX lanes fails before PA_Active* / PA_PWRMode.
        for (conn_tx, conn_rx) in [(2, 0), (0, 2)] {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hardware =
                fake_uic_device_until_done(&mmio_vmo, hcs, Arc::clone(&done), move |_, attr| {
                    match attr {
                        PA_AVAILTXDATALANES | PA_AVAILRXDATALANES => 2,
                        PA_CONNECTEDTXDATALANES => conn_tx,
                        PA_CONNECTEDRXDATALANES => conn_rx,
                        PA_MAXRXHSGEAR => 4,
                        _ => 0,
                    }
                });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            let res = mgr.init_uic_power_mode(&processor, None).await;
            done.store(true, Ordering::Release);
            let records = hardware.join().unwrap();
            assert_eq!(res, Err(UfsError::IoError));
            assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVETXDATALANES), None);
            assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_PWRMODE), None);
        }

        // Case B: zero peer or local HS gear fails with IoError before PA_Active* / PA_PWRMode.
        for (local_gear, peer_gear) in [(4, 0), (0, 4)] {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hardware =
                fake_uic_device_until_done(&mmio_vmo, hcs, Arc::clone(&done), move |op, attr| {
                    match attr {
                        PA_AVAILTXDATALANES
                        | PA_AVAILRXDATALANES
                        | PA_CONNECTEDTXDATALANES
                        | PA_CONNECTEDRXDATALANES => 2,
                        PA_MAXRXHSGEAR if op == UicCommandOpcode::DmePeerGet as u32 => peer_gear,
                        PA_MAXRXHSGEAR => local_gear,
                        _ => 0,
                    }
                });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            let res = mgr.init_uic_power_mode(&processor, None).await;
            done.store(true, Ordering::Release);
            let records = hardware.join().unwrap();
            assert_eq!(res, Err(UfsError::IoError));
            assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVETXDATALANES), None);
            assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_PWRMODE), None);
        }
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_does_not_reject_one_lane_peer_on_two_lane_host() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;

        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hardware = fake_uic_device_until_done(&mmio_vmo, hcs, Arc::clone(&done), |op, attr| {
            match (op, attr) {
                (GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => 2,
                (PEER_GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => 1,
                (GET, PA_CONNECTEDTXDATALANES | PA_CONNECTEDRXDATALANES) => 1,
                (_, PA_MAXRXHSGEAR) => 4,
                _ => 0,
            }
        });
        let mut mgr = DeviceManager::new(HostQuirks::default());
        let lanes = mgr.query_connected_lanes(&processor).await.unwrap();
        assert_eq!((lanes.tx, lanes.rx, lanes.degraded), (1, 1, false));
        let res = mgr.init_uic_power_mode_with_lanes(&processor, None, lanes).await;
        done.store(true, Ordering::Release);
        let records = hardware.join().unwrap();
        assert_eq!(res, Ok(()));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVETXDATALANES), Some(1));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVERXDATALANES), Some(1));
        assert!(records.iter().any(|r| r.opcode == PEER_GET && r.attribute == PA_AVAILRXDATALANES));
        assert!(records.iter().any(|r| r.opcode == PEER_GET && r.attribute == PA_AVAILTXDATALANES));
    }

    #[fuchsia::test]
    async fn test_query_connected_lanes_uses_opposite_direction_peer_avail() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Case A: host 2x2, peer avail RX=1 / TX=2, connected TX=1 / RX=2.
        // Host TX connects to peer RX (min(2, 1) == 1) and host RX connects to peer TX
        // (min(2, 2) == 2), so the link is not degraded and peer PA_AvailTxDataLanes is skipped.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hardware =
                fake_uic_device_until_done(&mmio_vmo, hcs, Arc::clone(&done), |op, attr| {
                    match (op, attr) {
                        (GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => 2,
                        (PEER_GET, PA_AVAILRXDATALANES) => 1,
                        (PEER_GET, PA_AVAILTXDATALANES) => 2,
                        (GET, PA_CONNECTEDTXDATALANES) => 1,
                        (GET, PA_CONNECTEDRXDATALANES) => 2,
                        (_, PA_MAXRXHSGEAR) => 4,
                        _ => 0,
                    }
                });
            let mgr = DeviceManager::new(HostQuirks::default());
            let lanes = mgr.query_connected_lanes(&processor).await.unwrap();
            done.store(true, Ordering::Release);
            let records = hardware.join().unwrap();
            assert_eq!((lanes.tx, lanes.rx, lanes.degraded), (1, 2, false));
            assert!(
                records.iter().any(|r| r.opcode == PEER_GET && r.attribute == PA_AVAILRXDATALANES)
            );
            assert!(
                records
                    .iter()
                    .all(|r| !(r.opcode == PEER_GET && r.attribute == PA_AVAILTXDATALANES))
            );
        }

        // Case B: host 2x2, peer avail RX=2 / TX=1, connected TX=1 / RX=2.
        // Host TX connects to peer RX (min(2, 2) == 2 > 1), so `query_connected_lanes` reports
        // `degraded == true`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hardware =
                fake_uic_device_until_done(&mmio_vmo, hcs, Arc::clone(&done), |op, attr| {
                    match (op, attr) {
                        (GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => 2,
                        (PEER_GET, PA_AVAILRXDATALANES) => 2,
                        (PEER_GET, PA_AVAILTXDATALANES) => 1,
                        (GET, PA_CONNECTEDTXDATALANES) => 1,
                        (GET, PA_CONNECTEDRXDATALANES) => 2,
                        (_, PA_MAXRXHSGEAR) => 4,
                        _ => 0,
                    }
                });
            let mgr = DeviceManager::new(HostQuirks::default());
            let lanes = mgr.query_connected_lanes(&processor).await.unwrap();
            done.store(true, Ordering::Release);
            let _records = hardware.join().unwrap();

            assert_eq!((lanes.tx, lanes.rx, lanes.degraded), (1, 2, true));
        }
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_propagates_avail_lanes_timeout() {
        use fidl::endpoints::create_proxy_and_stream;
        use futures::StreamExt;

        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        for (stall_op, stall_attr, conn_tx) in
            [(GET, PA_AVAILTXDATALANES, 2), (PEER_GET, PA_AVAILRXDATALANES, 1)]
        {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hw_done = Arc::clone(&done);
            let mut regs = uic_hardware(&mmio_vmo, hcs);
            let hardware = thread::spawn(move || {
                let mut records = Vec::new();
                loop {
                    let opcode = uic_opcode(&regs);
                    if opcode == 0 {
                        if hw_done.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(std::time::Duration::from_micros(50));
                        continue;
                    }
                    let attribute = UicCommandArgument1Reg::read(&regs).mib_attribute() as u16;
                    let arg3 = UicCommandArgument3Reg::read(&regs).value();
                    records.push(UicRecord { opcode, attribute, arg3 });
                    if opcode == stall_op && attribute == stall_attr {
                        // Leave `IS.UCCS` clear until the test finishes so the read times out.
                        while !hw_done.load(Ordering::Acquire) {
                            thread::sleep(std::time::Duration::from_micros(50));
                        }
                        break;
                    }
                    let value = match (opcode, attribute) {
                        (GET, PA_CONNECTEDTXDATALANES) => conn_tx,
                        (GET, PA_CONNECTEDRXDATALANES) => 2,
                        (GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => 2,
                        _ => 0,
                    };
                    complete_uic_command(&mut regs, 0, value, |_| {});
                }
                records
            });

            let (phy_proxy, mut phy_stream) = create_proxy_and_stream::<fufs_phy::UfsPhyMarker>();
            let pre_pm_calls = Arc::new(AtomicUsize::new(0));
            let pre_pm_calls_srv = Arc::clone(&pre_pm_calls);
            let phy_task = fasync::Task::local(async move {
                while let Some(Ok(req)) = phy_stream.next().await {
                    if let fufs_phy::UfsPhyRequest::PrePowerModeChange { responder } = req {
                        pre_pm_calls_srv.fetch_add(1, Ordering::SeqCst);
                        let _ = responder.send(Ok(()));
                    }
                }
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.power_mode_change_timeout = zx::MonotonicDuration::from_millis(500);
            let res = mgr.init_uic_power_mode(&processor, Some(&phy_proxy)).await;
            done.store(true, Ordering::Release);
            let records = hardware.join().unwrap();
            drop(phy_proxy);
            phy_task.await;

            assert_eq!(res, Err(UfsError::Timeout));
            assert_eq!(pre_pm_calls.load(Ordering::SeqCst), 0);
            if stall_op == GET {
                assert!(records.iter().all(|r| r.attribute != PA_AVAILRXDATALANES));
            }
            assert!(records.iter().all(|r| r.attribute != PA_MAXRXHSGEAR));
        }
    }

    #[fuchsia::test]
    async fn test_init_uic_power_mode_avail_lanes_zero_or_error_falls_back_cleanly() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;

        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);

        // Both peer `PA_AvailTxDataLanes` fallbacks:
        // 1. Peer read returns `Ok(0)`.
        // 2. Peer read returns a non-timeout `UfsError::UicError` (`result_code = 1`).
        // Neither may report `degraded == true`, and both must complete bring-up symmetrically.
        for (peer_code, peer_value) in [(0u32, 0u32), (1u32, 2u32)] {
            let (mmio_vmo, processor) = create_test_processor();
            let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let hw_done = Arc::clone(&done);
            let mut regs = uic_hardware(&mmio_vmo, hcs);
            let hardware = thread::spawn(move || {
                let mut records = Vec::new();
                loop {
                    let opcode = uic_opcode(&regs);
                    if opcode == 0 {
                        if hw_done.load(Ordering::Acquire) {
                            break;
                        }
                        thread::sleep(std::time::Duration::from_micros(50));
                        continue;
                    }
                    let attribute = UicCommandArgument1Reg::read(&regs).mib_attribute() as u16;
                    let arg3 = UicCommandArgument3Reg::read(&regs).value();
                    records.push(UicRecord { opcode, attribute, arg3 });
                    let power_mode =
                        opcode == UicCommandOpcode::DmeSet as u32 && attribute == PA_PWRMODE;
                    let (code, value) = match (opcode, attribute) {
                        (GET, PA_AVAILTXDATALANES | PA_AVAILRXDATALANES) => (0, 2),
                        (GET, PA_CONNECTEDTXDATALANES) => (0, 2),
                        (GET, PA_CONNECTEDRXDATALANES) => (0, 1),
                        (PEER_GET, PA_AVAILTXDATALANES) => (peer_code, peer_value),
                        (_, PA_MAXRXHSGEAR) => (0, 4),
                        _ => (0, 0),
                    };
                    complete_uic_command(&mut regs, code, value, |is| {
                        if power_mode {
                            is.set_uic_power_mode_status(true);
                        }
                    });
                }
                records
            });

            let mut mgr = DeviceManager::new(HostQuirks::default());
            let lanes = mgr.query_connected_lanes(&processor).await.unwrap();
            assert_eq!((lanes.tx, lanes.rx, lanes.degraded), (2, 1, false));
            let res = mgr.init_uic_power_mode_with_lanes(&processor, None, lanes).await;
            done.store(true, Ordering::Release);
            let records = hardware.join().unwrap();

            assert_eq!(res, Ok(()));
            assert!(
                records.iter().any(|r| r.opcode == PEER_GET && r.attribute == PA_AVAILTXDATALANES)
            );
            assert_eq!(
                uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVETXDATALANES),
                Some(1)
            );
            assert_eq!(
                uic_written(&records, UicCommandOpcode::DmeSet, PA_ACTIVERXDATALANES),
                Some(1)
            );
            assert_eq!(mgr.asymmetric_lane_warning_count.load(Ordering::SeqCst), 1);
        }
    }

    #[fuchsia::test]
    async fn test_init_unipro_attributes() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;
        const PEER_SET: u32 = UicCommandOpcode::DmePeerSet as u32;

        let answer = |_, attribute| if attribute == PA_TACTIVATE { 5 } else { 0 };
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(&mmio_vmo, 0, UNIPRO_ATTRIBUTE_UIC_COMMANDS, answer);
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        let commands: Vec<_> =
            hardware.join().unwrap().iter().map(|r| (r.opcode, r.attribute)).collect();
        assert_eq!(
            commands,
            [
                (GET, PA_REMOTEVERINFO),
                (GET, PA_LOCALVERINFO),
                (GET, PA_TACTIVATE),
                (PEER_GET, PA_TACTIVATE),
                (GET, PA_GRANULARITY),
                (PEER_GET, PA_GRANULARITY),
            ]
        );

        // Intel: the device's PA_TActivate is set to the host's plus 2 (one extra DME_PEER_SET)
        // before it is read back.
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(&mmio_vmo, 0, UNIPRO_ATTRIBUTE_UIC_COMMANDS + 1, answer);
        let mut device_manager =
            DeviceManager::new(HostQuirks { intel: true, ..Default::default() });
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(records[3], UicRecord { opcode: PEER_SET, attribute: PA_TACTIVATE, arg3: 7 });
        assert_eq!((records[4].opcode, records[4].attribute), (PEER_GET, PA_TACTIVATE));
    }

    #[fuchsia::test]
    async fn test_init_unipro_attributes_host_and_device_timing_quirks() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const SET: u32 = UicCommandOpcode::DmeSet as u32;
        const PEER_SET: u32 = UicCommandOpcode::DmePeerSet as u32;

        // 1. Host PA_TActivate increment (detected from HCMID == 0x0926) + per-device Hibern8
        //    timing quirks (0x01CE) ordering:
        //    Initial host PA_TActivate = 1 (gran 6 = 100 us -> 100 us) and peer PA_TActivate = 2
        //    (gran 6 = 100 us -> 200 us). Incrementing host PA_TActivate first brings host to 2
        //    (200 us), so peer PA_TActivate tuning sees 200 us >= 200 us and raises peer
        //    PA_TActivate to 3 (300 us), then increments local PA_Hibern8Time from 1 to 2.
        let (mmio_vmo, processor) = create_test_processor();
        fake_utp(&mmio_vmo, &processor).regs.store32(
            crate::registers::HostControllerIdentificationReg::OFFSET,
            u32::from(GOOGLE_UFSHCI_MANUFACTURER_ID),
        );
        // 6 base reads + 1 DME_SET(PA_TACTIVATE) + 1 DME_PEER_SET(PA_TACTIVATE) +
        // 1 DME_GET(PA_HIBERN8TIME) + 1 DME_SET(PA_HIBERN8TIME) = 10 UIC commands.
        let hardware = fake_uic_device(&mmio_vmo, 0, UNIPRO_ATTRIBUTE_UIC_COMMANDS + 4, |op, a| {
            match (op, a) {
                (GET, PA_TACTIVATE) => 1,
                (_, PA_TACTIVATE) => 2,
                (_, PA_GRANULARITY) => 6, // 100 us
                (GET, PA_HIBERN8TIME) => 1,
                _ => 0,
            }
        });
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let hcmid = u16::try_from(
            processor
                .controller()
                .with_mmio(|mmio| HostControllerIdentificationReg::read(mmio).manufacturer_id()),
        )
        .unwrap();
        let quirks = HostQuirks::for_pdev().with_host_manufacturer_id(hcmid);
        let mut device_manager = DeviceManager::new(quirks);
        device_manager.init_inspect(&ufs_node);
        device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(records[3], UicRecord { opcode: SET, attribute: PA_TACTIVATE, arg3: 2 });
        assert_eq!(records[7], UicRecord { opcode: PEER_SET, attribute: PA_TACTIVATE, arg3: 3 });
        assert_eq!(records[8].opcode, GET);
        assert_eq!(records[8].attribute, PA_HIBERN8TIME);
        assert_eq!(records[9], UicRecord { opcode: SET, attribute: PA_HIBERN8TIME, arg3: 2 });
        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    unipro: contains {
                        host_t_activate: 2u64,
                        device_t_activate: 3u64,
                        host_granularity: 6u64,
                        device_granularity: 6u64,
                        host_hibern8_time: 2u64,
                    },
                },
            },
        });

        // 2. Mixed granularities: host gran 5 (32 us) * 4 = 128 us, peer gran 6 (100 us) *
        //    1 = 100 us -> new peer PA_TActivate = (128 / 100) + 1 = 2 (200 us).
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(&mmio_vmo, 0, UNIPRO_ATTRIBUTE_UIC_COMMANDS + 3, |op, a| {
            match (op, a) {
                (GET, PA_TACTIVATE) => 4,
                (_, PA_TACTIVATE) => 1,
                (GET, PA_GRANULARITY) => 5, // 32 us
                (_, PA_GRANULARITY) => 6,   // 100 us
                (GET, PA_HIBERN8TIME) => 3,
                _ => 0,
            }
        });
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        let records = hardware.join().unwrap();
        assert_eq!(records[6], UicRecord { opcode: PEER_SET, attribute: PA_TACTIVATE, arg3: 2 });
        assert_eq!(records[8], UicRecord { opcode: SET, attribute: PA_HIBERN8TIME, arg3: 4 });

        // 3. When peer PA_TActivate already strictly exceeds host PA_TActivate: skips
        //    DME_PEER_SET(PA_TACTIVATE) and only increments PA_Hibern8Time.
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = fake_uic_device(&mmio_vmo, 0, UNIPRO_ATTRIBUTE_UIC_COMMANDS + 2, |op, a| {
            match (op, a) {
                (GET, PA_TACTIVATE) => 1,
                (_, PA_TACTIVATE) => 4,
                (_, PA_GRANULARITY) => 6,
                (GET, PA_HIBERN8TIME) => 2,
                _ => 0,
            }
        });
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        let records = hardware.join().unwrap();
        assert!(records.iter().all(|r| r.opcode != PEER_SET));
        assert_eq!(records[7], UicRecord { opcode: SET, attribute: PA_HIBERN8TIME, arg3: 3 });

        // 4. Invalid PA_Granularity (0 or 7) skips peer PA_TActivate tuning while still bumping
        //    local PA_Hibern8Time.
        for (host_gran, peer_gran) in [(0, 6), (6, 7)] {
            let (mmio_vmo, processor) = create_test_processor();
            let hardware = fake_uic_device(
                &mmio_vmo,
                0,
                UNIPRO_ATTRIBUTE_UIC_COMMANDS + 2,
                move |op, a| match (op, a) {
                    (GET, PA_TACTIVATE) => 3,
                    (_, PA_TACTIVATE) => 1,
                    (GET, PA_GRANULARITY) => host_gran,
                    (_, PA_GRANULARITY) => peer_gran,
                    (GET, PA_HIBERN8TIME) => 1,
                    _ => 0,
                },
            );
            let mut device_manager = DeviceManager::new(HostQuirks::default());
            device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
            assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
            let records = hardware.join().unwrap();
            assert!(records.iter().all(|r| r.opcode != PEER_SET));
            assert_eq!(records[7], UicRecord { opcode: SET, attribute: PA_HIBERN8TIME, arg3: 2 });
        }

        // 5. Failed timing-quirk writes warn and continue without aborting setup or updating the
        //    failed attribute in Inspect.
        let (mmio_vmo, processor) = create_test_processor();
        let mut regs = uic_hardware(&mmio_vmo, 0);
        let hardware = thread::spawn(move || {
            for step in 0..10 {
                assert!(wait_until(|| uic_opcode(&regs) != 0));
                let result_code = if matches!(step, 3 | 7 | 9) { 1 } else { 0 };
                let value = match step {
                    5 | 6 => 6, // 100 us granularity so host (100 us) >= peer (100 us)
                    _ => 1,
                };
                complete_uic_command(&mut regs, result_code, value, |_| {});
            }
        });
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut device_manager = DeviceManager::new(
            HostQuirks::for_pdev().with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID),
        );
        device_manager.init_inspect(&ufs_node);
        device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
        assert_eq!(device_manager.init_unipro_attributes(&processor).await, Ok(()));
        hardware.join().unwrap();
        inspector.root().record(ufs_node);
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    unipro: contains {
                        host_t_activate: 1u64,
                        device_t_activate: 1u64,
                        host_granularity: 6u64,
                        device_granularity: 6u64,
                        host_hibern8_time: 0u64,
                    },
                },
            },
        });
    }

    #[fuchsia::test]
    async fn test_restore_config_reapplies_unipro_quirks_on_resume() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;

        // 1. Host + device quirks together (boot-only PA_RemoteVerInfo / PA_LocalVerInfo skipped).
        let (mmio_vmo, processor) = create_test_processor();
        let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
        // bRefClkFreq read + write, bActiveICCLevel write.
        let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 3, |_| {});
        // 8 timing quirk commands (4 base gets + host PA_TActivate + peer PA_TActivate +
        // PA_Hibern8Time get/set) + 24 HS-G4 power mode commands.
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            UNIPRO_TIMING_QUIRK_UIC_COMMANDS + 4 + POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            |op, attr| match (op, attr) {
                (
                    _,
                    PA_AVAILTXDATALANES
                    | PA_AVAILRXDATALANES
                    | PA_CONNECTEDTXDATALANES
                    | PA_CONNECTEDRXDATALANES,
                ) => 2,
                (_, PA_MAXRXHSGEAR) => 4,
                (GET, PA_TACTIVATE) => 1,
                (_, PA_TACTIVATE) => 2,
                (_, PA_GRANULARITY) => 6,
                (GET, PA_HIBERN8TIME) => 1,
                _ => 0,
            },
        );
        let quirks =
            HostQuirks::for_pdev().with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID);
        let mut device_manager = DeviceManager::new(quirks);
        device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
        let power =
            crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
        let mut guard = power.lock().await;
        assert_eq!(guard.restore_config().await, Ok(()));
        let records = hardware.join().unwrap();
        queries.join().unwrap();
        assert!(
            records
                .iter()
                .all(|r| r.attribute != PA_REMOTEVERINFO && r.attribute != PA_LOCALVERINFO)
        );
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TACTIVATE), Some(2));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmePeerSet, PA_TACTIVATE), Some(3));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_HIBERN8TIME), Some(2));

        // 2. Host-only quirk (non-Samsung device): needs_unipro_timing_quirks() is still true and
        //    restore_config re-applies local PA_TActivate (+1) without reading peer PA_TActivate,
        //    granularities, or boot-only version attributes.
        let (mmio_vmo, processor) = create_test_processor();
        let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 3, |_| {});
        let hardware = fake_uic_device(
            &mmio_vmo,
            hcs,
            2 + POWER_MODE_CHANGE_UIC_COMMANDS_G4,
            |op, attr| match (op, attr) {
                (
                    _,
                    PA_AVAILTXDATALANES
                    | PA_AVAILRXDATALANES
                    | PA_CONNECTEDTXDATALANES
                    | PA_CONNECTEDRXDATALANES,
                ) => 2,
                (_, PA_MAXRXHSGEAR) => 4,
                (GET, PA_TACTIVATE) => 2,
                (_, PA_TACTIVATE) => 3,
                _ => 0,
            },
        );
        let host_only_manager = DeviceManager::new(quirks);
        let power =
            crate::power::PowerControl::new(host_only_manager, Arc::clone(&processor), None, ());
        let mut guard = power.lock().await;
        assert!(guard.needs_unipro_timing_quirks());
        assert_eq!(guard.restore_config().await, Ok(()));
        let records = hardware.join().unwrap();
        queries.join().unwrap();
        assert!(records.iter().all(|r| {
            r.attribute != PA_REMOTEVERINFO
                && r.attribute != PA_LOCALVERINFO
                && r.attribute != PA_GRANULARITY
        }));
        assert!(records.iter().all(|r| {
            !(r.opcode == UicCommandOpcode::DmePeerGet as u32 && r.attribute == PA_TACTIVATE)
        }));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TACTIVATE), Some(3));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmePeerSet, PA_TACTIVATE), None);
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_HIBERN8TIME), None);
    }

    #[fuchsia::test]
    async fn test_restore_config_warns_and_continues_when_timing_reads_fail() {
        const GET: u32 = UicCommandOpcode::DmeGet as u32;
        const SET: u32 = UicCommandOpcode::DmeSet as u32;
        const PEER_GET: u32 = UicCommandOpcode::DmePeerGet as u32;
        const PEER_SET: u32 = UicCommandOpcode::DmePeerSet as u32;

        async fn run_restore(
            uic_count: usize,
            respond: impl Fn(u32, u16) -> (u32, u32) + Send + 'static,
        ) -> Vec<UicRecord> {
            let (mmio_vmo, processor) = create_test_processor();
            let hcs = hcs_power_mode_status(PowerModeStatus::PowerLocal);
            let mut regs = uic_hardware(&mmio_vmo, hcs);
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 3, |_| {});
            let hardware = thread::spawn(move || {
                let mut records = Vec::new();
                for _ in 0..uic_count {
                    assert!(wait_until(|| uic_opcode(&regs) != 0), "UIC command not issued");
                    let opcode = uic_opcode(&regs);
                    let attr = UicCommandArgument1Reg::read(&regs).mib_attribute() as u16;
                    let arg3 = UicCommandArgument3Reg::read(&regs).0;
                    records.push(UicRecord { opcode, attribute: attr, arg3 });
                    let (result_code, value) = match (opcode, attr) {
                        (
                            _,
                            PA_AVAILTXDATALANES
                            | PA_AVAILRXDATALANES
                            | PA_CONNECTEDTXDATALANES
                            | PA_CONNECTEDRXDATALANES,
                        ) => (0, 2),
                        (_, PA_MAXRXHSGEAR) => (0, 4),
                        _ => respond(opcode, attr),
                    };
                    complete_uic_command(&mut regs, result_code, value, |is| {
                        if opcode == SET && attr == PA_PWRMODE {
                            is.set_uic_power_mode_status(true);
                        }
                    });
                }
                records
            });
            let quirks =
                HostQuirks::for_pdev().with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID);
            let mut device_manager = DeviceManager::new(quirks);
            device_manager.device_descriptor.manufacturer_id = U16::new(SAMSUNG_MANUFACTURER_ID);
            let power =
                crate::power::PowerControl::new(device_manager, Arc::clone(&processor), None, ());
            let mut guard = power.lock().await;
            assert_eq!(guard.restore_config().await, Ok(()));
            queries.join().unwrap();
            hardware.join().unwrap()
        }

        // 1. Failed host PA_TActivate read skips TActivate quirks without aborting restore_config
        //    and still applies PA_Hibern8Time and HS power-mode setup.
        let records = run_restore(3 + POWER_MODE_CHANGE_UIC_COMMANDS_G4, |opcode, attr| {
            match (opcode, attr) {
                (GET, PA_TACTIVATE) => (1, 0),
                (GET, PA_HIBERN8TIME) => (0, 2),
                _ => (0, 0),
            }
        })
        .await;
        assert!(records.iter().all(|r| r.opcode != SET || r.attribute != PA_TACTIVATE));
        assert!(records.iter().all(|r| r.opcode != PEER_SET));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_HIBERN8TIME), Some(3));

        // 2. Failed PA_Granularity read skips peer PA_TActivate raise while still applying host
        //    PA_TActivate, PA_Hibern8Time, and HS power-mode setup.
        let records = run_restore(7 + POWER_MODE_CHANGE_UIC_COMMANDS_G4, |opcode, attr| {
            match (opcode, attr) {
                (GET, PA_TACTIVATE) => (0, 1),
                (PEER_GET, PA_TACTIVATE) => (0, 1),
                (GET, PA_GRANULARITY) => (1, 0),
                (PEER_GET, PA_GRANULARITY) => (0, 6),
                (GET, PA_HIBERN8TIME) => (0, 2),
                _ => (0, 0),
            }
        })
        .await;
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_TACTIVATE), Some(2));
        assert_eq!(uic_written(&records, UicCommandOpcode::DmePeerSet, PA_TACTIVATE), None);
        assert_eq!(uic_written(&records, UicCommandOpcode::DmeSet, PA_HIBERN8TIME), Some(3));
    }

    #[fuchsia::test]
    async fn test_device_manager_query_integration() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);

        let hardware = thread::spawn(move || {
            // SetFlag, ReadFlag, ReadDescriptor(Device), ReadDescriptor(Geometry).
            for _ in 0..4 {
                assert!(utp.wait_for_doorbell(ADMIN_SLOT), "admin query not issued");
                let request: QueryUpiu = utp.request(ADMIN_SLOT);
                let mut response = request;
                response.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
                let descriptor: Vec<u8> = match (request.opcode, request.idn) {
                    (op, idn)
                        if op == QueryOpcode::ReadFlag as u8 && idn == Flag::DeviceInit as u8 =>
                    {
                        response.value = U32::new(0);
                        Vec::new()
                    }
                    (op, idn)
                        if op == QueryOpcode::ReadDescriptor as u8
                            && idn == DescriptorType::Device as u8 =>
                    {
                        DeviceDescriptor {
                            length: mem::size_of::<DeviceDescriptor>() as u8,
                            descriptor_idn: DescriptorType::Device as u8,
                            number_lu: 8,
                            spec_version: U16::new(0x0310),
                            ..Default::default()
                        }
                        .as_bytes()
                        .to_vec()
                    }
                    (op, idn)
                        if op == QueryOpcode::ReadDescriptor as u8
                            && idn == DescriptorType::Geometry as u8 =>
                    {
                        GeometryDescriptor {
                            length: mem::size_of::<GeometryDescriptor>() as u8,
                            descriptor_idn: DescriptorType::Geometry as u8,
                            max_number_lu: 1,
                            total_raw_device_capacity: U64::new(2_000_000),
                            ..Default::default()
                        }
                        .as_bytes()
                        .to_vec()
                    }
                    _ => Vec::new(),
                };
                if !descriptor.is_empty() {
                    response.command_data[..descriptor.len()].copy_from_slice(&descriptor);
                    response.length = U16::new(descriptor.len() as u16);
                }
                utp.complete(ADMIN_SLOT, response.as_bytes(), OCS_SUCCESS);
            }
        });

        let mut device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.lun_scan_count(), 0);
        device_manager.device_init(&processor).await.expect("Failed to initialize device");
        device_manager
            .read_descriptors(&processor)
            .await
            .expect("Failed to read device descriptors");
        hardware.join().unwrap();

        assert_eq!(device_manager.logical_unit_count(), 8);
        assert_eq!(device_manager.device_descriptor().spec_version.get(), 0x0310);
        assert_eq!(device_manager.geometry_descriptor().max_number_lu, 1);
        assert_eq!(device_manager.geometry_descriptor().total_raw_device_capacity.get(), 2_000_000);
        // bMaxNumberLU 1: scan 32 LUNs regardless of bNumberLU.
        assert_eq!(device_manager.lun_scan_count(), 32);
    }

    #[fuchsia::test]
    async fn test_device_manager_checks_query_response() {
        let (mmio_vmo, processor) = create_test_processor();
        // Invalid IDN.
        let hardware =
            answer_queries(fake_utp(&mmio_vmo, &processor), 3, |r| r.header.response = 0xFD);
        let device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(
            device_manager.read_flag(&processor, Flag::DeviceInit).await,
            Err(UfsError::IoError)
        );
        let attribute = device_manager.read_attribute(&processor, Attribute::BootLunEn, 0).await;
        assert_eq!(attribute, Err(UfsError::IoError));
        // A failed fDeviceInit read must not look like a completed initialization.
        assert_eq!(device_manager.device_init(&processor).await, Err(UfsError::IoError));
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_init_reference_clock() {
        for (quirks, expected) in [
            (HostQuirks::default(), RefClkFreq::Freq38_4MHz),
            (HostQuirks { intel: true, ..Default::default() }, RefClkFreq::Freq19_2MHz),
        ] {
            let target = expected as u32;
            let (mmio_vmo, processor) = create_test_processor();
            let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 2, move |resp| {
                if resp.opcode == QueryOpcode::ReadAttribute as u8 {
                    resp.value = U32::new(target ^ 1);
                }
            });
            let device_manager = DeviceManager::new(quirks);
            device_manager.init_reference_clock(&processor).await;
            let requests = hardware.join().unwrap();
            assert_eq!(requests[0].opcode, QueryOpcode::ReadAttribute as u8);
            assert_eq!(requests[0].idn, Attribute::RefClkFreq as u8);
            assert_eq!(requests[1].opcode, QueryOpcode::WriteAttribute as u8);
            assert_eq!(requests[1].idn, Attribute::RefClkFreq as u8);
            assert_eq!(requests[1].value(), target);

            // When `bRefClkFreq` already matches `target`, the persistent write is skipped.
            let (mmio_vmo, processor) = create_test_processor();
            let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 1, move |resp| {
                resp.value = U32::new(target);
            });
            device_manager.init_reference_clock(&processor).await;
            let requests = hardware.join().unwrap();
            assert_eq!(requests[0].opcode, QueryOpcode::ReadAttribute as u8);
            assert_eq!(requests[0].idn, Attribute::RefClkFreq as u8);
        }
    }

    #[fuchsia::test]
    async fn test_read_descriptors_rejects_invalid_max_number_lu() {
        let (mmio_vmo, processor) = create_test_processor();
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 2, |response| {
            let descriptor = if response.idn == DescriptorType::Device as u8 {
                DeviceDescriptor {
                    length: mem::size_of::<DeviceDescriptor>() as u8,
                    descriptor_idn: DescriptorType::Device as u8,
                    ..Default::default()
                }
                .as_bytes()
                .to_vec()
            } else {
                GeometryDescriptor {
                    length: mem::size_of::<GeometryDescriptor>() as u8,
                    descriptor_idn: DescriptorType::Geometry as u8,
                    max_number_lu: 2,
                    ..Default::default()
                }
                .as_bytes()
                .to_vec()
            };
            response.command_data[..descriptor.len()].copy_from_slice(&descriptor);
            response.length = U16::new(descriptor.len() as u16);
        });
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        let result = device_manager.read_descriptors(&processor).await;
        assert_eq!(result, Err(UfsError::InvalidParameter));
        assert_eq!(device_manager.lun_scan_count(), 0);
        hardware.join().unwrap();
    }

    async fn read_descriptors_with_extended_features(
        extended_features: u32,
        initial_inspect_value: bool,
    ) -> (DeviceManager, inspect::Inspector) {
        let (mmio_vmo, processor) = create_test_processor();
        let device_desc = DeviceDescriptor {
            length: mem::size_of::<DeviceDescriptor>() as u8,
            descriptor_idn: DescriptorType::Device as u8,
            extended_ufs_features_support: U32::new(extended_features),
            ..Default::default()
        };
        let device_bytes = device_desc.as_bytes().to_vec();
        assert_eq!(&device_bytes[0x4F..0x53], &extended_features.to_be_bytes());
        let geometry_bytes = GeometryDescriptor {
            length: mem::size_of::<GeometryDescriptor>() as u8,
            descriptor_idn: DescriptorType::Geometry as u8,
            max_number_lu: 0,
            ..Default::default()
        }
        .as_bytes()
        .to_vec();
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 2, move |response| {
            let descriptor = if response.idn == DescriptorType::Device as u8 {
                &device_bytes
            } else {
                &geometry_bytes
            };
            response.command_data[..descriptor.len()].copy_from_slice(descriptor);
            response.length = U16::new(descriptor.len() as u16);
        });

        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.init_inspect(&ufs_node);
        device_manager.inspect().barrier_supported.set(initial_inspect_value);
        inspector.root().record(ufs_node);

        device_manager.read_descriptors(&processor).await.expect("read_descriptors failed");
        hardware.join().unwrap();
        (device_manager, inspector)
    }

    #[fuchsia::test]
    async fn test_read_descriptors_records_barrier_supported_when_bit_set() {
        assert_eq!(EXTENDED_FEATURE_BARRIER, 1 << 14);
        let (device_manager, inspector) =
            read_descriptors_with_extended_features(EXTENDED_FEATURE_BARRIER, false).await;
        assert!(device_manager.is_barrier_supported());
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    barrier_supported: true,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn test_read_descriptors_records_barrier_supported_when_bit_clear() {
        let (device_manager, inspector) =
            read_descriptors_with_extended_features(!EXTENDED_FEATURE_BARRIER, true).await;
        assert!(!device_manager.is_barrier_supported());
        assert_data_tree!(inspector, root: contains {
            ufs: contains {
                controller: contains {
                    barrier_supported: false,
                },
            },
        });
    }

    #[fuchsia::test]
    async fn test_device_init_polls_until_cleared() {
        let (mmio_vmo, processor) = create_test_processor();
        let poll_count = Arc::new(AtomicUsize::new(0));
        let poll_count_clone = Arc::clone(&poll_count);
        // SetFlag(DeviceInit), then two ReadFlag(DeviceInit) == 1 before clearing to 0.
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 4, move |resp| {
            if resp.opcode == QueryOpcode::ReadFlag as u8 {
                let idx = poll_count_clone.fetch_add(1, Ordering::SeqCst);
                resp.value = U32::new(u32::from(idx < 2));
            }
        });
        let device_manager = DeviceManager::new(HostQuirks::default());
        assert_eq!(device_manager.device_init(&processor).await, Ok(()));
        assert_eq!(poll_count.load(Ordering::SeqCst), 3);
        hardware.join().unwrap();
    }

    #[fuchsia::test]
    async fn test_init_ufs_power_mode_and_configure_features() {
        let (mmio_vmo, processor) = create_test_processor();
        let inspector = inspect::Inspector::default();
        let ufs_node = inspector.root().create_child("ufs");
        let mut device_manager = DeviceManager::new(HostQuirks::default());
        device_manager.init_inspect(&ufs_node);

        // 1. Non-Active bCurrentPowerMode fails with IoError.
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 1, |resp| {
            resp.value = U32::new(UfsPowerMode::Sleep as u32);
        });
        assert_eq!(device_manager.init_ufs_power_mode(&processor).await, Err(UfsError::IoError));
        hardware.join().unwrap();

        // 2. Active bCurrentPowerMode writes bActiveICCLevel = 0x0F.
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 2, |resp| {
            if resp.opcode == QueryOpcode::ReadAttribute as u8 {
                resp.value = U32::new(UfsPowerMode::Active as u32);
            }
        });
        assert_eq!(device_manager.init_ufs_power_mode(&processor).await, Ok(()));
        let reqs = hardware.join().unwrap();
        assert_eq!(reqs[1].idn, Attribute::ActiveIccLevel as u8);
        assert_eq!(reqs[1].value(), HIGHEST_ACTIVE_ICC_LEVEL);

        // 3. configure_features with LU-dedicated WriteBooster: disabled LUN 0 is skipped, enabled
        //    LUN 1 is selected, lifetime is valid (1), WriteBoosterEn and
        //    WbBufferFlushDuringHibernate are set, and WbBufferFlushEn is NOT set at init.
        device_manager.device_descriptor.extended_ufs_features_support =
            U32::new(EXTENDED_FEATURE_WRITE_BOOSTER);
        device_manager.device_descriptor.write_booster_buffer_type =
            WriteBoosterBufferType::LuDedicated as u8;
        device_manager.geometry_descriptor.allocation_unit_size = 1;
        device_manager.geometry_descriptor.segment_size = U32::new(1);
        let units = [
            DiscoveredUnit {
                lun: 0,
                descriptor: UnitDescriptor {
                    lu_enable: 0,
                    lu_num_write_booster_buffer_alloc_units: U32::new(4),
                    ..Default::default()
                },
            },
            DiscoveredUnit {
                lun: 1,
                descriptor: UnitDescriptor {
                    lu_enable: LU_ENABLED,
                    lu_num_write_booster_buffer_alloc_units: U32::new(2),
                    ..Default::default()
                },
            },
        ];
        // SetFlag(BackgroundOpsEn), ReadAttribute(WbBufferLifeTimeEst) -> 1,
        // SetFlag(WriteBoosterEn), SetFlag(WbBufferFlushDuringHibernate).
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 4, |resp| {
            if resp.opcode == QueryOpcode::ReadAttribute as u8 {
                resp.value = U32::new(1);
            }
        });
        device_manager.configure_features(&processor, &units).await;
        let reqs = hardware.join().unwrap();
        assert_eq!(reqs[1].opcode, QueryOpcode::ReadAttribute as u8);
        assert_eq!(reqs[1].idn, Attribute::WbBufferLifeTimeEst as u8);
        assert_eq!(reqs[1].index, 1);
        assert_eq!(reqs[2].idn, Flag::WriteBoosterEn as u8);
        assert_eq!(reqs[3].idn, Flag::WbBufferFlushDuringHibernate as u8);
        assert!(!reqs.iter().any(|r| {
            r.opcode == QueryOpcode::SetFlag as u8 && r.idn == Flag::WbBufferFlushEn as u8
        }));
        assert!(device_manager.flags().background_ops_enabled());
        assert!(device_manager.flags().wb_enabled());
        assert!(!device_manager.flags().wb_flush_enabled());

        // 4. Exceeded WriteBooster lifetime disables WriteBooster without setting WriteBoosterEn.
        let hardware = answer_queries(fake_utp(&mmio_vmo, &processor), 5, |resp| {
            if resp.opcode == QueryOpcode::ReadAttribute as u8 {
                resp.value = U32::new(WRITE_BOOSTER_LIFETIME_EXCEEDED);
            }
        });
        device_manager.configure_features(&processor, &units).await;
        let reqs = hardware.join().unwrap();
        assert_eq!(reqs[1].idn, Attribute::WbBufferLifeTimeEst as u8);
        assert_eq!(reqs[2].opcode, QueryOpcode::ClearFlag as u8);
        assert!(!device_manager.flags().wb_enabled());
    }

    #[fuchsia::test]
    async fn test_update_write_booster_flush_and_bkops() {
        let (mmio_vmo, processor) = create_test_processor();
        let mut mgr = DeviceManager::new(HostQuirks::default());

        // When WriteBooster is disabled, update_write_booster_flush returns false without issuing
        // any query.
        assert_eq!(mgr.update_write_booster_flush(&processor).await, Ok(false));

        mgr.flags.set(fufs::FlagType::WriteBoosterEn, true);
        mgr.write_booster_buffer_lun = 2;

        // 1. AvailableWbBufferSize = 4 (>= 4, >= 40%) -> 1-UPIU fast path returns Ok(false).
        // 2. AvailableWbBufferSize = 3 (< 4), CurrentWbBufferSize = 100 (> 0), LifeTimeEst = 1
        //    -> needs flush, sets fWBBufferFlushEn.
        // 3. AvailableWbBufferSize = 2 (< 4), CurrentWbBufferSize = 0
        //    -> CurrentWbBufferSize == 0 so no flush needed (skips LifeTimeEst), clears
        //    fWBBufferFlushEn.
        // 4. BackgroundOpStatus = 1 (not urgent, no flag write).
        // 5. BackgroundOpStatus = 2 (urgent, sets fBackgroundOpsEn).
        // 6. AvailableWbBufferSize = 1 (< 4), CurrentWbBufferSize = 50 (> 0),
        //    WbBufferLifeTimeEst = 0x0B -> disables WriteBooster by clearing 3 flags and returns
        //    false.
        let values = Arc::new(AtomicUsize::new(0));
        let values_clone = Arc::clone(&values);
        let seq = [
            4u32, // call 1: Avail=4 (1-UPIU fast path)
            3, 100, 1, 0, // call 2: Avail=3, Current=100, LifeTime=1, SetFlag
            2, 0, 0, // call 3: Avail=2, Current=0, ClearFlag
            1, // call 4: BackgroundOpStatus=1
            2, 0, // call 5: BackgroundOpStatus=2, SetFlag(BackgroundOpsEn)
            1, 50, 0x0B, 0, 0, 0, // call 6: Avail=1, Current=50, LifeTime=0x0B, ClearFlag x 3
        ];
        let queries = answer_queries(fake_utp(&mmio_vmo, &processor), seq.len(), move |resp| {
            let i = values_clone.fetch_add(1, Ordering::AcqRel);
            resp.value = U32::new(seq[i]);
        });

        assert_eq!(mgr.update_write_booster_flush(&processor).await, Ok(false));
        assert!(!mgr.flags.wb_flush_enabled());
        assert_eq!(mgr.update_write_booster_flush(&processor).await, Ok(true));
        assert!(mgr.flags.wb_flush_enabled());
        assert_eq!(mgr.update_write_booster_flush(&processor).await, Ok(false));
        assert!(!mgr.flags.wb_flush_enabled());
        assert_eq!(mgr.check_urgent_background_ops(&processor).await, Ok(false));
        assert!(!mgr.flags.background_ops_enabled());
        assert_eq!(mgr.check_urgent_background_ops(&processor).await, Ok(true));
        assert!(mgr.flags.background_ops_enabled());
        assert_eq!(mgr.update_write_booster_flush(&processor).await, Ok(false));
        assert!(!mgr.flags.wb_enabled());

        let recorded = queries.join().unwrap();
        assert_eq!(recorded[0].idn, Attribute::AvailableWbBufferSize as u8);
        assert_eq!(recorded[0].index, 2);
        assert_eq!(recorded[1].idn, Attribute::AvailableWbBufferSize as u8);
        assert_eq!(recorded[2].idn, Attribute::CurrentWbBufferSize as u8);
        assert_eq!(recorded[3].idn, Attribute::WbBufferLifeTimeEst as u8);
        assert_eq!(recorded[4].opcode, QueryOpcode::SetFlag as u8);
        assert_eq!(recorded[4].idn, Flag::WbBufferFlushEn as u8);
        assert_eq!(recorded[4].index, 2);
        assert_eq!(recorded[7].opcode, QueryOpcode::ClearFlag as u8);
        assert_eq!(recorded[7].idn, Flag::WbBufferFlushEn as u8);
        assert_eq!(recorded[7].index, 2);
        assert_eq!(recorded[8].idn, Attribute::BackgroundOpStatus as u8);
        assert_eq!(recorded[10].opcode, QueryOpcode::SetFlag as u8);
        assert_eq!(recorded[10].idn, Flag::BackgroundOpsEn as u8);
        assert_eq!(recorded[14].opcode, QueryOpcode::ClearFlag as u8);
        assert_eq!(recorded[14].index, 2);
    }

    #[fuchsia::test]
    async fn test_discover_unit_descriptors_handles_reject_malformed_and_timeout() {
        use crate::testing::expire_deadline;
        use futures::poll;

        // 1. LUN 0 returns a valid Unit Descriptor and LUNs 1..8 return non-zero Query Response
        //    (`0xFC` Invalid INDEX): absent LUNs are skipped and LUN 0 is returned.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 8, |resp| {
                assert_eq!(resp.idn, DescriptorType::Unit as u8);
                if resp.index == 0 {
                    let unit = UnitDescriptor {
                        length: mem::size_of::<UnitDescriptor>() as u8,
                        descriptor_idn: DescriptorType::Unit as u8,
                        lu_enable: LU_ENABLED,
                        logical_block_size: 12,
                        logical_block_count: U64::new(256),
                        ..Default::default()
                    };
                    let bytes = unit.as_bytes();
                    resp.command_data[..bytes.len()].copy_from_slice(bytes);
                    resp.length = U16::new(bytes.len() as u16);
                } else {
                    resp.header.response = 0xFC;
                }
            });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.lun_scan_count = 8;
            let units = mgr.discover_unit_descriptors(&processor).await.unwrap();
            assert_eq!(units.len(), 1);
            assert_eq!(units[0].lun, 0);
            assert_eq!(units[0].descriptor.logical_block_count.get(), 256);
            assert_eq!(queries.join().unwrap().len(), 8);
        }

        // 2. A successful Query Response (`response == 0`) with malformed descriptor bytes fails
        //    with recoverable `UfsError::IoError`.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_queries(fake_utp(&mmio_vmo, &processor), 1, |resp| {
                resp.header.response = 0;
                resp.length = U16::new(1);
            });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.lun_scan_count = 1;
            assert_eq!(mgr.discover_unit_descriptors(&processor).await, Err(UfsError::IoError));
            assert_eq!(queries.join().unwrap().len(), 1);
        }

        // 3. A transport timeout on `ADMIN_SLOT` fails discovery with `UfsError::Timeout`.
        {
            let (_mmio_vmo, processor) = create_test_processor();
            processor.set_timeout(zx::MonotonicDuration::from_millis(5));
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.lun_scan_count = 1;
            let mut discover_fut = Box::pin(mgr.discover_unit_descriptors(&processor));
            assert!(poll!(discover_fut.as_mut()).is_pending());
            expire_deadline(&processor, ADMIN_SLOT);
            processor.handle_expired_slots().await;
            assert_eq!(discover_fut.await, Err(UfsError::Timeout));
        }
    }

    #[fuchsia::test]
    async fn test_discover_unit_descriptors_qemu_ocs_quirk() {
        use crate::constants::QUERY_RESPONSE_INVALID_INDEX;
        use crate::request_list::OverallCommandStatus;
        use crate::testing::fake_ufs::FakeUtp;

        // UFS 4.0 section 10.7.9.3, Table 10.47: Invalid OPCODE.
        const INVALID_OPCODE: u8 = 0xFE;

        fn answer_with_ocs(
            mut utp: FakeUtp,
            count: usize,
            respond: impl Fn(&mut QueryUpiu) -> u8 + Send + 'static,
        ) -> thread::JoinHandle<()> {
            thread::spawn(move || {
                for _ in 0..count {
                    assert!(utp.wait_for_doorbell(ADMIN_SLOT));
                    let request: QueryUpiu = utp.request(ADMIN_SLOT);
                    let mut response = request;
                    response.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
                    let ocs = respond(&mut response);
                    utp.complete(ADMIN_SLOT, response.as_bytes(), ocs);
                }
            })
        }

        fn fill_unit(resp: &mut QueryUpiu, blocks: u64) {
            let unit = UnitDescriptor {
                length: u8::try_from(mem::size_of::<UnitDescriptor>()).unwrap(),
                descriptor_idn: DescriptorType::Unit as u8,
                lu_enable: LU_ENABLED,
                logical_block_size: 12,
                logical_block_count: U64::new(blocks),
                ..Default::default()
            };
            let bytes = unit.as_bytes();
            resp.command_data[..bytes.len()].copy_from_slice(bytes);
            resp.length = U16::new(u16::try_from(bytes.len()).unwrap());
        }

        let invalid_cmd_table = OverallCommandStatus::InvalidCommandTableAttributes as u8;
        let qemu_quirks = HostQuirks { qemu: true, ..Default::default() };

        // 1. Real hardware (qemu == false) keeps treating OCS = 1 as fatal and stops scanning.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_with_ocs(fake_utp(&mmio_vmo, &processor), 2, move |resp| {
                assert_eq!(resp.idn, DescriptorType::Unit as u8);
                if resp.index == 0 {
                    fill_unit(resp, 256);
                    OCS_SUCCESS
                } else {
                    resp.header.response = QUERY_RESPONSE_INVALID_INDEX;
                    invalid_cmd_table
                }
            });
            let mut mgr = DeviceManager::new(HostQuirks::default());
            mgr.lun_scan_count = 3;
            assert_eq!(mgr.discover_unit_descriptors(&processor).await, Err(UfsError::IoError));
            queries.join().unwrap();
        }

        // 2. QEMU (qemu == true) skips an unpopulated LUN rejected with OCS = 1 and
        //    Invalid INDEX (0xFC), continues scanning, and does not leak the quirk to later
        //    queries.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_with_ocs(fake_utp(&mmio_vmo, &processor), 4, move |resp| {
                if resp.idn == DescriptorType::Device as u8 {
                    resp.header.response = QUERY_RESPONSE_INVALID_INDEX;
                    return invalid_cmd_table;
                }
                assert_eq!(resp.idn, DescriptorType::Unit as u8);
                match resp.index {
                    0 => {
                        fill_unit(resp, 256);
                        OCS_SUCCESS
                    }
                    1 => {
                        resp.header.response = QUERY_RESPONSE_INVALID_INDEX;
                        invalid_cmd_table
                    }
                    2 => {
                        fill_unit(resp, 512);
                        OCS_SUCCESS
                    }
                    other => panic!("unexpected LUN index {other}"),
                }
            });
            let mut mgr = DeviceManager::new(qemu_quirks);
            mgr.lun_scan_count = 3;
            let units = mgr.discover_unit_descriptors(&processor).await.unwrap();
            assert_eq!(units.len(), 2);
            assert_eq!(units[0].lun, 0);
            assert_eq!(units[0].descriptor.logical_block_count.get(), 256);
            assert_eq!(units[1].lun, 2);
            assert_eq!(units[1].descriptor.logical_block_count.get(), 512);

            let other_req = QueryUpiu::read_typed_descriptor::<DeviceDescriptor>(0);
            assert_eq!(processor.send_query_upiu(&other_req).await.err(), Some(UfsError::IoError));
            queries.join().unwrap();
        }

        // 3. Other OCS errors stay fatal even when qemu == true.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_with_ocs(fake_utp(&mmio_vmo, &processor), 1, |resp| {
                resp.header.response = QUERY_RESPONSE_INVALID_INDEX;
                OverallCommandStatus::InvalidPrdtAttributes as u8
            });
            let mut mgr = DeviceManager::new(qemu_quirks);
            mgr.lun_scan_count = 2;
            assert_eq!(mgr.discover_unit_descriptors(&processor).await, Err(UfsError::IoError));
            queries.join().unwrap();
        }

        // 4. OCS = 1 with response == 0 stays fatal even when qemu == true.
        {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_with_ocs(fake_utp(&mmio_vmo, &processor), 1, move |resp| {
                fill_unit(resp, 256);
                resp.header.response = 0;
                invalid_cmd_table
            });
            let mut mgr = DeviceManager::new(qemu_quirks);
            mgr.lun_scan_count = 2;
            assert_eq!(mgr.discover_unit_descriptors(&processor).await, Err(UfsError::IoError));
            queries.join().unwrap();
        }

        // 5. Wrong transaction code, mismatched task tag, and non-Invalid-INDEX response codes
        //    stay fatal even when qemu == true.
        let invalid_responses = [
            (
                "wrong trans_code",
                UpiuTransactionCode::RejectUpiu as u8,
                ADMIN_SLOT,
                QUERY_RESPONSE_INVALID_INDEX,
            ),
            (
                "mismatched task_tag",
                UpiuTransactionCode::QueryResponse as u8,
                ADMIN_SLOT - 1,
                QUERY_RESPONSE_INVALID_INDEX,
            ),
            (
                "non-absent-LUN response",
                UpiuTransactionCode::QueryResponse as u8,
                ADMIN_SLOT,
                INVALID_OPCODE,
            ),
        ];
        for (case, trans_type, task_tag, response) in invalid_responses {
            let (mmio_vmo, processor) = create_test_processor();
            let queries = answer_with_ocs(fake_utp(&mmio_vmo, &processor), 1, move |resp| {
                resp.header.trans_type = trans_type;
                resp.header.task_tag = task_tag;
                resp.header.response = response;
                invalid_cmd_table
            });
            let mut mgr = DeviceManager::new(qemu_quirks);
            mgr.lun_scan_count = 2;
            assert_eq!(
                mgr.discover_unit_descriptors(&processor).await,
                Err(UfsError::IoError),
                "{case}",
            );
            queries.join().unwrap();
        }
    }

    /// Returns the `ADMIN_SLOT` Query Response to a `SetFlag` or `ReadFlag` of `fDeviceInit`.
    fn flag_resp(opcode: QueryOpcode, val: u32) -> QueryUpiu {
        let mut resp = QueryUpiu::read_flag(Flag::DeviceInit);
        resp.header.trans_type = UpiuTransactionCode::QueryResponse as u8;
        resp.header.task_tag = ADMIN_SLOT;
        resp.opcode = opcode as u8;
        resp.value = U32::new(val);
        resp
    }

    #[fuchsia::test]
    fn test_device_init_limits_read_flag_timeout_to_time_left() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        exec.set_fake_time(fasync::MonotonicInstant::from_zx(zx::MonotonicInstant::get()));

        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        assert_eq!(processor.command_timeout(), COMMAND_TIMEOUT);

        let mut timeout_task = std::pin::pin!(processor.run_io_timeout_task());
        assert!(exec.run_until_stalled(&mut timeout_task).is_pending());

        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.device_init_timeout = zx::MonotonicDuration::from_millis(500);

        // Answer `SetFlag(DeviceInit)` and the first `ReadFlag(DeviceInit)` (value `1`), then
        // leave the second `ReadFlag` unanswered. Its slot timeout must be capped to the remaining
        // `device_init_timeout` budget rather than `QUERY_TIMEOUT` (1.5 s).
        {
            let mut fut = std::pin::pin!(mgr.device_init(&processor));
            assert!(exec.run_until_stalled(&mut fut).is_pending());
            let req: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(req.opcode, QueryOpcode::SetFlag as u8);
            utp.complete(ADMIN_SLOT, flag_resp(QueryOpcode::SetFlag, 0).as_bytes(), OCS_SUCCESS);
            assert!(exec.run_until_stalled(&mut fut).is_pending());
            let req: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(req.opcode, QueryOpcode::ReadFlag as u8);

            // `schedule_slot_locked` stamps `slot.deadline` with real `zx::MonotonicInstant::get()`
            // while `device_init` uses fake time (seeded from real time above). Keeping
            // `elapsed_first_read` well below `expected_timeout` guarantees `slot_deadline - 1 ms`
            // stays ahead of fake time below.
            let elapsed_first_read = zx::MonotonicDuration::from_millis(100);
            exec.set_fake_time(fasync::MonotonicInstant::now() + elapsed_first_read.into());
            utp.complete(ADMIN_SLOT, flag_resp(QueryOpcode::ReadFlag, 1).as_bytes(), OCS_SUCCESS);
            assert!(exec.run_until_stalled(&mut fut).is_pending());

            exec.set_fake_time(fasync::MonotonicInstant::now() + DEVICE_INIT_POLL_INTERVAL.into());
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut fut).is_pending());
            let req: QueryUpiu = utp.request(ADMIN_SLOT);
            assert_eq!(req.opcode, QueryOpcode::ReadFlag as u8);

            let expected_timeout =
                mgr.device_init_timeout - elapsed_first_read - DEVICE_INIT_POLL_INTERVAL;
            assert!(expected_timeout < QUERY_TIMEOUT);
            let slot_deadline = {
                let list = processor.request_list().lock();
                let slot = list.slot(ADMIN_SLOT).unwrap();
                assert_eq!(slot.timeout, expected_timeout);
                slot.deadline.unwrap()
            };
            assert!(exec.run_until_stalled(&mut timeout_task).is_pending());
            assert_eq!(
                fasync::TestExecutor::next_timer(),
                Some(fasync::MonotonicInstant::from_zx(slot_deadline))
            );

            exec.set_fake_time(fasync::MonotonicInstant::from_zx(
                slot_deadline - zx::MonotonicDuration::from_millis(1),
            ));
            assert!(!exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut timeout_task).is_pending());
            assert!(exec.run_until_stalled(&mut fut).is_pending());

            exec.set_fake_time(fasync::MonotonicInstant::from_zx(slot_deadline));
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut timeout_task).is_pending());
            assert_eq!(
                exec.run_until_stalled(&mut fut),
                std::task::Poll::Ready(Err(UfsError::Timeout))
            );
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Timeout);
        }

        let power = test_power(&processor);
        let std::task::Poll::Ready(mut guard) =
            exec.run_until_stalled(&mut std::pin::pin!(power.lock()))
        else {
            panic!("uncontended PowerControl::lock must complete immediately");
        };
        assert_eq!(
            exec.run_until_stalled(&mut std::pin::pin!(guard.quiesce())),
            std::task::Poll::Ready(Ok(()))
        );
        assert_eq!(exec.run_until_stalled(&mut timeout_task), std::task::Poll::Ready(()));
    }

    #[fuchsia::test]
    fn test_device_init_floors_final_poll_timeout_and_skips_tail_sleep() {
        let mut exec = fasync::TestExecutor::new_with_fake_time();
        let (mmio_vmo, processor) = create_test_processor();
        let mut utp = fake_utp(&mmio_vmo, &processor);
        let mut mgr = DeviceManager::new(HostQuirks::default());
        mgr.device_init_timeout = zx::MonotonicDuration::from_millis(200);

        // 1. Sub-millisecond remaining budget floors `poll_timeout` at
        // `MIN_DEVICE_INIT_QUERY_TIMEOUT`, leaving `ADMIN_SLOT` free on a healthy response.
        {
            let mut fut = std::pin::pin!(mgr.device_init(&processor));
            assert!(exec.run_until_stalled(&mut fut).is_pending());
            utp.complete(ADMIN_SLOT, flag_resp(QueryOpcode::SetFlag, 0).as_bytes(), OCS_SUCCESS);
            assert!(exec.run_until_stalled(&mut fut).is_pending());

            // Advance so 700 us remains (> `DEVICE_INIT_POLL_INTERVAL` = 500 us) before completing
            // the first `ReadFlag`, leaving 200 us after the 500 us poll sleep.
            let near_end = mgr.device_init_timeout - zx::MonotonicDuration::from_micros(700);
            exec.set_fake_time(fasync::MonotonicInstant::now() + near_end.into());
            utp.complete(ADMIN_SLOT, flag_resp(QueryOpcode::ReadFlag, 1).as_bytes(), OCS_SUCCESS);
            assert!(exec.run_until_stalled(&mut fut).is_pending());

            exec.set_fake_time(fasync::MonotonicInstant::now() + DEVICE_INIT_POLL_INTERVAL.into());
            assert!(exec.wake_expired_timers());
            assert!(exec.run_until_stalled(&mut fut).is_pending());

            assert_eq!(
                processor.request_list().lock().slot(ADMIN_SLOT).unwrap().timeout,
                MIN_DEVICE_INIT_QUERY_TIMEOUT
            );

            // Answer with `fDeviceInit == 1` while 200 us remains (`<= DEVICE_INIT_POLL_INTERVAL`):
            // returns `Timeout` immediately without arming a tail sleep or quarantining the slot.
            utp.complete(ADMIN_SLOT, flag_resp(QueryOpcode::ReadFlag, 1).as_bytes(), OCS_SUCCESS);
            assert_eq!(
                exec.run_until_stalled(&mut fut),
                std::task::Poll::Ready(Err(UfsError::Timeout))
            );
            assert_eq!(fasync::TestExecutor::next_timer(), None);
            assert_eq!(slot_state(&processor, ADMIN_SLOT), SlotState::Free);
        }
    }
}
