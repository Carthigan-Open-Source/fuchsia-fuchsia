// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Verifies that the xHCI driver enumerates USB peripherals across speeds
// against QEMU's qemu-xhci controller without crashing or rebooting.

package main

import "testing"

func TestQemuXhciBootEnumeration(t *testing.T) {
	s := startXhciEmulator(
		t,
		"-device", xhciDeviceArg,
		// Full-Speed smartcard reader (bMaxPacketSize0 = 64).
		"-device", "usb-ccid,id=ccid-root,bus=xhci.0,port=2,serial=ccid-root",
		// Full-Speed keyboard (bMaxPacketSize0 = 8).
		"-device", "usb-kbd,id=kbd-fs,bus=xhci.0,port=3,usb_version=1,serial=kbd-fs",
		// High-Speed keyboard (bMaxPacketSize0 = 64).
		"-device", "usb-kbd,id=kbd-hs,bus=xhci.0,port=4,usb_version=2,serial=kbd-hs",
		// QEMU 11.0.2's usb-hub enumerates at Full-Speed (USB 1.10) and returns
		// a 10-byte hub descriptor for its default ports=8, short of the 11
		// bytes required for an 8-port hub (7-byte header plus two 2-byte
		// bitmaps). Use ports=4 so the hub binds and enumerates its child.
		"-device", "usb-hub,id=hub,bus=xhci.0,port=5,ports=4",
		"-device", "usb-ccid,id=ccid-hub,bus=xhci.0,port=5.1,serial=ccid-hub",
	)

	s.waitForUsbDevices(t, map[usbDeviceKey]int{
		{vidPID: vidPIDCCID, speed: "FULL"}: 2,
		{vidPID: vidPIDKbd, speed: "FULL"}:  1,
		{vidPID: vidPIDKbd, speed: "HIGH"}:  1,
		{vidPID: vidPIDHub, speed: "FULL"}:  1,
	})

	// Verify `lsusb -t` places all four root-port devices at depth 0 and the
	// hub-attached CCID reader at depth 1 under the hub.
	s.waitForUsbTree(t, map[usbTreeNodeKey]int{
		{vidPID: vidPIDCCID, speed: "FULL", depth: 0, parentVidPID: ""}:        1,
		{vidPID: vidPIDKbd, speed: "FULL", depth: 0, parentVidPID: ""}:         1,
		{vidPID: vidPIDKbd, speed: "HIGH", depth: 0, parentVidPID: ""}:         1,
		{vidPID: vidPIDHub, speed: "FULL", depth: 0, parentVidPID: ""}:         1,
		{vidPID: vidPIDCCID, speed: "FULL", depth: 1, parentVidPID: vidPIDHub}: 1,
	})

	// Confirm both the root-port and hub-attached Full-Speed CCID devices
	// enumerated with bMaxPacketSize0 = 64, and that both keyboards report
	// their expected EP0 max packet sizes and serial strings.
	s.waitForDescriptors(t, vidPIDCCID, map[usbDescriptorKey]int{
		{vidPID: vidPIDCCID, speed: "FULL", mps0: 64, serial: "ccid-root"}: 1,
		{vidPID: vidPIDCCID, speed: "FULL", mps0: 64, serial: "ccid-hub"}:  1,
	})
	s.waitForDescriptors(t, vidPIDKbd, map[usbDescriptorKey]int{
		{vidPID: vidPIDKbd, speed: "FULL", mps0: 8, serial: "kbd-fs"}:  1,
		{vidPID: vidPIDKbd, speed: "HIGH", mps0: 64, serial: "kbd-hs"}: 1,
	})
}
