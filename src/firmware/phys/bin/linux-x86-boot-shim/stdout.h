// Copyright 2021 The Fuchsia Authors
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT

#ifndef SRC_FIRMWARE_PHYS_BIN_LINUX_X86_BOOT_SHIM_STDOUT_H_
#define SRC_FIRMWARE_PHYS_BIN_LINUX_X86_BOOT_SHIM_STDOUT_H_

#include <lib/uart/all.h>

#include <ktl/string_view.h>

// If `cmdline` provides 'kernel.serial=' override `uart_config` is replaced by the provided
// configuration. Otherwise, `uart_config` is left unchanged.
void UartFromCmdLine(ktl::string_view cmdline, uart::all::Config<>& uart_config);

#endif  // SRC_FIRMWARE_PHYS_BIN_LINUX_X86_BOOT_SHIM_STDOUT_H_
