// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Verifies that the xHCI driver handles runtime USB hotplug and unplug across
// speeds, hubs, and repeated cycles against QEMU's qemu-xhci controller
// without crashing, leaking resources, or rebooting.

package main

import (
	"fmt"
	"strings"
	"testing"
	"time"
)

const (
	lsblkHeader   = "ID  SIZE TYPE"
	hotplugCycles = 6
)

// waitForNoUsbBlockDevice waits until no live 10M lun0 row appears in lsblk
// and lsblk does not report an open error for blockID (which would mean it
// skipped that entry). Before fshost finishes unpublishing /block/<id>, an
// unplugged device can also appear as a blank row once its backing Block
// service closes.
func (s *xhciSession) waitForNoUsbBlockDevice(t *testing.T, blockID string) {
	t.Helper()
	openErrPrefix := fmt.Sprintf("Error opening /block/%s:", blockID)
	deadline := time.Now().Add(pollTimeout)
	for {
		lines := s.runCommand(t, "lsblk")
		sawHeader := false
		found := false
		sawOpenErr := false
		for _, raw := range lines {
			line := strings.TrimRight(raw, "\r\n")
			if strings.HasPrefix(line, lsblkHeader) {
				sawHeader = true
			}
			if lsblkLineRe.MatchString(line) {
				found = true
			}
			if strings.Contains(line, openErrPrefix) {
				sawOpenErr = true
			}
		}
		if sawHeader && !found && !sawOpenErr {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for USB block device /block/%s to disappear from lsblk (header=%v found=%v openErr=%v)\nlast output:\n%s", blockID, sawHeader, found, sawOpenErr, formatLines(lines))
		}
		time.Sleep(pollInterval)
	}
}

func testSingleDeviceHotplug(t *testing.T, s *xhciSession, qmp *qmpClient) {
	singleDevices := []struct {
		id   string
		args map[string]any
		desc usbDescriptorKey
	}{
		{
			id: "ccid-fs",
			args: map[string]any{
				"driver": "usb-ccid",
				"id":     "ccid-fs",
				"bus":    "xhci.0",
				"port":   "2",
				"serial": "ccid-fs",
			},
			desc: usbDescriptorKey{vidPID: vidPIDCCID, speed: "FULL", mps0: 64, serial: "ccid-fs"},
		},
		{
			id: "kbd-fs",
			args: map[string]any{
				"driver":      "usb-kbd",
				"id":          "kbd-fs",
				"bus":         "xhci.0",
				"port":        "3",
				"usb_version": 1,
				"serial":      "kbd-fs",
			},
			desc: usbDescriptorKey{vidPID: vidPIDKbd, speed: "FULL", mps0: 8, serial: "kbd-fs"},
		},
		{
			id: "kbd-hs",
			args: map[string]any{
				"driver":      "usb-kbd",
				"id":          "kbd-hs",
				"bus":         "xhci.0",
				"port":        "4",
				"usb_version": 2,
				"serial":      "kbd-hs",
			},
			desc: usbDescriptorKey{vidPID: vidPIDKbd, speed: "HIGH", mps0: 64, serial: "kbd-hs"},
		},
	}
	for _, dev := range singleDevices {
		t.Logf("single-device hotplug: %s", dev.id)
		qmp.deviceAdd(t, dev.args)
		s.waitForUsbDevices(t, map[usbDeviceKey]int{
			{vidPID: dev.desc.vidPID, speed: dev.desc.speed}: 1,
		})
		s.waitForDescriptors(t, dev.desc.vidPID, map[usbDescriptorKey]int{dev.desc: 1})
		qmp.deviceDel(t, dev.id)
		s.waitForUsbDevices(t, nil)
	}
}

// testMassStorageHotplug exercises SuperSpeed mass storage plug, descriptor
// and block-device checks, unplug, and re-plug over the same -blockdev
// backend, running blktest on re-plug to verify bulk data I/O after teardown.
func testMassStorageHotplug(t *testing.T, s *xhciSession, qmp *qmpClient) {
	for i := range 2 {
		serial := fmt.Sprintf("storage-%d", i)
		t.Logf("mass-storage hotplug: %s", serial)
		qmp.deviceAdd(t, map[string]any{
			"driver":    "usb-storage",
			"id":        "storage",
			"bus":       "xhci.0",
			"port":      "1",
			"drive":     "usb-disk",
			"removable": true,
			"serial":    serial,
		})
		s.waitForUsbDevices(t, map[usbDeviceKey]int{
			{vidPID: vidPIDStorage, speed: "SUPER"}: 1,
		})
		s.waitForDescriptors(t, vidPIDStorage, map[usbDescriptorKey]int{
			{vidPID: vidPIDStorage, speed: "SUPER", mps0: 9, serial: serial}: 1,
		})
		blockID := s.waitForUsbBlockDevice(t)
		if i == 1 {
			s.runBlktest(t, blockID)
		}
		qmp.deviceDel(t, "storage")
		s.waitForUsbDevices(t, nil)
		s.waitForNoUsbBlockDevice(t, blockID)
	}
}

// testHubHotplug attaches and removes a downstream Full-Speed child alone,
// then re-attaches it and removes the hub while the child is still connected.
func testHubHotplug(t *testing.T, s *xhciSession, qmp *qmpClient) {
	t.Log("hub hotplug: attach hub")
	qmp.deviceAdd(t, map[string]any{
		"driver": "usb-hub",
		"id":     "hub",
		"bus":    "xhci.0",
		"port":   "5",
		"ports":  4,
	})
	hubOnly := map[usbDeviceKey]int{{vidPID: vidPIDHub, speed: "FULL"}: 1}
	hubAndChild := map[usbDeviceKey]int{
		{vidPID: vidPIDHub, speed: "FULL"}:  1,
		{vidPID: vidPIDCCID, speed: "FULL"}: 1,
	}
	s.waitForUsbDevices(t, hubOnly)

	cases := []struct {
		serial       string
		deleteID     string
		extraDeleted []string
		wantAfter    map[usbDeviceKey]int
	}{
		{serial: "ccid-hub-1", deleteID: "ccid-hub", wantAfter: hubOnly},
		{serial: "ccid-hub-2", deleteID: "hub", extraDeleted: []string{"ccid-hub"}, wantAfter: nil},
	}
	for _, tc := range cases {
		t.Logf("hub hotplug: %s (delete %s)", tc.serial, tc.deleteID)
		qmp.deviceAdd(t, map[string]any{
			"driver": "usb-ccid",
			"id":     "ccid-hub",
			"bus":    "xhci.0",
			"port":   "5.1",
			"serial": tc.serial,
		})
		s.waitForUsbDevices(t, hubAndChild)
		s.waitForDescriptors(t, vidPIDCCID, map[usbDescriptorKey]int{
			{vidPID: vidPIDCCID, speed: "FULL", mps0: 64, serial: tc.serial}: 1,
		})
		qmp.deviceDel(t, tc.deleteID, tc.extraDeleted...)
		s.waitForUsbDevices(t, tc.wantAfter)
	}
}

// testRepeatedHotplugCycles creates and destroys more than 20 allow_sync_calls
// dispatchers in total, catching dispatcher, slot, and teardown leaks in the
// colocated xHCI driver host.
func testRepeatedHotplugCycles(t *testing.T, s *xhciSession, qmp *qmpClient) {
	loopWant := map[usbDeviceKey]int{
		{vidPID: vidPIDCCID, speed: "FULL"}: 1,
		{vidPID: vidPIDKbd, speed: "FULL"}:  1,
	}
	for i := range hotplugCycles {
		t.Logf("repeated hotplug cycle %d/%d", i+1, hotplugCycles)
		qmp.deviceAdd(t, map[string]any{
			"driver": "usb-ccid",
			"id":     "ccid-loop",
			"bus":    "xhci.0",
			"port":   "2",
			"serial": fmt.Sprintf("ccid-loop-%d", i),
		})
		qmp.deviceAdd(t, map[string]any{
			"driver":      "usb-kbd",
			"id":          "kbd-loop",
			"bus":         "xhci.0",
			"port":        "3",
			"usb_version": 1,
			"serial":      fmt.Sprintf("kbd-loop-%d", i),
		})
		s.waitForUsbDevices(t, loopWant)
		qmp.deviceDel(t, "ccid-loop")
		qmp.deviceDel(t, "kbd-loop")
		s.waitForUsbDevices(t, nil)
	}
}

func TestQemuXhciHotplug(t *testing.T) {
	diskPath := createTempDisk(t, usbDiskSizeBytes)
	qmpSock := newQMPSocketPath(t)

	s := startXhciEmulator(
		t,
		"-qmp", fmt.Sprintf("unix:%s,server=on,wait=off", qmpSock),
		"-device", xhciDeviceArg,
		// Use -blockdev rather than -drive if=none so QEMU keeps the backend
		// alive across device_del of usb-storage.
		"-blockdev", fmt.Sprintf("driver=file,node-name=usb-disk-file,filename=%s", diskPath),
		"-blockdev", "driver=raw,node-name=usb-disk,file=usb-disk-file",
	)
	// Wait for xhci and usb-bus to finish binding so subsequent device_add
	// calls target a running controller. Startup polling may still be active.
	s.waitForBusReady(t)
	qmp := dialQMP(t, qmpSock)
	s.waitForUsbDevices(t, nil)

	// Call phase helpers directly instead of t.Run because emulatortest.Instance
	// retains the parent *testing.T and calls t.Fatal on it, which must stay on
	// this test goroutine (and also stops later phases on the shared VM).
	testSingleDeviceHotplug(t, s, qmp)
	testMassStorageHotplug(t, s, qmp)
	testHubHotplug(t, s, qmp)
	testRepeatedHotplugCycles(t, s, qmp)
}
