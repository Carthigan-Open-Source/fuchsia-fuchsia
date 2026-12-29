// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Host controller and UFS device quirks.
//!
//! [`HostQuirks`] describes host controller workarounds known before UniPro setup (from PCI IDs
//! at bind, board configuration in `meta/ufs-rust-pdev.dml`, or host controller manufacturer ID
//! (`HCMID`) after link startup). [`DeviceQuirks`] describes attached-device workarounds known
//! after reading the Device Descriptor's `wManufacturerID`.

use crate::constants::{
    GOOGLE_UFSHCI_MANUFACTURER_ID, INTEL_VENDOR_ID, QEMU_UFS_DEVICE_ID, REDHAT_VENDOR_ID,
    SAMSUNG_MANUFACTURER_ID,
};

/// Host controller quirks detected from PCI IDs, board configuration, or the host controller
/// manufacturer ID (`HCMID`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HostQuirks {
    /// Intel host: 19.2 MHz `bRefClkFreq` and link timing workarounds.
    pub intel: bool,
    /// QEMU: skip UniPro attribute setup, power mode change, auto-hibernate, and all power
    /// management (`LinkIdle`, runtime `Sleep`, suspend/resume), and accept `OCS = 1` on
    /// `Invalid INDEX` (`0xFC`) Unit Descriptor discovery queries.
    pub qemu: bool,
    /// Increment local `PA_TActivate` by 1 granularity unit after link startup on hosts whose reset
    /// default leaves too little PHY wake margin on hibernate exit.
    pub increment_host_pa_tactivate: bool,
    /// Minimum delay in microseconds to wait asynchronously after `DME_LINKSTARTUP` succeeds before
    /// issuing the first UTP command (`NOP OUT`); `0` disables the wait.
    pub post_link_startup_delay_us: u32,
}

impl HostQuirks {
    /// Returns the quirks for a platform device host.
    pub fn for_pdev() -> Self {
        Self::default()
    }

    /// Returns the quirks for a PCI function.
    pub fn from_pci_ids(vendor_id: u16, device_id: u16) -> Self {
        let qemu = vendor_id == REDHAT_VENDOR_ID && device_id == QEMU_UFS_DEVICE_ID;
        Self {
            intel: !qemu && vendor_id == INTEL_VENDOR_ID,
            qemu,
            increment_host_pa_tactivate: false,
            post_link_startup_delay_us: 0,
        }
    }

    /// Enables `HCMID` host controller quirks after link startup.
    pub fn with_host_manufacturer_id(mut self, manufacturer_id: u16) -> Self {
        if manufacturer_id == GOOGLE_UFSHCI_MANUFACTURER_ID {
            self.increment_host_pa_tactivate = true;
        }
        self
    }

    /// Applies the opt-in `bump_host_tactivate` configuration flag without clearing an already
    /// enabled `increment_host_pa_tactivate` quirk.
    pub fn with_bump_host_tactivate(mut self, bump: bool) -> Self {
        self.increment_host_pa_tactivate |= bump;
        self
    }

    /// Configures the post-link-startup settle delay in microseconds (`0` disables the wait).
    pub fn with_post_link_startup_delay_us(mut self, delay_us: u32) -> Self {
        self.post_link_startup_delay_us = delay_us;
        self
    }

    /// Returns the post-link-startup settle delay (`ZERO` when disabled).
    pub fn post_link_startup_delay(self) -> zx::MonotonicDuration {
        zx::MonotonicDuration::from_micros(i64::from(self.post_link_startup_delay_us))
    }
}

/// Device hibernate timing quirks selected from the Device Descriptor's `wManufacturerID`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DeviceQuirks {
    /// Ensure peer `PA_TActivate` (in microseconds) strictly exceeds local `PA_TActivate` so the
    /// device PHY receiver wakes before the host finishes transmitting a hibernate-exit burst.
    pub raise_peer_pa_tactivate: bool,
    /// Add 1 unit (`100 us`) to local `PA_Hibern8Time` so the host holds the link in hibernate
    /// past the device's minimum residency time before exiting.
    pub bump_host_hibern8_time: bool,
}

impl DeviceQuirks {
    pub fn from_manufacturer_id(manufacturer_id: u16) -> Self {
        // Samsung UFS devices require peer PA_TActivate > host PA_TActivate and +1 unit on local
        // PA_Hibern8Time to avoid UIC Hibern8 exit errors.
        match manufacturer_id {
            SAMSUNG_MANUFACTURER_ID => {
                Self { raise_peer_pa_tactivate: true, bump_host_hibern8_time: true }
            }
            _ => Self::default(),
        }
    }

    pub fn any(self) -> bool {
        self.raise_peer_pa_tactivate || self.bump_host_hibern8_time
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_host_quirks_from_pci_and_host_manufacturer_ids() {
        assert_eq!(
            HostQuirks::from_pci_ids(REDHAT_VENDOR_ID, QEMU_UFS_DEVICE_ID),
            HostQuirks { qemu: true, ..Default::default() }
        );
        assert_eq!(HostQuirks::from_pci_ids(REDHAT_VENDOR_ID, 0x0001), HostQuirks::default());
        assert_eq!(
            HostQuirks::from_pci_ids(INTEL_VENDOR_ID, 0x98FA),
            HostQuirks { intel: true, ..Default::default() }
        );
        assert_eq!(HostQuirks::from_pci_ids(0x144D, QEMU_UFS_DEVICE_ID), HostQuirks::default());
        assert_eq!(
            HostQuirks::for_pdev().with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID),
            HostQuirks { increment_host_pa_tactivate: true, ..HostQuirks::for_pdev() }
        );
        assert_eq!(
            HostQuirks::for_pdev().with_host_manufacturer_id(0x1234),
            HostQuirks::for_pdev()
        );
    }

    #[fuchsia::test]
    fn test_host_quirks_with_bump_host_tactivate() {
        const SYNOPSYS_DEFAULT_HCMID: u16 = 0x05e6;
        assert_eq!(
            HostQuirks::for_pdev()
                .with_bump_host_tactivate(false)
                .with_host_manufacturer_id(SYNOPSYS_DEFAULT_HCMID),
            HostQuirks::for_pdev()
        );
        assert_eq!(
            HostQuirks::for_pdev()
                .with_bump_host_tactivate(true)
                .with_host_manufacturer_id(SYNOPSYS_DEFAULT_HCMID),
            HostQuirks { increment_host_pa_tactivate: true, ..HostQuirks::for_pdev() }
        );
        assert_eq!(
            HostQuirks::for_pdev()
                .with_bump_host_tactivate(true)
                .with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID),
            HostQuirks { increment_host_pa_tactivate: true, ..HostQuirks::for_pdev() }
        );
        assert_eq!(
            HostQuirks::for_pdev()
                .with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID)
                .with_bump_host_tactivate(false),
            HostQuirks { increment_host_pa_tactivate: true, ..HostQuirks::for_pdev() }
        );
        assert_eq!(
            HostQuirks::from_pci_ids(INTEL_VENDOR_ID, 0x98FA).with_bump_host_tactivate(true),
            HostQuirks {
                intel: true,
                qemu: false,
                increment_host_pa_tactivate: true,
                post_link_startup_delay_us: 0,
            }
        );
        assert_eq!(
            HostQuirks::from_pci_ids(0x144D, 0x0001).with_bump_host_tactivate(false),
            HostQuirks::default()
        );
    }

    #[fuchsia::test]
    fn test_host_quirks_with_post_link_startup_delay_us() {
        assert_eq!(HostQuirks::for_pdev().post_link_startup_delay(), zx::MonotonicDuration::ZERO);
        let delayed = HostQuirks::for_pdev()
            .with_post_link_startup_delay_us(5_000)
            .with_host_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID);
        assert_eq!(delayed.post_link_startup_delay_us, 5_000);
        assert_eq!(delayed.post_link_startup_delay(), zx::MonotonicDuration::from_micros(5_000));
        assert!(delayed.increment_host_pa_tactivate);

        let max_delay = HostQuirks::for_pdev().with_post_link_startup_delay_us(u32::MAX);
        assert_eq!(
            max_delay.post_link_startup_delay(),
            zx::MonotonicDuration::from_micros(i64::from(u32::MAX))
        );
    }

    #[fuchsia::test]
    fn test_device_quirks_from_manufacturer_id() {
        let samsung = DeviceQuirks::from_manufacturer_id(SAMSUNG_MANUFACTURER_ID);
        assert_eq!(
            samsung,
            DeviceQuirks { raise_peer_pa_tactivate: true, bump_host_hibern8_time: true }
        );
        assert!(samsung.any());

        assert_eq!(
            DeviceQuirks::from_manufacturer_id(GOOGLE_UFSHCI_MANUFACTURER_ID),
            DeviceQuirks::default()
        );
        assert!(!DeviceQuirks::default().any());
        assert_eq!(DeviceQuirks::from_manufacturer_id(0x0000), DeviceQuirks::default());
    }
}
