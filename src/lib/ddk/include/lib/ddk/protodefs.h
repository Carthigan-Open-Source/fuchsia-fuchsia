// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// ADDING A NEW PROTOCOL
// When adding a new protocol, add a macro call at the end of this file after
// the last protocol definition with a tag, value, name, and flags in the form:
//
// DDK_PROTOCOL_DEF(tag, value, name, flags)
//
// The value must be a unique identifier that is just the previous protocol
// value plus 1.

#ifndef SRC_LIB_DDK_INCLUDE_LIB_DDK_PROTODEFS_H_
#define SRC_LIB_DDK_INCLUDE_LIB_DDK_PROTODEFS_H_

// clang-format off

#ifndef DDK_PROTOCOL_DEF
#error Internal use only. Do not include.
#else
#ifndef PF_NOPUB
// Do not publish aliases in /dev/class/...
// Must be set for any protocol whose name is not mapped in
// src/devices/bin/driver_manager/devfs/class_names.h (enforced by
// ProtodefsPublishableEntriesAreMapped in
// src/devices/bin/driver_manager/tests/devfs_test.cc).
#define PF_NOPUB 1
#endif
DDK_PROTOCOL_DEF(CODEC,                   6,    "codec", 0)
// 8 was console
DDK_PROTOCOL_DEF(DEVICE,                  9,    "device", PF_NOPUB)
DDK_PROTOCOL_DEF(DISPLAY_CAPTURE_IMPL,    10,   "display-capture-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(DISPLAY_COORDINATOR,     11,   "display-coordinator", 0)
DDK_PROTOCOL_DEF(DISPLAY_ENGINE,          12,   "display-engine", PF_NOPUB)
// 13 was dotmatrix-display
DDK_PROTOCOL_DEF(ETHERNET,                14,   "ethernet", PF_NOPUB)
DDK_PROTOCOL_DEF(ETHERNET_IMPL,           15,   "ethernet-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(FRAMEBUFFER,             16,   "framebuffer", PF_NOPUB)
DDK_PROTOCOL_DEF(GOLDFISH_ADDRESS_SPACE,  17,   "goldfish-address-space", 0)
DDK_PROTOCOL_DEF(GOLDFISH_CONTROL,        18,   "goldfish-control", 0)
DDK_PROTOCOL_DEF(GOLDFISH_PIPE,           19,   "goldfish-pipe", 0)
DDK_PROTOCOL_DEF(GPIO,                    20,   "gpio", 0)
DDK_PROTOCOL_DEF(GPIO_IMPL,               21,   "gpio-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(HIDBUS,                  22,   "hidbus", PF_NOPUB)
DDK_PROTOCOL_DEF(HID_DEVICE,              23,   "input", 0)
DDK_PROTOCOL_DEF(I2C,                     24,   "i2c", 0)
DDK_PROTOCOL_DEF(I2C_IMPL ,               25,   "i2c-impl", PF_NOPUB)
// 26 was INPUTREPORT
DDK_PROTOCOL_DEF(ROOT,                    27,   "root", PF_NOPUB)
DDK_PROTOCOL_DEF(MISC,                    28,   "misc", PF_NOPUB)
DDK_PROTOCOL_DEF(ACPI,                    30,   "acpi", 0)
DDK_PROTOCOL_DEF(PCI,                     31,   "pci", PF_NOPUB)
DDK_PROTOCOL_DEF(PCIROOT,                 32,   "pci-root", PF_NOPUB)
DDK_PROTOCOL_DEF(USB,                     33,   "usb", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_DEVICE,              34,   "usb-device", 0)
DDK_PROTOCOL_DEF(USB_BUS,                 35,   "usb-bus", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_COMPOSITE,           36,   "usb-composite", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_DCI,                 37,   "usb-dci", PF_NOPUB)  // Device Controller Interface
DDK_PROTOCOL_DEF(USB_INTERFACE,           38,   "usb-interface", PF_NOPUB)
// USB_INTERFACE_ASSOCIATION defined as 166 below.
DDK_PROTOCOL_DEF(USB_PERIPHERAL,          39,   "usb-peripheral", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_FUNCTION,            40,   "usb-function", PF_NOPUB)
DDK_PROTOCOL_DEF(CACHE_TEST,              41,   "usb-cache-test", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_HCI,                 42,   "usb-hci", PF_NOPUB)  // Host Controller Interface
// 43 was usb-mode-switch
DDK_PROTOCOL_DEF(USB_DBC,                 44,   "usb-dbc", PF_NOPUB) // Debug Capability
DDK_PROTOCOL_DEF(USB_TESTER,              45,   "usb-tester", 0)
// 46 was usb-fwloader
DDK_PROTOCOL_DEF(BT_HCI,                  47,   "bt-hci", PF_NOPUB)
// 48 was bt-emulator
DDK_PROTOCOL_DEF(BT_TRANSPORT,            49,   "bt-transport", PF_NOPUB)
DDK_PROTOCOL_DEF(BT_HOST,                 50,   "bt-host", PF_NOPUB)
DDK_PROTOCOL_DEF(BT_GATT_SVC,             51,   "bt-gatt-svc", PF_NOPUB)
DDK_PROTOCOL_DEF(AUDIO,                   52,   "audio", PF_NOPUB)
DDK_PROTOCOL_DEF(MIDI,                    53,   "midi", 0)
DDK_PROTOCOL_DEF(SDHCI,                   54,   "sdhci", PF_NOPUB)
DDK_PROTOCOL_DEF(SDMMC,                   55,   "sdmmc", PF_NOPUB)
DDK_PROTOCOL_DEF(SDIO,                    56,   "sdio", 0)
// 57 was wlanphy
// 58 was wlanphy-impl
DDK_PROTOCOL_DEF(WLAN_FULLMAC,            59,   "wlan-fullmac", PF_NOPUB)
DDK_PROTOCOL_DEF(WLAN_FULLMAC_IMPL,       60,   "wlan-fullmac-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(WLAN_SOFTMAC,            61,   "wlan-softmac", PF_NOPUB)
DDK_PROTOCOL_DEF(CAMERA,                  64,   "camera", PF_NOPUB)
DDK_PROTOCOL_DEF(CAMERA_SENSOR,           65,   "camera-sensor", PF_NOPUB)
DDK_PROTOCOL_DEF(ISP,                     66,   "isp", PF_NOPUB)
DDK_PROTOCOL_DEF(CAMERA_SENSOR2,          67,   "camera-sensor2", PF_NOPUB)  // RESERVED
DDK_PROTOCOL_DEF(VCAM_FACTORY,            68,   "virtual-camera-factory", PF_NOPUB)
DDK_PROTOCOL_DEF(OUTPUT_STREAM,           69,   "output-stream", PF_NOPUB)
DDK_PROTOCOL_DEF(MEDIA_CODEC,             70,   "media-codec", 0)
DDK_PROTOCOL_DEF(BATTERY,                 71,   "battery", 0)
DDK_PROTOCOL_DEF(POWER,                   72,   "power", 0)
DDK_PROTOCOL_DEF(THERMAL,                 73,   "thermal", 0)
DDK_PROTOCOL_DEF(GPU_THERMAL,             74,   "gpu-thermal", PF_NOPUB)
DDK_PROTOCOL_DEF(PTY,                     75,   "pty", PF_NOPUB)
DDK_PROTOCOL_DEF(IHDA,                    76,   "intel-hda", PF_NOPUB)
DDK_PROTOCOL_DEF(IHDA_CODEC,              77,   "intel-hda-codec", PF_NOPUB)
DDK_PROTOCOL_DEF(IHDA_DSP,                78,   "intel-hda-dsp", PF_NOPUB)
DDK_PROTOCOL_DEF(TEST,                    80,   "test", 0)
DDK_PROTOCOL_DEF(TEST_COMPAT_CHILD,       81,   "test-compat-child", PF_NOPUB)
DDK_PROTOCOL_DEF(TEST_POWER_CHILD,        82,   "test-power-child", PF_NOPUB)
DDK_PROTOCOL_DEF(TEST_PARENT,             83,   "test-parent", PF_NOPUB)
// 84 was PBUS.
DDK_PROTOCOL_DEF(PDEV,                    85,   "platform-dev", PF_NOPUB)
// 86 was I2C_HID
// 87 was SERIAL
// 88 was SERIAL_IMPL
// 89 was SHARED_DMA
DDK_PROTOCOL_DEF(CLOCK,                   90,   "clock", PF_NOPUB)
DDK_PROTOCOL_DEF(CLOCK_IMPL,              91,   "clock-impl", 0)
DDK_PROTOCOL_DEF(INTEL_GPU_CORE,          92,   "intel-gpu-core", PF_NOPUB)
DDK_PROTOCOL_DEF(IOMMU,                   93,   "iommu", PF_NOPUB)
DDK_PROTOCOL_DEF(NAND,                    94,   "nand", PF_NOPUB)
DDK_PROTOCOL_DEF(RAW_NAND,                95,   "rawnand", PF_NOPUB)
DDK_PROTOCOL_DEF(MAILBOX,                 97,   "mailbox", PF_NOPUB)
DDK_PROTOCOL_DEF(SCPI,                    98,   "scpi", PF_NOPUB)
DDK_PROTOCOL_DEF(BACKLIGHT,               99,   "backlight", PF_NOPUB)
// 100 was AMLOGIC_CANVAS
DDK_PROTOCOL_DEF(SKIP_BLOCK,              101,  "skip-block", 0)
DDK_PROTOCOL_DEF(ETH_BOARD,               102,  "ethernet-board", PF_NOPUB)
DDK_PROTOCOL_DEF(ETH_MAC,                 103,  "ethernet-mac", PF_NOPUB)
DDK_PROTOCOL_DEF(QMI_TRANSPORT,           104,  "qmi-transport", PF_NOPUB)
DDK_PROTOCOL_DEF(MIPI_CSI,                105,  "mipi-csi", PF_NOPUB)
DDK_PROTOCOL_DEF(GDC,                     106,  "gdc", PF_NOPUB)
DDK_PROTOCOL_DEF(GE2D,                    107,  "ge2d", PF_NOPUB)
DDK_PROTOCOL_DEF(LIGHT,                   108,  "light", 0)
DDK_PROTOCOL_DEF(DSI_IMPL,                109,  "dsi-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(POWER_IMPL,              110,  "power-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(USB_PHY,                 111,  "usb-phy", PF_NOPUB)
DDK_PROTOCOL_DEF(NNA,                     113,  "nna", PF_NOPUB)
// Protocol definition at garnet/magma/src/magma_util/platform/zircon/zircon_platform_ioctl.h
DDK_PROTOCOL_DEF(GPU,                     114, "gpu", PF_NOPUB)
DDK_PROTOCOL_DEF(RTC,                     115, "rtc", 0)
// 116 was TEE
// 117 was vsock
DDK_PROTOCOL_DEF(SYSMEM,                  118, "sysmem", PF_NOPUB)
DDK_PROTOCOL_DEF(MLG,                     119, "mlg", PF_NOPUB)
DDK_PROTOCOL_DEF(ZXCRYPT,                 120, "zxcrypt", PF_NOPUB)
DDK_PROTOCOL_DEF(SPI,                     121, "spi", 0)
DDK_PROTOCOL_DEF(SPI_IMPL,                122, "spi-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(SECURE_MEM,              123, "securemem", 0)
DDK_PROTOCOL_DEF(DEVHOST_TEST,            124, "tdh", PF_NOPUB)
// 125 was SERIAL_IMPL_ASYNC
DDK_PROTOCOL_DEF(AT_TRANSPORT,            126, "at-transport", PF_NOPUB)
// 127 was pwm
DDK_PROTOCOL_DEF(PWM_IMPL,                128, "pwm-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(CPU_CTRL,                129, "cpu-ctrl", 0)
DDK_PROTOCOL_DEF(NETWORK_DEVICE,          130, "network", PF_NOPUB)
DDK_PROTOCOL_DEF(NETWORK_DEVICE_IMPL,     131, "network-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(MAC_ADDR_IMPL,           132, "network-mac-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(OT_RADIO,                133, "ot-radio", 0)
DDK_PROTOCOL_DEF(INPUTREPORT_INJECT,      134, "input-report-inject", PF_NOPUB)
// 135 was USB_HCI_TEST
DDK_PROTOCOL_DEF(ACPI_DEVICE,             136, "acpi-device", PF_NOPUB)
DDK_PROTOCOL_DEF(VIRTUALBUS_TEST,         137, "virtual-bus-test", 0)
DDK_PROTOCOL_DEF(TEST_ASIX_FUNCTION,      138, "test-asix-function", 0)
DDK_PROTOCOL_DEF(AUDIO_INPUT,             140, "audio-input", 0)
DDK_PROTOCOL_DEF(AUDIO_OUTPUT,            141, "audio-output", 0)
// 142 was aml-ram
DDK_PROTOCOL_DEF(GPU_PERFORMANCE_COUNTERS, 143, "gpu-performance-counters", PF_NOPUB)
// 144 was display-clamprgb-impl
DDK_PROTOCOL_DEF(TEMPERATURE,             145, "temperature", 0)
// 146 was vreg
DDK_PROTOCOL_DEF(ADC,                     147, "adc", 0)
// 148 was dsi
DDK_PROTOCOL_DEF(BT_VENDOR,               149, "bt-vendor", PF_NOPUB)
DDK_PROTOCOL_DEF(DSI_BASE,                150, "dsi-base", PF_NOPUB)
// 151 was power-sensor
DDK_PROTOCOL_DEF(REGISTERS,               152, "registers", 0)
DDK_PROTOCOL_DEF(DAI,                     153, "dai", 0)
DDK_PROTOCOL_DEF(GOLDFISH_SYNC,           154, "goldfish-sync", 0)
DDK_PROTOCOL_DEF(RADAR,                   155, "radar", 0)
DDK_PROTOCOL_DEF(ARM_MALI,                156, "arm-mali", PF_NOPUB)
DDK_PROTOCOL_DEF(GPU_DEPENDENCY_INJECTION, 158, "gpu-dependency-injection", PF_NOPUB)
DDK_PROTOCOL_DEF(TPM_IMPL,                159, "tpm-impl", PF_NOPUB)
DDK_PROTOCOL_DEF(TPM,                     160, "tpm", 0)
DDK_PROTOCOL_DEF(CHROMEOS_ACPI,           161, "chromeos-acpi", PF_NOPUB)
DDK_PROTOCOL_DEF(CTAP,                    162, "ctap", PF_NOPUB)
DDK_PROTOCOL_DEF(AML_MAILBOX,             163, "aml-mailbox", PF_NOPUB)
// 164 was aml-dsp
// 165 was adb
// Out-of-order (or added later).
DDK_PROTOCOL_DEF(USB_INTERFACE_ASSOCIATION, 166, "usb-interface-association", PF_NOPUB)
// 167 was fastboot
DDK_PROTOCOL_DEF(WLAN_FACTORY,            168,   "wlan-factory", PF_NOPUB)
// 170 was fan
DDK_PROTOCOL_DEF(AUDIO_COMPOSITE,         171, "audio-composite", 0)
// 172 was trippoint
DDK_PROTOCOL_DEF(SUSPEND_HAL,             173, "suspend", PF_NOPUB)
DDK_PROTOCOL_DEF(MALI_UTIL,               174, "mali-util", PF_NOPUB)
DDK_PROTOCOL_DEF(HRTIMER,                 175, "hrtimer", 0)
#undef DDK_PROTOCOL_DEF
#endif

#undef SRC_LIB_DDK_INCLUDE_LIB_DDK_PROTODEFS_H_
#endif  // SRC_LIB_DDK_INCLUDE_LIB_DDK_PROTODEFS_H_
