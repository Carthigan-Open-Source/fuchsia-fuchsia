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
	driverBarRe = regexp.MustCompile(`PCI_QEMU_TEST (\S+) \S+ bar(\d+) addr=0x([0-9a-fA-F]+)`)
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

	devices := []struct {
		bdf  string
		name string
	}{
		{bdf: "00:10.0", name: "pci-testdev"},
		{bdf: "00:11.0", name: "virtio-balloon"},
		{bdf: "00:12.0", name: "edu"},
		{bdf: "00:13.0", name: "e1000e"},
	}

	emu := distro.NewInstance(
		t.Context(),
		device,
		emulator.WithArgs(
			"-device", "pci-testdev,addr=10.0,membar=1M,membar-backed=on",
			"-device", "virtio-balloon-pci,addr=11.0,disable-legacy=on,vectors=4",
			"-device", "edu,addr=12.0,dma_mask=0xffffffffffffffff",
			"-device", "e1000e,addr=13.0",
		),
	)
	emu.Start()

	shellReady := false
	seenDone := make(map[string]bool)
	driverBars := make(map[string]map[int]uint64)
	for len(seenDone) < len(devices) {
		batch := emu.CaptureLinesContaining("", "PCI_QEMU_TEST ")
		for _, line := range batch {
			if strings.Contains(line, "console.shell: enabled") {
				shellReady = true
			}
			if !strings.Contains(line, "PCI_QEMU_TEST ") {
				continue
			}
			if strings.Contains(line, " FAIL ") {
				t.Errorf("driver check failed: %s", strings.TrimSpace(line))
			}
			for _, dev := range devices {
				donePrefix := fmt.Sprintf("PCI_QEMU_TEST %s %s DONE", dev.bdf, dev.name)
				if strings.Contains(line, donePrefix) {
					seenDone[dev.bdf] = true
					if !strings.HasSuffix(strings.TrimSpace(line), " fail=0") {
						t.Errorf("driver reported nonzero failures: %s", strings.TrimSpace(line))
					}
				}
			}
			if m := driverBarRe.FindStringSubmatch(line); m != nil {
				bdf := m[1]
				bar, err := strconv.Atoi(m[2])
				if err != nil {
					t.Fatalf("invalid BAR index in %q: %v", line, err)
				}
				addr, err := strconv.ParseUint(m[3], 16, 64)
				if err != nil {
					t.Fatalf("invalid BAR address in %q: %v", line, err)
				}
				if driverBars[bdf] == nil {
					driverBars[bdf] = make(map[int]uint64)
				}
				driverBars[bdf][bar] = addr
			}
		}
	}

	if !shellReady {
		emu.WaitForLogMessage("console.shell: enabled")
	}
	for _, dev := range devices {
		bars := driverBars[dev.bdf]
		if len(bars) == 0 {
			t.Errorf("driver logged no BAR addresses for %s", dev.bdf)
			continue
		}
		emu.RunCommand(fmt.Sprintf(`lspci -v %s; echo "LSPCI_"DONE`, dev.bdf))
		lspciLines := emu.CaptureLinesContaining("", "LSPCI_DONE")
		lspciBars, err := parseLspciBars(lspciLines)
		if err != nil {
			t.Errorf("parseLspciBars(%s) failed: %v", dev.bdf, err)
			continue
		}
		if len(lspciBars) != len(bars) {
			t.Errorf("%s BAR count mismatch: driver logged %v, lspci reported %v", dev.bdf, bars, lspciBars)
			continue
		}
		for bar, driverAddr := range bars {
			lspciAddr, ok := lspciBars[bar]
			if !ok {
				t.Errorf("%s BAR %d logged by driver (%#x) missing from lspci output", dev.bdf, bar, driverAddr)
				continue
			}
			if lspciAddr != driverAddr {
				t.Errorf("%s BAR %d address mismatch: driver=%#x lspci=%#x", dev.bdf, bar, driverAddr, lspciAddr)
			}
		}
	}
}
