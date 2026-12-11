// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"fmt"
	"regexp"
	"strconv"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/emulator"
	"go.fuchsia.dev/fuchsia/tools/emulator/emulatortest"
)

var (
	driverBarRe = regexp.MustCompile(`PCI_QEMU_TEST 00:10\.0 pci-testdev bar(\d+) addr=0x([0-9a-fA-F]+)`)
	lspciBarRe  = regexp.MustCompile(`Region\s+(\d+):\s+.*\bat\s+0x([0-9a-fA-F]+)`)
)

func parseLspciBars(lines []string) (map[int]uint64, error) {
	bars := make(map[int]uint64)
	for _, line := range lines {
		m := lspciBarRe.FindStringSubmatch(line)
		if m == nil {
			continue
		}
		bar, err := strconv.Atoi(m[1])
		if err != nil {
			return nil, fmt.Errorf("invalid BAR index in %q: %w", line, err)
		}
		addr, err := strconv.ParseUint(m[2], 16, 64)
		if err != nil {
			return nil, fmt.Errorf("invalid BAR address in %q: %w", line, err)
		}
		bars[bar] = addr
	}
	return bars, nil
}

func TestPciQemu(t *testing.T) {
	distro := emulatortest.UnpackFrom(t, emulatortest.TestDataDir(t), emulator.DistributionParams{
		Emulator: emulator.Qemu,
	})
	arch := distro.TargetCPU()
	device := emulator.DefaultVirtualDevice(string(arch))
	// Flush early kernel logs before userspace starts so they do not interleave with serial commands.
	device.KernelArgs = append(device.KernelArgs, "kernel.bypass-debuglog=true")

	emu := distro.NewInstance(t.Context(), device, emulator.WithArgs("-device", "pci-testdev,addr=10.0,membar=1M,membar-backed=on"))
	emu.Start()

	lines := emu.CaptureLinesContaining("", "PCI_QEMU_TEST 00:10.0 pci-testdev DONE")

	shellReady := false
	driverBars := make(map[int]uint64)
	for _, line := range lines {
		if strings.Contains(line, "console.shell: enabled") {
			shellReady = true
		}
		if !strings.Contains(line, "PCI_QEMU_TEST ") {
			continue
		}
		if strings.Contains(line, " FAIL ") {
			t.Errorf("driver check failed: %s", strings.TrimSpace(line))
		}
		if strings.Contains(line, "PCI_QEMU_TEST 00:10.0 pci-testdev DONE") && !strings.HasSuffix(strings.TrimSpace(line), " fail=0") {
			t.Errorf("driver reported nonzero failures: %s", strings.TrimSpace(line))
		}
		if m := driverBarRe.FindStringSubmatch(line); m != nil {
			bar, err := strconv.Atoi(m[1])
			if err != nil {
				t.Fatalf("invalid BAR index in %q: %v", line, err)
			}
			addr, err := strconv.ParseUint(m[2], 16, 64)
			if err != nil {
				t.Fatalf("invalid BAR address in %q: %v", line, err)
			}
			driverBars[bar] = addr
		}
	}
	if len(driverBars) == 0 {
		t.Fatal("driver logged no BAR addresses for 00:10.0")
	}

	if !shellReady {
		emu.WaitForLogMessage("console.shell: enabled")
	}
	emu.RunCommand(`lspci -v 00:10.0; echo "LSPCI_"DONE`)
	lspciLines := emu.CaptureLinesContaining("", "LSPCI_DONE")
	lspciBars, err := parseLspciBars(lspciLines)
	if err != nil {
		t.Fatalf("parseLspciBars failed: %v", err)
	}
	if len(lspciBars) != len(driverBars) {
		t.Fatalf("BAR count mismatch: driver logged %v, lspci reported %v", driverBars, lspciBars)
	}
	for bar, driverAddr := range driverBars {
		lspciAddr, ok := lspciBars[bar]
		if !ok {
			t.Errorf("BAR %d logged by driver (%#x) missing from lspci output", bar, driverAddr)
			continue
		}
		if lspciAddr != driverAddr {
			t.Errorf("BAR %d address mismatch: driver=%#x lspci=%#x", bar, driverAddr, lspciAddr)
		}
	}
}
