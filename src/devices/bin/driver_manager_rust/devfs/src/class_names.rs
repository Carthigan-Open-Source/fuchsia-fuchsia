// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use phf::{phf_map, phf_set};

pub struct ServiceEntry {
    pub state: State,
    pub service_name: &'static str,
    pub member_name: &'static str,
}

pub enum State {
    Devfs,
    DevfsAndService,
}

// When removing an entry here, first remove any `capabilities[].devfs_class`
// declarations referencing it in driver `.dml` manifests (including external
// repositories) and `program.devfs_class_names` in raw `.cml` manifests for
// cross-repo soft-transition safety.
// LINT.IfChange(devfs_class_names)
pub static CLASS_NAME_TO_SERVICE: phf::Map<&'static str, ServiceEntry> = phf_map! {
    "acpi" => ServiceEntry { state: State::Devfs, service_name: "", member_name: "" },
    "adc" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.adc.Service",
        member_name: "device",
    },
    "audio-composite" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.audio.CompositeConnectorService",
        member_name: "composite_connector",
    },
    "audio-input" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.audio.StreamConfigConnectorInputService",
        member_name: "stream_config_connector",
    },
    "audio-output" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.audio.StreamConfigConnectorOutputService",
        member_name: "stream_config_connector",
    },
    "battery" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.power.battery.InfoService",
        member_name: "device",
    },
    "clock-impl" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.clock.measure.Service",
        member_name: "measurer",
    },
    "codec" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.audio.CodecConnectorService",
        member_name: "codec_connector",
    },
    "cpu-ctrl" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.cpu.ctrl.Service",
        member_name: "device",
    },
    "dai" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.audio.DaiConnectorService",
        member_name: "dai_connector",
    },
    "devfs_service_test" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.services.test.Device",
        member_name: "control",
    },
    "display-coordinator" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.display.Service",
        member_name: "provider",
    },
    "goldfish-address-space" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.goldfish.AddressSpaceService",
        member_name: "device",
    },
    "goldfish-control" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.goldfish.ControlService",
        member_name: "device",
    },
    "goldfish-pipe" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.goldfish.ControllerService",
        member_name: "device",
    },
    "goldfish-sync" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.goldfish.SyncService",
        member_name: "device",
    },
    "gpio" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.pin.DebugService",
        member_name: "device",
    },
    "gpu" => ServiceEntry {
        state: State::Devfs,
        service_name: "fuchsia.gpu.magma.Service",
        member_name: "device",
    },
    "hrtimer" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.hrtimer.Service",
        member_name: "device",
    },
    "i2c" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.i2c.Service",
        member_name: "device",
    },
    "input" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.input.Service",
        member_name: "controller",
    },
    "light" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.light.LightService",
        member_name: "light",
    },
    "media-codec" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.mediacodec.Service",
        member_name: "device",
    },
    "midi" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.midi.Service",
        member_name: "controller",
    },
    "ot-radio" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.lowpan.spinel.Service",
        member_name: "device_setup",
    },
    "power-sensor" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.power.sensor.Service",
        member_name: "device",
    },
    "power" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.powersource.Service",
        member_name: "source",
    },
    "radar" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.radar.Service",
        member_name: "device",
    },
    "registers" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.registers.Service",
        member_name: "device",
    },
    "rtc" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.rtc.Service",
        member_name: "device",
    },
    "sdio" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.sdio.DriverService",
        member_name: "device",
    },
    "securemem" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.securemem.Service",
        member_name: "device",
    },
    "serial" => ServiceEntry { state: State::Devfs, service_name: "", member_name: "" },
    "skip-block" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.skipblock.Service",
        member_name: "skipblock",
    },
    "spi" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.spi.ControllerService",
        member_name: "device",
    },
    "temperature" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.temperature.Service",
        member_name: "device",
    },
    "test" => ServiceEntry { state: State::Devfs, service_name: "", member_name: "" },
    "test-asix-function" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.ax88179.Service",
        member_name: "hooks",
    },
    "thermal" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.thermal.Service",
        member_name: "device",
    },
    "tpm" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.tpm.Service",
        member_name: "device",
    },
    "usb-device" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.usb.device.Service",
        member_name: "device",
    },
    "usb-tester" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.usb.tester.Service",
        member_name: "device",
    },
    "virtual-bus-test" => ServiceEntry {
        state: State::DevfsAndService,
        service_name: "fuchsia.hardware.usb.virtualbustest.Service",
        member_name: "device",
    },
};
// LINT.ThenChange(
//   //src/devices/bin/driver_manager/devfs/class_names.h:devfs_class_names,
//   //src/devices/tools/dmlc/src/devfs.rs:devfs_class_names,
// )

// LINT.IfChange(devfs_class_policies)
pub static CLASSES_THAT_ASSUME_ORDERING: phf::Set<&'static str> = phf_set! {
    "adc",
    "goldfish-address-space",
    "goldfish-control",
    "goldfish-pipe",
    "ot-radio",
    "temperature",
    "thermal",
};

pub static CLASSES_THAT_ALLOW_TOPOLOGICAL_PATH: phf::Set<&'static str> = phf_set! {
    "devfs_service_test",
};
// LINT.ThenChange(//src/devices/bin/driver_manager/devfs/class_names.h:devfs_class_policies)

// Transitional allowlist of devfs class names permitted for drivers that do not
// declare `program.devfs_class_names` in their component manifest.
// LINT.IfChange(devfs_transition_allowlist)
pub static TRANSITION_ALLOWLIST: phf::Set<&'static str> = phf_set! {
    "acpi",
    "acpi-device",
    "adc",
    "aml-mailbox",
    "at-transport",
    "audio",
    "audio-composite",
    "audio-input",
    "audio-output",
    "backlight",
    "battery",
    "block",
    "bt-gatt-svc",
    "bt-hci",
    "bt-host",
    "bt-transport",
    "bt-vendor",
    "camera",
    "chromeos-acpi",
    "clock-impl",
    "codec",
    "cpu-ctrl",
    "ctap",
    "dai",
    "device",
    "display-coordinator",
    "driver_runner_test",
    "dsi-base",
    "ethernet",
    "ethernet-impl",
    "framebuffer",
    "goldfish-address-space",
    "goldfish-control",
    "goldfish-pipe",
    "goldfish-sync",
    "gpio",
    "gpu",
    "gpu-dependency-injection",
    "gpu-performance-counters",
    "gpu-thermal",
    "hidbus",
    "hrtimer",
    "i2c",
    "i2c-impl",
    "input",
    "input-report-inject",
    "intel-gpu-core",
    "intel-hda",
    "intel-hda-codec",
    "intel-hda-dsp",
    "iommu",
    "isp",
    "light",
    "mali-util",
    "media-codec",
    "midi",
    "mlg",
    "nand",
    "network",
    "ot-radio",
    "pci",
    "platform-dev",
    "power",
    "power-sensor",
    "pty",
    "pwm",
    "pwm-impl",
    "qmi-transport",
    "radar",
    "rawnand",
    "registers",
    "rtc",
    "sdhci",
    "sdio",
    "sdmmc",
    "securemem",
    "serial",
    "skip-block",
    "spi",
    "spi-impl",
    "suspend",
    "sysmem",
    "tdh",
    "temperature",
    "test",
    "test-asix-function",
    "test-compat-child",
    "test-power-child",
    "thermal",
    "tpm",
    "tpm-impl",
    "usb-cache-test",
    "usb-dbc",
    "usb-dci",
    "usb-device",
    "usb-function",
    "usb-hci",
    "usb-hci-test",
    "usb-peripheral",
    "usb-phy",
    "usb-tester",
    "usb-virtual-bus",
    "virtual-bus-test",
    "virtual-camera-factory",
    "virtual_audio",
    "wlan-factory",
    "wlan-fullmac",
    "wlan-fullmac-impl",
    "wlan-softmac",
    "zxcrypt",
};
// LINT.ThenChange(//src/devices/bin/driver_manager/devfs/class_names.h:devfs_transition_allowlist)
