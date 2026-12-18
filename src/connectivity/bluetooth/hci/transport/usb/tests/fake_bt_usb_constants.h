// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_CONSTANTS_H_
#define SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_CONSTANTS_H_

#include <cstddef>
#include <cstdint>

namespace bt_transport_usb {

constexpr uint16_t kTestVendorId = 0x18d1;
constexpr uint16_t kTestProductId = 0x5043;

// Bluetooth Core Spec v5.3, Vol 4, Part B, Section 2.1.1 USB class triple.
constexpr uint8_t kBtUsbClass = 0xE0;
constexpr uint8_t kBtUsbSubclass = 0x01;
constexpr uint8_t kBtUsbProtocol = 0x01;

constexpr uint16_t kIntrMaxPacketSize = 64;
constexpr uint16_t kBulkMaxPacketSize = 512;
constexpr uint16_t kIsocMaxPacketSize = 258;
constexpr size_t kBulkBufferSize = 1028;

// Number of non-zero alternate settings on the isochronous SCO interface (alt 0..4).
constexpr uint8_t kMaxIsocAltSetting = 4;

// Synthetic HCI command opcode instructing FakeBtUsbFunction to report the currently active SCO
// interface alternate setting in a synthetic Interrupt IN event.
constexpr uint8_t kGetScoAltSettingCommandOpcode = 0xFD;

// Synthetic HCI command opcode prefix instructing FakeBtUsbFunction to split its HCI event
// response across two Interrupt IN transfers to exercise event reassembly.
constexpr uint8_t kSplitEventCommandOpcode = 0xFE;

// Event code synthesized by FakeBtUsbFunction in response to HCI commands.
constexpr uint8_t kSyntheticEventCode = 0x0E;

}  // namespace bt_transport_usb

#endif  // SRC_CONNECTIVITY_BLUETOOTH_HCI_TRANSPORT_USB_TESTS_FAKE_BT_USB_CONSTANTS_H_
