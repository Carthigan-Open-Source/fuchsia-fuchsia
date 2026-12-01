// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_BIN_VMM_LINUX_H_
#define SRC_VIRTUALIZATION_BIN_VMM_LINUX_H_

#include <fuchsia/virtualization/cpp/fidl.h>

#include <fbl/unique_fd.h>

#include "src/virtualization/bin/vmm/dev_mem.h"
#include "src/virtualization/bin/vmm/device/phys_mem.h"
#include "src/virtualization/bin/vmm/guest.h"
#include "src/virtualization/bin/vmm/platform_device.h"

// Loads the kernel image read from `kernel_fd` into guest physical memory at
// `kernel_off`. Fails if the image, or the memory that the kernel reports
// needing from `kernel_off`, exceeds guest physical memory or includes
// `dtb_overlay_off`.
zx_status_t load_kernel(fbl::unique_fd kernel_fd, const PhysMem& phys_mem, uintptr_t kernel_off,
                        uintptr_t dtb_overlay_off);

zx_status_t setup_linux(fuchsia::virtualization::GuestConfig* cfg, const PhysMem& phys_mem,
                        const DevMem& dev_mem, const std::vector<GuestMemoryRegion>& guest_mem,
                        const std::vector<PlatformDevice*>& devices, uintptr_t* guest_ip,
                        uintptr_t* boot_ptr);

#endif  // SRC_VIRTUALIZATION_BIN_VMM_LINUX_H_
