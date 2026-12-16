// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fidl_fuchsia_hardware_usb_peripheral as peripheral;

// LINT.IfChange(usb_function_descriptors)
// Communication Class (CDC)
pub const USB_CLASS_COMM: u8 = 0x02;
pub const USB_CDC_SUBCLASS_ETHERNET: u8 = 0x06;
pub const USB_CDC_PROTOCOL_NONE: u8 = 0x00;

// Miscellaneous Class (RNDIS)
pub const USB_CLASS_MISC: u8 = 0xef;
pub const USB_SUBCLASS_MISC_RNDIS: u8 = 0x04;
pub const USB_PROTOCOL_RNDIS_ETHERNET: u8 = 0x01;

// Mass Storage Class (UMS)
pub const USB_CLASS_MSC: u8 = 0x08;
pub const USB_SUBCLASS_MSC_SCSI: u8 = 0x06;
pub const USB_PROTOCOL_MSC_BULK_ONLY: u8 = 0x50;

// Vendor Specific Class (Zero function, ADB, Fastboot, VSOCK)
pub const USB_CLASS_VENDOR: u8 = 0xff;
pub const USB_SUBCLASS_TEST: u8 = 0x00;
pub const USB_PROTOCOL_SOURCESINK: u8 = 0x01;
pub const USB_PROTOCOL_LOOPBACK: u8 = 0x02;
pub const USB_SUBCLASS_ADB: u8 = 0x42;
pub const USB_PROTOCOL_ADB: u8 = 0x01;
pub const USB_PROTOCOL_FASTBOOT: u8 = 0x03;
pub const USB_SUBCLASS_VSOCK: u8 = 0x43;
pub const USB_PROTOCOL_VSOCK: u8 = 0x00;

pub const CDC_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_COMM,
        interface_subclass: USB_CDC_SUBCLASS_ETHERNET,
        interface_protocol: USB_CDC_PROTOCOL_NONE,
    };

pub const RNDIS_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_MISC,
        interface_subclass: USB_SUBCLASS_MISC_RNDIS,
        interface_protocol: USB_PROTOCOL_RNDIS_ETHERNET,
    };

pub const UMS_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_MSC,
        interface_subclass: USB_SUBCLASS_MSC_SCSI,
        interface_protocol: USB_PROTOCOL_MSC_BULK_ONLY,
    };

pub const SOURCESINK_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_VENDOR,
        interface_subclass: USB_SUBCLASS_TEST,
        interface_protocol: USB_PROTOCOL_SOURCESINK,
    };

pub const LOOPBACK_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_VENDOR,
        interface_subclass: USB_SUBCLASS_TEST,
        interface_protocol: USB_PROTOCOL_LOOPBACK,
    };

pub const ADB_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_VENDOR,
        interface_subclass: USB_SUBCLASS_ADB,
        interface_protocol: USB_PROTOCOL_ADB,
    };

pub const FASTBOOT_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_VENDOR,
        interface_subclass: USB_SUBCLASS_ADB,
        interface_protocol: USB_PROTOCOL_FASTBOOT,
    };

pub const VSOCK_BRIDGE_FUNCTION_DESCRIPTOR: peripheral::FunctionDescriptor =
    peripheral::FunctionDescriptor {
        interface_class: USB_CLASS_VENDOR,
        interface_subclass: USB_SUBCLASS_VSOCK,
        interface_protocol: USB_PROTOCOL_VSOCK,
    };
// LINT.ThenChange(//src/devices/usb/drivers/usb-peripheral/config-parser.h:usb_function_descriptors)

// LINT.IfChange
// Standard Google USB Vendor and Product IDs (matching peripheral.h)
pub const GOOGLE_USB_VID: u16 = 0x18d1;
pub const GOOGLE_USB_CDC_PID: u16 = 0xa020;
pub const GOOGLE_USB_UMS_PID: u16 = 0xa021;
pub const GOOGLE_USB_FUNCTION_TEST_PID: u16 = 0xa022;
pub const GOOGLE_USB_CDC_AND_FUNCTION_TEST_PID: u16 = 0xa023;
pub const GOOGLE_USB_RNDIS_PID: u16 = 0xa024;
pub const GOOGLE_USB_ADB_PID: u16 = 0xa025;
pub const GOOGLE_USB_CDC_AND_ADB_PID: u16 = 0xa026;
pub const GOOGLE_USB_CDC_AND_FASTBOOT_PID: u16 = 0xa027;
pub const GOOGLE_USB_VSOCK_BRIDGE_PID: u16 = 0xa028;
pub const GOOGLE_USB_CDC_AND_VSOCK_BRIDGE_PID: u16 = 0xa029;
pub const GOOGLE_USB_ADB_AND_VSOCK_BRIDGE_PID: u16 = 0xa02a;
pub const GOOGLE_USB_CDC_AND_ADB_AND_VSOCK_BRIDGE_PID: u16 = 0xa02b;
pub const GOOGLE_USB_CDC_AND_ADB_AND_FASTBOOT_PID: u16 = 0xa02c;
pub const GOOGLE_USB_FASTBOOT_AND_VSOCK_BRIDGE_PID: u16 = 0xa02d;
pub const GOOGLE_USB_CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE_PID: u16 = 0xa02e;
pub const GOOGLE_USB_FASTBOOT_PID: u16 = 0x4ee0;
// LINT.ThenChange(
//   //src/devices/usb/drivers/usb-peripheral/config-parser.h,
//   //src/devices/usb/lib/usb/include/usb/peripheral.h,
//   //src/tests/end_to_end/usb/lib/fuchsia_usb_pids.json,
// )

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    struct FunctionTag: u8 {
        const CDC = 1 << 0;
        const UMS = 1 << 1;
        const RNDIS = 1 << 2;
        const ADB = 1 << 3;
        const FASTBOOT = 1 << 4;
        const TEST = 1 << 5;
        const VSOCK = 1 << 6;
    }
}

// LINT.IfChange(usb_product_names)
// Product name components in PID order (deterministic regardless of input order).
const PRODUCT_NAMES: [(FunctionTag, &str); 7] = [
    (FunctionTag::FASTBOOT, "Fastboot"),
    (FunctionTag::CDC, "CDC Ethernet"),
    (FunctionTag::UMS, "USB Mass Storage"),
    (FunctionTag::TEST, "USB Function Test"),
    (FunctionTag::RNDIS, "RNDIS Ethernet"),
    (FunctionTag::ADB, "ADB"),
    (FunctionTag::VSOCK, "VSOCK Bridge"),
];
// LINT.ThenChange(//src/devices/usb/drivers/usb-peripheral/config-parser.h:usb_product_names)

fn is_zero_function_descriptor(desc: &peripheral::FunctionDescriptor) -> bool {
    matches!(*desc, SOURCESINK_FUNCTION_DESCRIPTOR | LOOPBACK_FUNCTION_DESCRIPTOR)
}

fn descriptor_tag(desc: &peripheral::FunctionDescriptor) -> Option<FunctionTag> {
    match *desc {
        CDC_FUNCTION_DESCRIPTOR => Some(FunctionTag::CDC),
        UMS_FUNCTION_DESCRIPTOR => Some(FunctionTag::UMS),
        RNDIS_FUNCTION_DESCRIPTOR => Some(FunctionTag::RNDIS),
        ADB_FUNCTION_DESCRIPTOR => Some(FunctionTag::ADB),
        FASTBOOT_FUNCTION_DESCRIPTOR => Some(FunctionTag::FASTBOOT),
        VSOCK_BRIDGE_FUNCTION_DESCRIPTOR => Some(FunctionTag::VSOCK),
        SOURCESINK_FUNCTION_DESCRIPTOR | LOOPBACK_FUNCTION_DESCRIPTOR => Some(FunctionTag::TEST),
        _ => None,
    }
}

/// Derives the standard Google USB product ID and canonical product string for a set of
/// peripheral configurations, returning `None` if no standard Google PID covers the combination.
pub fn derive_pid_and_product(
    configs: &[Vec<peripheral::FunctionDescriptor>],
) -> Option<(u16, String)> {
    // Only Zero function allows multi-configuration; all other composite PIDs require a single
    // configuration.
    let is_zero_function = match configs {
        [c1] => matches!(c1.as_slice(), [f] if is_zero_function_descriptor(f)),
        [c1, c2] => match (c1.as_slice(), c2.as_slice()) {
            ([f1], [f2]) => {
                is_zero_function_descriptor(f1) && is_zero_function_descriptor(f2) && f1 != f2
            }
            _ => false,
        },
        _ => false,
    };

    if configs.len() > 1 && !is_zero_function {
        return None;
    }

    let mut tag = FunctionTag::empty();
    for desc in configs.iter().flatten() {
        tag |= descriptor_tag(desc)?;
    }

    let total_functions: usize = configs.iter().map(Vec::len).sum();
    // Prevent duplicate functions (e.g. cdc,cdc or cdc,cdc,adb) from matching standard 1:1
    // composite PIDs.
    if !is_zero_function && tag.bits().count_ones() as usize != total_functions {
        return None;
    }

    let pid = match tag {
        FunctionTag::CDC => GOOGLE_USB_CDC_PID,
        FunctionTag::UMS => GOOGLE_USB_UMS_PID,
        FunctionTag::RNDIS => GOOGLE_USB_RNDIS_PID,
        FunctionTag::ADB => GOOGLE_USB_ADB_PID,
        FunctionTag::FASTBOOT => GOOGLE_USB_FASTBOOT_PID,
        FunctionTag::TEST => GOOGLE_USB_FUNCTION_TEST_PID,
        FunctionTag::VSOCK => GOOGLE_USB_VSOCK_BRIDGE_PID,
        t if t == (FunctionTag::CDC | FunctionTag::TEST) => GOOGLE_USB_CDC_AND_FUNCTION_TEST_PID,
        t if t == (FunctionTag::CDC | FunctionTag::ADB) => GOOGLE_USB_CDC_AND_ADB_PID,
        t if t == (FunctionTag::ADB | FunctionTag::VSOCK) => GOOGLE_USB_ADB_AND_VSOCK_BRIDGE_PID,
        t if t == (FunctionTag::CDC | FunctionTag::VSOCK) => GOOGLE_USB_CDC_AND_VSOCK_BRIDGE_PID,
        t if t == (FunctionTag::CDC | FunctionTag::FASTBOOT) => GOOGLE_USB_CDC_AND_FASTBOOT_PID,
        t if t == (FunctionTag::FASTBOOT | FunctionTag::VSOCK) => {
            GOOGLE_USB_FASTBOOT_AND_VSOCK_BRIDGE_PID
        }
        t if t == (FunctionTag::CDC | FunctionTag::ADB | FunctionTag::VSOCK) => {
            GOOGLE_USB_CDC_AND_ADB_AND_VSOCK_BRIDGE_PID
        }
        t if t == (FunctionTag::CDC | FunctionTag::ADB | FunctionTag::FASTBOOT) => {
            GOOGLE_USB_CDC_AND_ADB_AND_FASTBOOT_PID
        }
        t if t == (FunctionTag::CDC | FunctionTag::FASTBOOT | FunctionTag::VSOCK) => {
            GOOGLE_USB_CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE_PID
        }
        _ => return None,
    };

    let mut product = String::new();
    for &(flag, name) in &PRODUCT_NAMES {
        if tag.contains(flag) {
            if !product.is_empty() {
                product.push_str(" & ");
            }
            product.push_str(name);
        }
    }

    Some((pid, product))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_derive_standard_and_composite_pids() {
        let cases: &[(&[&[peripheral::FunctionDescriptor]], u16, &str)] = &[
            (&[&[CDC_FUNCTION_DESCRIPTOR]], GOOGLE_USB_CDC_PID, "CDC Ethernet"),
            (&[&[UMS_FUNCTION_DESCRIPTOR]], GOOGLE_USB_UMS_PID, "USB Mass Storage"),
            (&[&[RNDIS_FUNCTION_DESCRIPTOR]], GOOGLE_USB_RNDIS_PID, "RNDIS Ethernet"),
            (&[&[ADB_FUNCTION_DESCRIPTOR]], GOOGLE_USB_ADB_PID, "ADB"),
            (&[&[FASTBOOT_FUNCTION_DESCRIPTOR]], GOOGLE_USB_FASTBOOT_PID, "Fastboot"),
            (
                &[&[SOURCESINK_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_FUNCTION_TEST_PID,
                "USB Function Test",
            ),
            (&[&[LOOPBACK_FUNCTION_DESCRIPTOR]], GOOGLE_USB_FUNCTION_TEST_PID, "USB Function Test"),
            (
                &[&[SOURCESINK_FUNCTION_DESCRIPTOR], &[LOOPBACK_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_FUNCTION_TEST_PID,
                "USB Function Test",
            ),
            (&[&[VSOCK_BRIDGE_FUNCTION_DESCRIPTOR]], GOOGLE_USB_VSOCK_BRIDGE_PID, "VSOCK Bridge"),
            (
                &[&[CDC_FUNCTION_DESCRIPTOR, SOURCESINK_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_CDC_AND_FUNCTION_TEST_PID,
                "CDC Ethernet & USB Function Test",
            ),
            (
                &[&[ADB_FUNCTION_DESCRIPTOR, CDC_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_CDC_AND_ADB_PID,
                "CDC Ethernet & ADB",
            ),
            (
                &[&[VSOCK_BRIDGE_FUNCTION_DESCRIPTOR, ADB_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_ADB_AND_VSOCK_BRIDGE_PID,
                "ADB & VSOCK Bridge",
            ),
            (
                &[&[VSOCK_BRIDGE_FUNCTION_DESCRIPTOR, CDC_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_CDC_AND_VSOCK_BRIDGE_PID,
                "CDC Ethernet & VSOCK Bridge",
            ),
            (
                &[&[CDC_FUNCTION_DESCRIPTOR, FASTBOOT_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_CDC_AND_FASTBOOT_PID,
                "Fastboot & CDC Ethernet",
            ),
            (
                &[&[VSOCK_BRIDGE_FUNCTION_DESCRIPTOR, FASTBOOT_FUNCTION_DESCRIPTOR]],
                GOOGLE_USB_FASTBOOT_AND_VSOCK_BRIDGE_PID,
                "Fastboot & VSOCK Bridge",
            ),
            (
                &[&[
                    VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
                    ADB_FUNCTION_DESCRIPTOR,
                    CDC_FUNCTION_DESCRIPTOR,
                ]],
                GOOGLE_USB_CDC_AND_ADB_AND_VSOCK_BRIDGE_PID,
                "CDC Ethernet & ADB & VSOCK Bridge",
            ),
            (
                &[&[
                    ADB_FUNCTION_DESCRIPTOR,
                    FASTBOOT_FUNCTION_DESCRIPTOR,
                    CDC_FUNCTION_DESCRIPTOR,
                ]],
                GOOGLE_USB_CDC_AND_ADB_AND_FASTBOOT_PID,
                "Fastboot & CDC Ethernet & ADB",
            ),
            (
                &[&[
                    VSOCK_BRIDGE_FUNCTION_DESCRIPTOR,
                    FASTBOOT_FUNCTION_DESCRIPTOR,
                    CDC_FUNCTION_DESCRIPTOR,
                ]],
                GOOGLE_USB_CDC_AND_FASTBOOT_AND_VSOCK_BRIDGE_PID,
                "Fastboot & CDC Ethernet & VSOCK Bridge",
            ),
        ];

        for &(configs, expected_pid, expected_product) in cases {
            let owned: Vec<Vec<_>> = configs.iter().map(|c| c.to_vec()).collect();
            assert_eq!(
                derive_pid_and_product(&owned),
                Some((expected_pid, expected_product.to_string())),
                "failed for configs: {owned:?}"
            );
        }
    }

    #[test]
    fn test_derive_rejects_invalid_and_unsupported_configs() {
        let invalid_cases: &[&[&[peripheral::FunctionDescriptor]]] = &[
            &[],
            &[&[]],
            &[&[CDC_FUNCTION_DESCRIPTOR, CDC_FUNCTION_DESCRIPTOR]],
            &[&[SOURCESINK_FUNCTION_DESCRIPTOR, LOOPBACK_FUNCTION_DESCRIPTOR]],
            &[&[SOURCESINK_FUNCTION_DESCRIPTOR], &[SOURCESINK_FUNCTION_DESCRIPTOR]],
            &[&[UMS_FUNCTION_DESCRIPTOR, VSOCK_BRIDGE_FUNCTION_DESCRIPTOR]],
            &[&[CDC_FUNCTION_DESCRIPTOR], &[ADB_FUNCTION_DESCRIPTOR]],
            &[
                &[CDC_FUNCTION_DESCRIPTOR, SOURCESINK_FUNCTION_DESCRIPTOR],
                &[LOOPBACK_FUNCTION_DESCRIPTOR],
            ],
            &[&[peripheral::FunctionDescriptor {
                interface_class: USB_CLASS_VENDOR,
                interface_subclass: USB_SUBCLASS_TEST,
                interface_protocol: 0x00,
            }]],
            &[&[peripheral::FunctionDescriptor {
                interface_class: USB_CLASS_VENDOR,
                interface_subclass: USB_SUBCLASS_TEST,
                interface_protocol: 0x03,
            }]],
            &[&[peripheral::FunctionDescriptor {
                interface_class: 0x12,
                interface_subclass: 0x34,
                interface_protocol: 0x56,
            }]],
        ];

        for &configs in invalid_cases {
            let owned: Vec<Vec<_>> = configs.iter().map(|c| c.to_vec()).collect();
            assert_eq!(derive_pid_and_product(&owned), None, "expected None for {owned:?}");
        }
    }
}
