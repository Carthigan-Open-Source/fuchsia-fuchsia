// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitfield::bitfield;
use core::fmt::{Debug, Display};
use core::pin::Pin;
use fidl_next::Client;
use fidl_next_fuchsia_hardware_pci::{
    BarResult, CapabilityId, Command, Config, Device, DeviceInfo, ExtendedCapabilityId,
    InterruptMode, InterruptModes, MAX_BAR_COUNT,
};
use fuchsia_async::{MonotonicDuration, MonotonicInstant, OnInterrupt, TimeoutExt};
use futures::StreamExt;
use log::{error, info};
use mmio::region::MmioRegion;
use mmio::vmo::{VmoMapping, VmoMemory};
use zx::Status;

// PCI Express Base Specification r7.0 7.2.
const EXTENDED_CONFIG_SIZE: u16 = 0x1000;
// PCI Local Bus Specification v3.0 6.1, Figure 6-1.
const CONFIG_HEADER_SIZE: u16 = 0x40;
// PCI Express Base Specification r7.0 7.5.1.2.1.
const BAR_STRIDE_BYTES: u16 = 4;

// PCI Local Bus Specification v3.0 6.2.5.1.
const BAR_MEMORY_TYPE_32: u8 = 0b00;
const BAR_MEMORY_TYPE_64: u8 = 0b10;

// PCI Local Bus Specification v3.0 6.2.5.1.
bitfield! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct BaseAddressRegister(u32);
    impl Debug;
    bool, io_space, _: 0;
    u8, memory_type, _: 2, 1;
    bool, prefetchable, _: 3;
    u32, io_addr_bits, _: 31, 2;
    u32, memory_addr_bits, _: 31, 4;
}

impl BaseAddressRegister {
    fn io_addr(self) -> u64 {
        u64::from(self.io_addr_bits()) << 2
    }

    fn memory_addr(self) -> u64 {
        u64::from(self.memory_addr_bits()) << 4
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarAttrs {
    Io,
    Memory { memory_type: u8, prefetchable: bool },
}

// PCI Local Bus Specification v3.0 6.8.1.3.
const MSI_CTRL_OFFSET: u16 = 2;

// PCI Local Bus Specification v3.0 6.8.1.3.
bitfield! {
    #[derive(Clone, Copy, PartialEq, Eq)]
    struct MsiControl(u16);
    impl Debug;
    bool, enable, _: 0;
    u8, multiple_message_capable, _: 3, 1;
    u8, multiple_message_enable, _: 6, 4;
    bool, can_be_64bit, _: 7;
}

const IRQ_TIMEOUT: MonotonicDuration = MonotonicDuration::from_seconds(5);

type Pci = Client<Device>;

#[derive(Clone, Copy, Debug)]
pub enum BarKind {
    Mmio32,
    Mmio64Prefetch,
    Io,
}

#[derive(Debug, PartialEq)]
enum BarHandle {
    Vmo(Result<u64, Status>),
    Io { addr: u64, kind: Result<u32, Status> },
}

pub async fn map_mmio_bar(pci: &Pci, bar_id: u32) -> Result<MmioRegion<VmoMemory>, Status> {
    let bar = pci.get_bar(bar_id).await.flat()?.result;
    let BarResult::Vmo(vmo) = bar.result else {
        return Err(Status::WRONG_TYPE);
    };
    let size = usize::try_from(bar.size).map_err(|_| Status::OUT_OF_RANGE)?;
    VmoMapping::map(0, size, vmo)
}

pub async fn wait_irq(mut stream: Pin<&mut OnInterrupt>) -> Result<(), Status> {
    match stream.next().on_timeout(MonotonicInstant::after(IRQ_TIMEOUT), || None).await {
        Some(res) => res.map(|_| ()),
        None => Err(Status::TIMED_OUT),
    }
}

fn fidl_err<T, E: Debug>(res: Result<T, fidl_next::Error<E>>) -> Result<T, Status> {
    res.inspect_err(|err| error!("PCI FIDL call failed: {err:?}")).map_err(|_| Status::INTERNAL)
}

pub trait FlatResult<T> {
    fn flat(self) -> Result<T, Status>;
}

impl<T, E: Debug> FlatResult<T> for Result<Result<T, Status>, fidl_next::Error<E>> {
    fn flat(self) -> Result<T, Status> {
        fidl_err(self).and_then(|inner| inner)
    }
}

pub fn bdf_string(info: &DeviceInfo) -> String {
    format!("{:02x}:{:02x}.{:x}", info.bus_id, info.dev_id, info.func_id)
}

pub struct Tester {
    bdf: String,
    device: &'static str,
    pass: u32,
    fail: u32,
}

impl Tester {
    pub fn new(info: &DeviceInfo, device: &'static str) -> Self {
        Self { bdf: bdf_string(info), device, pass: 0, fail: 0 }
    }

    pub fn pass(&mut self, case: &str, detail: impl Display) {
        self.pass += 1;
        info!("PCI_QEMU_TEST {} {} {case} PASS {detail}", self.bdf, self.device);
    }

    pub fn fail(&mut self, case: &str, detail: impl Display) {
        self.fail += 1;
        error!("PCI_QEMU_TEST {} {} {case} FAIL {detail}", self.bdf, self.device);
    }

    pub fn check_eq<T: PartialEq + Debug>(&mut self, case: &str, actual: T, expected: T) {
        if actual == expected {
            self.pass(case, format!("{actual:?}"));
        } else {
            self.fail(case, format!("expected {expected:?}, got {actual:?}"));
        }
    }

    pub fn finish(self) {
        info!(
            "PCI_QEMU_TEST {} {} DONE pass={} fail={}",
            self.bdf, self.device, self.pass, self.fail
        );
    }

    pub async fn check_reset_unsupported(&mut self, pci: &Pci) {
        self.check_eq("reset_device", pci.reset_device().await.flat(), Err(Status::NOT_SUPPORTED));
    }

    pub async fn check_device_info(&mut self, pci: &Pci, vid: u16, did: u16) {
        let actual: Result<_, Status> = async {
            let info = fidl_err(pci.get_device_info().await)?.info;
            let cfg = (
                cfg16(pci, Config::VendorId).await?,
                cfg16(pci, Config::DeviceId).await?,
                cfg8(pci, Config::ClassCodeBase).await?,
                cfg8(pci, Config::ClassCodeSub).await?,
                cfg8(pci, Config::ClassCodeIntr).await?,
                cfg8(pci, Config::RevisionId).await?,
            );
            let dev = (
                info.vendor_id,
                info.device_id,
                info.base_class,
                info.sub_class,
                info.program_interface,
                info.revision_id,
            );
            Ok((dev, cfg))
        }
        .await;
        match actual {
            Ok((dev, cfg)) => {
                let expect = (vid, did, dev.2, dev.3, dev.4, dev.5);
                self.check_eq("device_info", (dev, cfg), (expect, expect));
            }
            Err(status) => self.fail("device_info", format!("status={status:?}")),
        }
    }

    pub async fn check_config_bounds(&mut self, pci: &Pci) {
        let oob = EXTENDED_CONFIG_SIZE;
        // 16-bit and 32-bit accesses at the last byte straddle the end of config space.
        let last = EXTENDED_CONFIG_SIZE - 1;
        for (case, res) in [
            ("config_oob_r8", cfg8(pci, oob).await.map(|_| ())),
            ("config_oob_r16", cfg16(pci, oob).await.map(|_| ())),
            ("config_oob_r32", cfg32(pci, oob).await.map(|_| ())),
            ("config_oob_w8", pci.write_config8(oob, u8::MAX).await.flat()),
            ("config_oob_w16", pci.write_config16(oob, u16::MAX).await.flat()),
            ("config_oob_w32", pci.write_config32(oob, u32::MAX).await.flat()),
            ("config_straddle_r16", cfg16(pci, last).await.map(|_| ())),
            ("config_straddle_r32", cfg32(pci, last).await.map(|_| ())),
            ("config_straddle_w16", pci.write_config16(last, u16::MAX).await.flat()),
            ("config_straddle_w32", pci.write_config32(last, u32::MAX).await.flat()),
        ] {
            self.check_eq(case, res, Err(Status::OUT_OF_RANGE));
        }

        let mut ro_err = None;
        for addr in 0..CONFIG_HEADER_SIZE {
            let errs = [
                pci.write_config8(addr, u8::MAX).await.flat(),
                pci.write_config16(addr, u16::MAX).await.flat(),
                pci.write_config32(addr, u32::MAX).await.flat(),
            ];
            if let Some(res) = errs.into_iter().find(|r| *r != Err(Status::ACCESS_DENIED)) {
                ro_err = Some((addr, res));
                break;
            }
        }
        self.check_eq("config_header_ro", ro_err, None);

        // Writing back the first byte after the header checks that writes past 0x40 are accepted
        // without changing device state.
        let rewrite: Result<(), Status> = async {
            let value = cfg8(pci, CONFIG_HEADER_SIZE).await?;
            pci.write_config8(CONFIG_HEADER_SIZE, value).await.flat()
        }
        .await;
        self.check_eq("config_after_header_rw", rewrite, Ok(()));
    }

    pub async fn check_bus_mastering(&mut self, pci: &Pci) {
        let bme = Command::BUS_MASTER_EN.bits();
        let actual: Result<_, Status> = async {
            let init = cfg16(pci, Config::Command).await?;
            let on = set_and_read_cmd(pci, true).await?;
            let off = set_and_read_cmd(pci, false).await?;
            let restored = set_and_read_cmd(pci, (init & bme) != 0).await?;
            Ok((init, (on, off, restored)))
        }
        .await;
        match actual {
            Ok((init, cmds)) => {
                self.check_eq("bus_mastering", cmds, (init | bme, init & !bme, init));
            }
            Err(status) => self.fail("bus_mastering", format!("status={status:?}")),
        }
    }

    pub async fn check_bar_invalid_args(&mut self, pci: &Pci) {
        let res = pci.get_bar(u32::from(MAX_BAR_COUNT)).await.flat().map(|r| r.result.bar_id);
        self.check_eq("bar_invalid_args", res, Err(Status::INVALID_ARGS));
    }

    pub async fn check_bar(&mut self, pci: &Pci, bar_id: u32, kind: BarKind, size: u64) {
        let case = format!("bar{bar_id}");
        let bar = match pci.get_bar(bar_id).await.flat() {
            Ok(resp) => resp.result,
            Err(status) => {
                self.fail(&case, format!("get_bar status={status:?}"));
                return;
            }
        };
        info!("PCI_QEMU_TEST {} {} bar{bar_id} addr={:#x}", self.bdf, self.device, bar.address);

        let actual: Result<_, Status> = async {
            let (cfg_addr, attrs) = read_bar_config(pci, bar_id).await?;
            let handle = match &bar.result {
                BarResult::Vmo(vmo) => BarHandle::Vmo(vmo.get_size()),
                BarResult::Io(io) => {
                    BarHandle::Io { addr: io.address, kind: io.resource.info().map(|i| i.kind) }
                }
                BarResult::UnknownOrdinal_(_) => return Err(Status::WRONG_TYPE),
            };
            Ok((bar.bar_id, bar.size, cfg_addr, attrs, handle))
        }
        .await;
        let expected_vmo_size = size.next_multiple_of(u64::from(zx::system_get_page_size()));
        let expected_handle = match kind {
            BarKind::Io if cfg!(target_arch = "x86_64") => {
                BarHandle::Io { addr: bar.address, kind: Ok(zx::sys::ZX_RSRC_KIND_IOPORT) }
            }
            _ => BarHandle::Vmo(Ok(expected_vmo_size)),
        };
        self.check_eq(
            &case,
            actual,
            Ok((bar_id, size, bar.address, expected_bar_attrs(kind), expected_handle)),
        );
    }

    pub async fn check_bar_denied(&mut self, pci: &Pci, bar_id: u32, kind: BarKind) {
        let case = format!("bar{bar_id}");
        let res = pci.get_bar(bar_id).await.flat().map(|r| r.result.bar_id);
        let cfg = read_bar_config(pci, bar_id).await;
        if let Ok((addr, _)) = cfg {
            info!("PCI_QEMU_TEST {} {} bar{bar_id} addr={addr:#x}", self.bdf, self.device);
        }
        let actual = cfg.map(|(addr, attrs)| (res, addr != 0, attrs));
        self.check_eq(
            &case,
            actual,
            Ok((Err(Status::ACCESS_DENIED), true, expected_bar_attrs(kind))),
        );
    }

    pub async fn check_bar_absent(&mut self, pci: &Pci, bar_id: u32) {
        let res = pci.get_bar(bar_id).await.flat().map(|r| r.result.bar_id);
        self.check_eq(&format!("bar{bar_id}"), res, Err(Status::NOT_FOUND));
    }

    pub async fn check_capabilities(
        &mut self,
        pci: &Pci,
        expected: &[(CapabilityId, &[u8])],
        absent: &[CapabilityId],
    ) {
        let mut errs = Vec::new();
        for (id, want) in expected.iter().copied().chain(absent.iter().map(|&id| (id, &[][..]))) {
            match pci.get_capabilities(id).await {
                Ok(r) if r.offsets == want => {
                    for &off in &r.offsets {
                        if cfg8(pci, off).await != Ok(u8::from(id)) {
                            errs.push(format!("{id:?}@{off:#x} mismatch"));
                        }
                    }
                }
                Ok(r) => {
                    let got = &r.offsets;
                    errs.push(format!("{id:?}: expected {want:#x?}, got {got:#x?}"));
                }
                Err(err) => errs.push(format!("{id:?}: {err:?}")),
            }
        }
        self.check_eq("capabilities", errs, Vec::new());
    }

    pub async fn check_extended_capabilities(
        &mut self,
        pci: &Pci,
        expected: &[(ExtendedCapabilityId, &[u16])],
        absent: &[ExtendedCapabilityId],
    ) {
        let mut errs = Vec::new();
        for (id, want) in expected.iter().copied().chain(absent.iter().map(|&id| (id, &[][..]))) {
            match pci.get_extended_capabilities(id).await {
                Ok(r) if r.offsets == want => {
                    for &off in &r.offsets {
                        if cfg16(pci, off).await != Ok(u16::from(id)) {
                            errs.push(format!("{id:?}@{off:#x} mismatch"));
                        }
                    }
                }
                Ok(r) => {
                    let got = &r.offsets;
                    errs.push(format!("{id:?}: expected {want:#x?}, got {got:#x?}"));
                }
                Err(err) => errs.push(format!("{id:?}: {err:?}")),
            }
        }
        self.check_eq("extended_capabilities", errs, Vec::new());
    }

    pub async fn check_interrupt_modes(&mut self, pci: &Pci, expected: InterruptModes) {
        let modes = fidl_err(pci.get_interrupt_modes().await).map(|r| r.modes);
        self.check_eq("interrupt_modes", modes, Ok(expected));

        if expected.msi_count > 0 {
            let mmc: Result<u8, Status> = async {
                let caps = fidl_err(pci.get_capabilities(CapabilityId::Msi).await)?;
                let cap = *caps.offsets.first().ok_or(Status::NOT_FOUND)?;
                let ctrl = MsiControl(cfg16(pci, u16::from(cap) + MSI_CTRL_OFFSET).await?);
                Ok(1u8 << ctrl.multiple_message_capable())
            }
            .await;
            self.check_eq("interrupt_msi_mmc", mmc, Ok(expected.msi_count));
        }

        for (mode, count) in [
            (InterruptMode::Legacy, u32::from(expected.has_legacy)),
            (InterruptMode::Msi, u32::from(expected.msi_count)),
            (InterruptMode::MsiX, u32::from(expected.msix_count)),
        ] {
            let case = format!("interrupt_{mode:?}");
            if count > 0 {
                let first = pci.set_interrupt_mode(mode, count).await.flat();
                let reselect = pci.set_interrupt_mode(mode, count).await.flat();
                self.check_eq(&case, (first, reselect), (Ok(()), Ok(())));
            } else {
                let res = pci.set_interrupt_mode(mode, 1).await.flat();
                self.check_eq(&case, res, Err(Status::NOT_SUPPORTED));
            }
        }

        let off = (
            pci.set_interrupt_mode(InterruptMode::Legacy, 0).await.flat(),
            pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat(),
            pci.map_interrupt(0).await.flat().map(|_| ()),
        );
        self.check_eq(
            "interrupt_disable",
            off,
            (Err(Status::INVALID_ARGS), Ok(()), Err(Status::BAD_STATE)),
        );
    }

    pub async fn check_msi_enables_bus_mastering(&mut self, pci: &Pci, mode: InterruptMode) {
        let bme = Command::BUS_MASTER_EN.bits();
        let res: Result<_, Status> = async {
            let init = cfg16(pci, Config::Command).await?;
            pci.set_bus_mastering(false).await.flat()?;
            pci.set_interrupt_mode(mode, 1).await.flat()?;
            let enabled = (cfg16(pci, Config::Command).await? & bme) == bme;
            pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()?;
            pci.set_bus_mastering((init & bme) != 0).await.flat()?;
            Ok(enabled)
        }
        .await;
        self.check_eq(&format!("bus_master_on_{mode:?}"), res, Ok(true));
    }

    pub async fn check_map_interrupt_errors(&mut self, pci: &Pci, mode: InterruptMode, count: u32) {
        let res: Result<_, Status> = async {
            pci.set_interrupt_mode(mode, count).await.flat()?;
            let irq = pci.map_interrupt(0).await.flat()?.interrupt;
            let bad_disable = pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat();
            let bad_reselect = pci.set_interrupt_mode(mode, count).await.flat();
            let dup = pci.map_interrupt(0).await.flat().map(|_| ());
            let oob_max = pci.map_interrupt(u32::MAX).await.flat().map(|_| ());
            drop(irq);
            pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()?;
            Ok((bad_disable, bad_reselect, dup, oob_max))
        }
        .await;
        let expect = (
            Err(Status::BAD_STATE),
            Err(Status::BAD_STATE),
            Err(Status::ALREADY_BOUND),
            Err(Status::INVALID_ARGS),
        );
        self.check_eq(&format!("map_interrupt_{mode:?}"), res, Ok(expect));
    }

    pub async fn check_map_interrupt_out_of_range(
        &mut self,
        pci: &Pci,
        mode: InterruptMode,
        count: u32,
    ) {
        let res: Result<_, Status> = async {
            pci.set_interrupt_mode(mode, count).await.flat()?;
            let oob = pci.map_interrupt(count).await.flat().map(|_| ());
            pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat()?;
            Ok(oob)
        }
        .await;
        self.check_eq(&format!("map_interrupt_{mode:?}_oob"), res, Ok(Err(Status::INVALID_ARGS)));
    }

    pub async fn check_msix_hold(&mut self, pci: &Pci, count: u32) {
        let res: Result<_, Status> = async {
            pci.set_interrupt_mode(InterruptMode::MsiX, count).await.flat()?;
            let mut irqs = Vec::new();
            for id in 0..count {
                irqs.push(pci.map_interrupt(id).await.flat()?.interrupt);
            }
            let held = pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat();
            drop(irqs);
            let released = pci.set_interrupt_mode(InterruptMode::Disabled, 0).await.flat();
            Ok((held, released))
        }
        .await;
        self.check_eq("msix_hold", res, Ok((Err(Status::BAD_STATE), Ok(()))));
    }
}

fn expected_bar_attrs(kind: BarKind) -> BarAttrs {
    match kind {
        BarKind::Io => BarAttrs::Io,
        BarKind::Mmio32 => {
            BarAttrs::Memory { memory_type: BAR_MEMORY_TYPE_32, prefetchable: false }
        }
        BarKind::Mmio64Prefetch => {
            BarAttrs::Memory { memory_type: BAR_MEMORY_TYPE_64, prefetchable: true }
        }
    }
}

async fn read_bar_config(pci: &Pci, bar_id: u32) -> Result<(u64, BarAttrs), Status> {
    let bar_off = u16::try_from(bar_id)
        .ok()
        .and_then(|id| id.checked_mul(BAR_STRIDE_BYTES))
        .and_then(|off| off.checked_add(u16::from(Config::BaseAddresses)))
        .ok_or(Status::OUT_OF_RANGE)?;
    let low = BaseAddressRegister(cfg32(pci, bar_off).await?);
    if low.io_space() {
        return Ok((low.io_addr(), BarAttrs::Io));
    }
    let attrs =
        BarAttrs::Memory { memory_type: low.memory_type(), prefetchable: low.prefetchable() };
    let addr = if low.memory_type() == BAR_MEMORY_TYPE_64 {
        let hi_off = bar_off.checked_add(BAR_STRIDE_BYTES).ok_or(Status::OUT_OF_RANGE)?;
        let high = cfg32(pci, hi_off).await?;
        (u64::from(high) << 32) | low.memory_addr()
    } else {
        low.memory_addr()
    };
    Ok((addr, attrs))
}

async fn cfg8(pci: &Pci, offset: impl Into<u16>) -> Result<u8, Status> {
    pci.read_config8(offset.into()).await.flat().map(|r| r.value)
}

async fn cfg16(pci: &Pci, offset: impl Into<u16>) -> Result<u16, Status> {
    pci.read_config16(offset.into()).await.flat().map(|r| r.value)
}

async fn cfg32(pci: &Pci, offset: impl Into<u16>) -> Result<u32, Status> {
    pci.read_config32(offset.into()).await.flat().map(|r| r.value)
}

async fn set_and_read_cmd(pci: &Pci, enable: bool) -> Result<u16, Status> {
    pci.set_bus_mastering(enable).await.flat()?;
    cfg16(pci, Config::Command).await
}
