// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"fmt"
	"maps"
	"os"
	"regexp"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/emulator"
	"go.fuchsia.dev/fuchsia/tools/emulator/emulatortest"
)

const (
	// Ports 1..4 are dual-speed USB 2.0/3.0; ports 5..8 are USB 2.0 only.
	// Use MSI instead of MSI-X: when IMAN.IE transitions from 0 to 1, QEMU
	// 11.0.2's xhci_intr_update calls intr_raise before msix_vector_use, which
	// silently drops a pending MSI-X interrupt while clearing IMAN.IP and
	// leaving ERDP.EHB set.
	xhciDeviceArg = "qemu-xhci,id=xhci,p2=8,p3=4,msix=off,msi=on"

	vidPIDCCID    = "08E6:4433"
	vidPIDKbd     = "0627:0001"
	vidPIDHub     = "0409:55AA"
	vidPIDStorage = "46F4:0001"

	lsusbHeader    = "ID    VID:PID   SPEED  MANUFACTURER PRODUCT"
	busReadyMarker = "UsbHciSetBusInterface completed"

	usbDiskSizeBytes = 10 * 1024 * 1024
	pollTimeout      = 90 * time.Second
	// Allow enough time for a single boot or blktest run under ASan/UBSan or
	// TCG while still failing before Go's 5m -test.timeout panic.
	captureTimeout = 2 * time.Minute
	cleanupGrace   = 15 * time.Second
	pollInterval   = 500 * time.Millisecond
)

var (
	// Matches a device row from `lsusb`, e.g.:
	//   3438366625  08E6:4433  FULL  QEMU QEMU USB CCID
	lsusbLineRe = regexp.MustCompile(`^([0-9A-Za-z_-]+)\s+([0-9A-F]{4}:[0-9A-F]{4})\s+(FULL|LOW|HIGH|SUPER)\b`)
	// Matches the header line from `lsusb -t` for any max_depth >= 0, e.g.:
	//   ID    VID:PID   SPEED  MANUFACTURER PRODUCT
	//   ID        VID:PID   SPEED  MANUFACTURER PRODUCT
	lsusbTreeHeaderRe = regexp.MustCompile(`^ID    (?:    )*VID:PID   SPEED  MANUFACTURER PRODUCT$`)
	// Matches a device row from `lsusb -t`, capturing leading 4-space indentation, e.g.:
	//       004  08E6:4433  FULL   QEMU QEMU USB CCID
	lsusbTreeLineRe = regexp.MustCompile(`^( *)([0-9A-Za-z_-]+)\s+([0-9A-F]{4}:[0-9A-F]{4})\s+(FULL|LOW|HIGH|SUPER)\b`)
	mps0LineRe      = regexp.MustCompile(`^\s+bMaxPacketSize0\s+(\d+)\s*$`)
	serialLineRe    = regexp.MustCompile(`^\s+iSerialNumber\s+\d+\s+(.+?)\s*$`)
	lsblkLineRe     = regexp.MustCompile(`^([0-9]+)\s+10M\s+.*\blun0\b`)
	// Matches a zxsh `ls` entry, including "?" when metadata() fails mid-unplug.
	devfsEntryRe = regexp.MustCompile(`^[dcb?-]\s+\d+\s+\d+\s+(\S+)\s*$`)

	crashMarkers = []string{
		"ZIRCON KERNEL PANIC",
		"driver host crashed",
		"unexpected driver channel shutdown",
		"CRASH: process ",
		"ERROR: AddressSanitizer",
		"ERROR: LeakSanitizer",
		"ERROR: HWAddressSanitizer",
		"WARNING: ThreadSanitizer",
		"SUMMARY: UndefinedBehaviorSanitizer",
	}
)

type usbDeviceKey struct {
	vidPID string
	speed  string
}

type usbTreeNodeKey struct {
	vidPID       string
	speed        string
	depth        int
	parentVidPID string
}

type usbDescriptorKey struct {
	vidPID string
	speed  string
	mps0   int
	serial string
}

type xhciSession struct {
	emu      *emulatortest.Instance
	cancel   context.CancelFunc
	seq      int
	busReady bool
}

func startXhciEmulator(t *testing.T, extraArgs ...string) *xhciSession {
	t.Helper()
	distro := emulatortest.UnpackFrom(t, emulatortest.TestDataDir(t), emulator.DistributionParams{
		Emulator: emulator.Qemu,
	})
	arch := distro.TargetCPU()
	device := emulator.DefaultVirtualDevice(string(arch))
	device.KernelArgs = append(device.KernelArgs,
		"kernel.bypass-debuglog=true",
		// Override DefaultVirtualDevice's kernel.halt-on-panic=true so kernel
		// panics trigger a reboot instead of halting until the test timeout.
		"kernel.halt-on-panic=false",
	)

	// Exit immediately on guest reboot so a kernel panic or critical
	// driver-host crash fails fast instead of looping until the test timeout.
	args := append([]string{"-no-reboot"}, extraArgs...)
	ctx, cancel := context.WithCancel(t.Context())
	t.Cleanup(cancel)
	emu := distro.NewInstance(ctx, device, emulator.WithArgs(args...))
	emu.Start()

	s := &xhciSession{emu: emu, cancel: cancel}
	s.captureUntil(t, "console.shell: enabled")
	return s
}

func cappedTimeout(t *testing.T, limit time.Duration) time.Duration {
	if deadline, ok := t.Deadline(); ok {
		if remaining := time.Until(deadline) - cleanupGrace; remaining < limit {
			return remaining
		}
	}
	return limit
}

func (s *xhciSession) captureUntil(t *testing.T, stop string) []string {
	t.Helper()
	timeout := cappedTimeout(t, captureTimeout)
	if timeout <= 0 {
		s.cancel()
		t.Fatalf("no time remaining before test deadline to wait for %q", stop)
	}

	// CaptureLinesContaining blocks on ReadString until stop appears or QEMU
	// exits. Cancel the emulator context on timeout so a hung guest unblocks
	// before Go's -test.timeout panic and t.Cleanup still runs.
	var (
		mu       sync.Mutex
		finished bool
		timedOut bool
		captured bool
	)
	timer := time.AfterFunc(timeout, func() {
		mu.Lock()
		defer mu.Unlock()
		if !finished {
			timedOut = true
			s.cancel()
		}
	})
	stopTimer := func() bool {
		mu.Lock()
		finished = true
		didTimeout := timedOut
		mu.Unlock()
		timer.Stop()
		return didTimeout
	}
	defer func() {
		didTimeout := stopTimer()
		if didTimeout && !captured {
			t.Errorf("timed out after %s waiting for %q in serial output", timeout, stop)
		} else if !captured {
			t.Errorf("emulator serial output ended unexpectedly before %q (with -no-reboot, a kernel panic, driver-host crash, or guest reboot exits QEMU with EOF; check serial output above)", stop)
		}
	}()

	lines := s.emu.CaptureLinesContaining("", stop)
	didTimeout := stopTimer()
	captured = true
	for _, line := range lines {
		if strings.Contains(line, busReadyMarker) {
			s.busReady = true
		}
		for _, marker := range crashMarkers {
			if strings.Contains(line, marker) {
				t.Fatalf("unexpected crash in serial output (matched %q): %s", marker, strings.TrimSpace(line))
			}
		}
	}
	if didTimeout {
		// The timer already called s.cancel() and is terminating QEMU; fail
		// here (after checking crashMarkers) so a later command does not
		// report the resulting EOF as a guest crash or reboot.
		t.Fatalf("timed out after %s waiting for %q (emulator canceled just as output matched)", timeout, stop)
	}
	return lines
}

func (s *xhciSession) waitForBusReady(t *testing.T) {
	t.Helper()
	if !s.busReady {
		s.captureUntil(t, busReadyMarker)
	}
}

func (s *xhciSession) runCommand(t *testing.T, cmd string) []string {
	t.Helper()
	s.seq++
	// Split the sentinel across a quote so the echoed command line does not match.
	marker := fmt.Sprintf("XHCI_CMD_DONE_%d", s.seq)
	s.emu.RunCommand(fmt.Sprintf(`%s; echo "XHCI_CMD_DONE_"%d`, cmd, s.seq))
	return s.captureUntil(t, marker)
}

func formatLines(lines []string) string {
	trimmed := make([]string, len(lines))
	for i, raw := range lines {
		trimmed[i] = strings.TrimRight(raw, "\r\n")
	}
	return strings.Join(trimmed, "\n")
}

func isLsusbErrorLine(line string) bool {
	// lsusb prints per-device FIDL timeout failures as "Error: ..." on stderr
	// and omits the device row, so treat those runs as incomplete and retry.
	return strings.HasPrefix(line, "Error:") || strings.HasPrefix(line, "ERROR:")
}

func parseLsusb(lines []string) (map[usbDeviceKey]int, bool) {
	counts := make(map[usbDeviceKey]int)
	sawHeader := false
	for _, raw := range lines {
		line := strings.TrimRight(raw, "\r\n")
		if line == lsusbHeader {
			sawHeader = true
			continue
		}
		if isLsusbErrorLine(line) {
			return nil, false
		}
		if m := lsusbLineRe.FindStringSubmatch(line); m != nil {
			counts[usbDeviceKey{vidPID: m[2], speed: m[3]}]++
		}
	}
	return counts, sawHeader
}

func parseLsusbVerbose(lines []string) (map[usbDescriptorKey]int, bool) {
	counts := make(map[usbDescriptorKey]int)
	sawHeader := false
	var cur *usbDescriptorKey
	var hasMPS0, hasSerial bool
	flush := func() {
		if cur != nil && hasMPS0 && hasSerial {
			counts[*cur]++
		}
		cur = nil
		hasMPS0 = false
		hasSerial = false
	}
	for _, raw := range lines {
		line := strings.TrimRight(raw, "\r\n")
		if line == lsusbHeader {
			sawHeader = true
			continue
		}
		if isLsusbErrorLine(line) {
			return nil, false
		}
		if m := lsusbLineRe.FindStringSubmatch(line); m != nil {
			flush()
			cur = &usbDescriptorKey{vidPID: m[2], speed: m[3]}
			continue
		}
		if cur == nil {
			continue
		}
		if m := mps0LineRe.FindStringSubmatch(line); m != nil {
			if mps0, err := strconv.Atoi(m[1]); err == nil {
				cur.mps0 = mps0
				hasMPS0 = true
			}
		} else if m := serialLineRe.FindStringSubmatch(line); m != nil {
			cur.serial = m[1]
			hasSerial = true
		}
	}
	flush()
	return counts, sawHeader
}

func parseLsusbTree(lines []string) (map[usbTreeNodeKey]int, bool) {
	counts := make(map[usbTreeNodeKey]int)
	sawHeader := false
	var stack []string
	for _, raw := range lines {
		line := strings.TrimRight(raw, "\r\n")
		if isLsusbErrorLine(line) {
			return nil, false
		}
		if lsusbTreeHeaderRe.MatchString(line) {
			sawHeader = true
			stack = stack[:0]
			continue
		}
		if !sawHeader {
			continue
		}
		if m := lsusbTreeLineRe.FindStringSubmatch(line); m != nil {
			indent := len(m[1])
			if indent%4 != 0 {
				return nil, false
			}
			depth := indent / 4
			if depth > len(stack) {
				return nil, false
			}
			parentVidPID := ""
			if depth > 0 {
				parentVidPID = stack[depth-1]
			}
			vidPID := m[3]
			counts[usbTreeNodeKey{
				vidPID:       vidPID,
				speed:        m[4],
				depth:        depth,
				parentVidPID: parentVidPID,
			}]++
			stack = append(stack[:depth], vidPID)
		}
	}
	return counts, sawHeader
}

func (s *xhciSession) countDevfsUsbDevices(t *testing.T) (int, bool, []string) {
	t.Helper()
	lines := s.runCommand(t, `ls /dev/class/usb-device && echo "LSDEV_"OK`)
	count := 0
	ok := false
	for _, raw := range lines {
		line := strings.TrimRight(raw, "\r\n")
		if line == "LSDEV_OK" {
			ok = true
			continue
		}
		if devfsEntryRe.MatchString(line) {
			count++
		}
	}
	return count, ok, lines
}

func waitForLsusbMap[K comparable](t *testing.T, s *xhciSession, cmd, label string, parse func([]string) (map[K]int, bool), want map[K]int) {
	t.Helper()
	deadline := time.Now().Add(pollTimeout)
	var last map[K]int
	var lastOK bool
	for {
		lines := s.runCommand(t, cmd)
		last, lastOK = parse(lines)
		if lastOK && maps.Equal(last, want) {
			return
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for %s (ok=%v):\n got: %v\nwant: %v\nlast output:\n%s", label, lastOK, last, want, formatLines(lines))
		}
		time.Sleep(pollInterval)
	}
}

// waitForUsbDevices polls plain `lsusb` until the flat device inventory matches
// want; callers verifying hub-to-child topology use waitForUsbTree. It also
// cross-checks /dev/class/usb-device so lsusb's 200 ms watcher timeout cannot
// make a still-present device look removed on a slow host.
func (s *xhciSession) waitForUsbDevices(t *testing.T, want map[usbDeviceKey]int) {
	t.Helper()
	wantTotal := 0
	for _, n := range want {
		wantTotal += n
	}
	deadline := time.Now().Add(pollTimeout)
	for {
		lines := s.runCommand(t, "lsusb")
		got, ok := parseLsusb(lines)
		devfsChecked := false
		devfsCount := -1
		devfsOK := false
		var devfsLines []string
		if ok && maps.Equal(got, want) {
			devfsChecked = true
			devfsCount, devfsOK, devfsLines = s.countDevfsUsbDevices(t)
			if devfsOK && devfsCount == wantTotal {
				return
			}
		}
		if time.Now().After(deadline) {
			devfsStatus := "not checked"
			if devfsChecked {
				devfsStatus = fmt.Sprintf("ok=%v count=%d want=%d\nlast devfs output:\n%s", devfsOK, devfsCount, wantTotal, formatLines(devfsLines))
			}
			t.Fatalf("timed out waiting for lsusb devices (ok=%v):\n got: %v\nwant: %v\nlast output:\n%s\ndevfs: %s", ok, got, want, formatLines(lines), devfsStatus)
		}
		time.Sleep(pollInterval)
	}
}

func (s *xhciSession) waitForUsbTree(t *testing.T, want map[usbTreeNodeKey]int) {
	t.Helper()
	waitForLsusbMap(t, s, "lsusb -t", "lsusb -t tree", parseLsusbTree, want)
}

func (s *xhciSession) waitForDescriptors(t *testing.T, vidPID string, want map[usbDescriptorKey]int) {
	t.Helper()
	waitForLsusbMap(t, s, "lsusb -v -d "+vidPID, "descriptors on "+vidPID, parseLsusbVerbose, want)
}

func (s *xhciSession) waitForUsbBlockDevice(t *testing.T) string {
	t.Helper()
	deadline := time.Now().Add(pollTimeout)
	for {
		lines := s.runCommand(t, "lsblk")
		for _, raw := range lines {
			line := strings.TrimRight(raw, "\r\n")
			if m := lsblkLineRe.FindStringSubmatch(line); m != nil {
				return m[1]
			}
		}
		if time.Now().After(deadline) {
			t.Fatalf("timed out waiting for 10M lun0 USB block device in lsblk\nlast output:\n%s", formatLines(lines))
		}
		time.Sleep(pollInterval)
	}
}

func (s *xhciSession) runBlktest(t *testing.T, blockID string) {
	t.Helper()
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

func createTempDisk(t *testing.T, size int64) string {
	t.Helper()
	f, err := os.CreateTemp(t.TempDir(), "usb-blktest-disk")
	if err != nil {
		t.Fatal(err)
	}
	if err := f.Truncate(size); err != nil {
		f.Close()
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
	return f.Name()
}
