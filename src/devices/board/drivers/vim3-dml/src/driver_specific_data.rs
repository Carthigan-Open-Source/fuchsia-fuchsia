// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::Context;
use dml_a311d_hw_constants::a311d_hw;
use dml_g12b_clk_constants::g12b_clk;
use fidl_fuchsia_driver_metadata as fdr;
use fidl_fuchsia_hardware_clockimpl as clockimpl;
use fidl_fuchsia_hardware_sdmmc;

/// Maps child device names (defined in DML) to helper functions that construct and
/// serialize their driver-specific metadata.
pub static VIM3_DRIVER_METADATA: dml_config::parser::DriverSpecificMetadata = phf::phf_map! {
    // TODO(https://fxbug.dev/573663675): Fix the nna metadata in DML.
    "nna-ff100000" => &[
        ("0", get_aml_nna_metadata),
    ],
    "usb-ff400000" => &[
        ("fuchsia.hardware.usb.dwc2.Metadata", get_dwc2_metadata),
    ],
    "cpu-controller-0" => &[
        ("fuchsia.hardware.amlogic.metadata.CpuMetadata", get_cpu_metadata),
    ],
    "bt-uart-ffd24000" => &[
        ("fuchsia.hardware.serial.SerialPortInfo", get_bt_uart_metadata),
    ],
    "wifi" => &[
        ("fuchsia.wlan.broadcom.WifiConfig", get_wifi_metadata),
    ],
    "clock-controller-ff63c000" => &[
        ("fuchsia.hardware.clockimpl.InitMetadata", get_clock_init_metadata),
    ],
    "i2c-1c000" => &[
        ("fuchsia.hardware.i2c.businfo.I2CBusMetadata", get_empty_i2c_metadata),
    ],
    "mmc-ffe07000" => &[
        ("fuchsia.hardware.sdmmc.SdmmcMetadata", get_emmc_metadata),
    ],
    "mmc-ffe05000" => &[
        ("fuchsia.hardware.sdmmc.SdmmcMetadata", get_sdcard_metadata),
    ],
    "mmc-ffe03000" => &[
        ("fuchsia.hardware.sdmmc.SdmmcMetadata", get_sdio_metadata),
    ],
};

/// Returns the SRAM base address for the NNA.
/// This matches the value in `src/devices/board/drivers/vim3-devicetree/visitors/vim3-nna.cc`.
fn get_aml_nna_metadata() -> anyhow::Result<Vec<u8>> {
    let sram_base: u64 = u64::from(a311d_hw::NNA_SRAM_BASE);
    Ok(sram_base.to_le_bytes().to_vec())
}

fn get_dwc2_metadata() -> anyhow::Result<Vec<u8>> {
    use fidl_fuchsia_hardware_usb_dwc2::{DmaBurstLen, Metadata};
    let mut tx_fifo_sizes = [0; 15];
    tx_fifo_sizes[0] = 128;
    tx_fifo_sizes[1] = 4;
    tx_fifo_sizes[2] = 128;
    tx_fifo_sizes[3] = 128;

    let metadata = Metadata {
        dma_burst_len: DmaBurstLen::Incr8,
        usb_turnaround_time: 9,
        rx_fifo_size: 256,
        nptx_fifo_size: 32,
        tx_fifo_sizes,
    };
    fidl::persist(&metadata).context("Failed to serialize dwc2 metadata")
}

fn get_cpu_metadata() -> anyhow::Result<Vec<u8>> {
    use fidl_fuchsia_hardware_amlogic_metadata::{CpuMetadata, OperatingPoint, PerformanceDomain};

    let performance_domains = vec![
        PerformanceDomain {
            id: 1,
            core_count: 4,
            relative_performance: 255,
            name: "a311d-arm-a73".to_string(),
        },
        PerformanceDomain {
            id: 2,
            core_count: 2,
            relative_performance: 112,
            name: "a311d-arm-a53".to_string(),
        },
    ];

    let operating_points = vec![
        OperatingPoint { freq_hz: 1000000000, volt_uv: 731000, pd_id: 1 },
        OperatingPoint { freq_hz: 1200000000, volt_uv: 751000, pd_id: 1 },
        OperatingPoint { freq_hz: 1398000000, volt_uv: 771000, pd_id: 1 },
        OperatingPoint { freq_hz: 1512000000, volt_uv: 771000, pd_id: 1 },
        OperatingPoint { freq_hz: 1608000000, volt_uv: 781000, pd_id: 1 },
        OperatingPoint { freq_hz: 1704000000, volt_uv: 791000, pd_id: 1 },
        OperatingPoint { freq_hz: 1800000000, volt_uv: 831000, pd_id: 1 },
        OperatingPoint { freq_hz: 1908000000, volt_uv: 861000, pd_id: 1 },
        OperatingPoint { freq_hz: 2016000000, volt_uv: 911000, pd_id: 1 },
        OperatingPoint { freq_hz: 2208000000, volt_uv: 1011000, pd_id: 1 },
        OperatingPoint { freq_hz: 1000000000, volt_uv: 761000, pd_id: 2 },
        OperatingPoint { freq_hz: 1200000000, volt_uv: 781000, pd_id: 2 },
        OperatingPoint { freq_hz: 1398000000, volt_uv: 811000, pd_id: 2 },
        OperatingPoint { freq_hz: 1512000000, volt_uv: 861000, pd_id: 2 },
        OperatingPoint { freq_hz: 1608000000, volt_uv: 901000, pd_id: 2 },
        OperatingPoint { freq_hz: 1704000000, volt_uv: 951000, pd_id: 2 },
        OperatingPoint { freq_hz: 1800000000, volt_uv: 1001000, pd_id: 2 },
    ];

    let metadata = CpuMetadata {
        performance_domains: Some(performance_domains),
        operating_points: Some(operating_points),
        ..Default::default()
    };

    fidl::persist(&metadata).context("Failed to serialize cpu metadata")
}

fn get_wifi_metadata() -> anyhow::Result<Vec<u8>> {
    use fidl_fuchsia_wlan_broadcom::{CcEntry, IovarCommand, IovarEntry, WifiConfig};

    let cc_codes = vec![
        "WW", "AU", "CA", "US", "GB", "BE", "BG", "CZ", "DK", "DE", "EE", "IE", "GR", "ES", "FR",
        "HR", "IT", "CY", "LV", "LT", "LU", "HU", "MT", "NL", "AT", "PL", "PT", "RO", "SI", "SK",
        "FI", "SE", "EL", "IS", "LI", "TR", "CH", "NO", "JP", "",
    ];

    let cc_table =
        cc_codes.into_iter().map(|cc| CcEntry { cc_abbr: cc.to_string(), cc_rev: 0 }).collect();

    let metadata = WifiConfig {
        oob_irq_mode: 8,
        clm_needed: false,
        iovar_table: vec![IovarEntry::Command(IovarCommand { cmd: 86, val: 0 })],
        cc_table,
    };

    fidl::persist(&metadata).context("Failed to serialize wifi metadata")
}

fn get_bt_uart_metadata() -> anyhow::Result<Vec<u8>> {
    use fidl_fuchsia_hardware_serial::{Class, SerialPortInfo};

    let metadata =
        SerialPortInfo { serial_class: Class::BluetoothHci, serial_vid: 6, serial_pid: 3 };

    fidl::persist(&metadata).context("Failed to serialize bt uart metadata")
}

fn get_clock_init_metadata() -> anyhow::Result<Vec<u8>> {
    use clockimpl::{DisableType, EnableType, InitCall, InitStep};
    let metadata = clockimpl::InitMetadata {
        steps: vec![
            InitStep {
                id: Some(g12b_clk::HIFI_PLL),
                call: Some(InitCall::Disable(DisableType {})),
                ..Default::default()
            },
            InitStep {
                id: Some(g12b_clk::HIFI_PLL),
                call: Some(InitCall::RateHz(768_000_000)),
                ..Default::default()
            },
            InitStep {
                id: Some(g12b_clk::HIFI_PLL),
                call: Some(InitCall::Enable(EnableType {})),
                ..Default::default()
            },
            // Configure PCIE_PLL to 100MHz and enable it
            InitStep {
                id: Some(g12b_clk::PCIE_PLL),
                call: Some(InitCall::Disable(DisableType {})),
                ..Default::default()
            },
            InitStep {
                id: Some(g12b_clk::PCIE_PLL),
                call: Some(InitCall::RateHz(100_000_000)),
                ..Default::default()
            },
            InitStep {
                id: Some(g12b_clk::PCIE_PLL),
                call: Some(InitCall::Enable(EnableType {})),
                ..Default::default()
            },
            // Enable USB Gate
            InitStep {
                id: Some(g12b_clk::USB),
                call: Some(InitCall::Enable(EnableType {})),
                ..Default::default()
            },
            // Enable USB1 to DDR Gate
            InitStep {
                id: Some(g12b_clk::USB1_TO_DDR),
                call: Some(InitCall::Enable(EnableType {})),
                ..Default::default()
            },
            InitStep {
                id: Some(g12b_clk::TSENSOR),
                call: Some(InitCall::Enable(EnableType {})),
                ..Default::default()
            },
        ],
    };
    fidl::persist(&metadata).context("Failed to serialize clock init metadata")
}

fn get_emmc_metadata() -> anyhow::Result<Vec<u8>> {
    let metadata = fidl_fuchsia_hardware_sdmmc::SdmmcMetadata {
        max_frequency: Some(120_000_000),
        speed_capabilities: Some(fidl_fuchsia_hardware_sdmmc::SdmmcHostPrefs::DISABLE_HS400),
        removable: Some(false),
        use_fidl: Some(true),
        instance_identifier: Some("mmc@ffe07000".to_string()),
        ..Default::default()
    };
    fidl::persist(&metadata).context("Failed to serialize eMMC metadata")
}

fn get_sdcard_metadata() -> anyhow::Result<Vec<u8>> {
    let metadata = fidl_fuchsia_hardware_sdmmc::SdmmcMetadata {
        max_frequency: Some(50_000_000),
        removable: Some(true),
        use_fidl: Some(false),
        instance_identifier: Some("mmc@ffe05000".to_string()),
        ..Default::default()
    };
    fidl::persist(&metadata).context("Failed to serialize SD card metadata")
}

fn get_sdio_metadata() -> anyhow::Result<Vec<u8>> {
    let metadata = fidl_fuchsia_hardware_sdmmc::SdmmcMetadata {
        max_frequency: Some(100_000_000),
        removable: Some(true),
        use_fidl: Some(false),
        instance_identifier: Some("mmc@ffe03000".to_string()),
        ..Default::default()
    };
    fidl::persist(&metadata).context("Failed to serialize SDIO metadata")
}

fn get_empty_i2c_metadata() -> anyhow::Result<Vec<u8>> {
    let dictionary = fdr::Dictionary {
        entries: Some(vec![
            fdr::DictionaryEntry {
                key: "provider".to_string(),
                value: fdr::DictionaryValue::Int64(1),
            },
            fdr::DictionaryEntry {
                key: "channels._count".to_string(),
                value: fdr::DictionaryValue::Int64(0),
            },
        ]),
        ..Default::default()
    };
    fidl::persist(&dictionary).context("Failed to serialize empty i2c metadata")
}
