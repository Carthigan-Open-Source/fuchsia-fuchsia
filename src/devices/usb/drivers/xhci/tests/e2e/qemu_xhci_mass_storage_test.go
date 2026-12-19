// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Verifies that the xHCI driver enumerates a SuperSpeed USB mass-storage
// device and completes bulk storage I/O against QEMU's qemu-xhci controller
// without crashing or rebooting.

package main

import (
	"fmt"
	"strings"
	"testing"
)

// TestQemuXhciMassStorage boots a separate VM because attaching usb-storage
// alongside all five devices in TestQemuXhciBootEnumeration exceeds the
// colocated xHCI driver host's default 20-thread allow_sync_calls dispatcher
// limit, failing both the sixth device and block_server session creation
// (https://fxbug.dev/597476593).
func TestQemuXhciMassStorage(t *testing.T) {
	diskPath := createTempDisk(t, usbDiskSizeBytes)

	s := startXhciEmulator(
		t,
		"-device", xhciDeviceArg,
		"-drive", fmt.Sprintf("if=none,id=usb-disk,file=%s,format=raw", diskPath),
		// SuperSpeed mass storage (bMaxPacketSize0 = 9, i.e. 2^9 = 512 bytes).
		"-device", "usb-storage,id=storage,bus=xhci.0,port=1,drive=usb-disk,removable=on,serial=storage",
	)

	s.waitForUsbDevices(t, map[usbDeviceKey]int{
		{vidPID: vidPIDStorage, speed: "SUPER"}: 1,
	})
	s.waitForDescriptors(t, vidPIDStorage, map[usbDescriptorKey]int{
		{vidPID: vidPIDStorage, speed: "SUPER", mps0: 9, serial: "storage"}: 1,
	})

	blockID := s.waitForUsbBlockDevice(t)
	lines := s.runCommand(t, fmt.Sprintf(
		`blktest -d /block/%s/fuchsia.storage.block.Block && echo "BLKTEST_"OK || echo "BLKTEST_"FAIL`,
		blockID,
	))
	var sawPassed, sawFailed, sawOK bool
	for _, line := range lines {
		if strings.Contains(line, "[  PASSED  ]") {
			sawPassed = true
		}
		if strings.Contains(line, "[  FAILED  ]") {
			sawFailed = true
		}
		if strings.Contains(line, "BLKTEST_OK") {
			sawOK = true
		}
	}
	if !sawOK || !sawPassed || sawFailed {
		t.Fatalf("blktest failed on /block/%s (ok=%v passed=%v failed=%v)\noutput:\n%s", blockID, sawOK, sawPassed, sawFailed, formatLines(lines))
	}
}
