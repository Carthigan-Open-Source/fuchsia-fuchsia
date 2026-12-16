// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/emulator"
	"go.fuchsia.dev/fuchsia/tools/emulator/emulatortest"
)

// Most stringent set of permission, which should still enable serial logs
var cmdline = []string{
	"console.shell=false",
	"kernel.enable-debugging-syscalls=false",
	"kernel.enable-serial-syscalls=output-only",
}

func TestSerialLogsAvailable(t *testing.T) {
	distro := emulatortest.UnpackFrom(t, emulatortest.TestDataDir(t), emulator.DistributionParams{
		Emulator: emulator.Qemu,
	})
	arch := distro.TargetCPU()
	device := emulator.DefaultVirtualDevice(string(arch))
	device.KernelArgs = append(device.KernelArgs, cmdline...)
	device.Drive = nil

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	i := distro.NewInstance(ctx, device)
	i.Start()

	// Wait for a log from driver framework (driver framework is just one of the many modules
	// routed to serial logs).
	i.WaitForLogMessage("driver_manager main loop is running")
}
