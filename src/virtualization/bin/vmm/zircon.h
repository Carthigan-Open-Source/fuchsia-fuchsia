// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_BIN_VMM_ZIRCON_H_
#define SRC_VIRTUALIZATION_BIN_VMM_ZIRCON_H_

#include <fuchsia/virtualization/cpp/fidl.h>

#include <fbl/unique_fd.h>

#include "src/virtualization/bin/vmm/dev_mem.h"
#include "src/virtualization/bin/vmm/device/phys_mem.h"
#include "src/virtualization/bin/vmm/guest.h"
#include "src/virtualization/bin/vmm/platform_device.h"

// Loads the unified ZBI read from `zbi_fd` into guest physical memory as a
// kernel ZBI at `kernel_zbi_off` and a data ZBI at `data_zbi_off`, and stores
// the kernel's entry point in `guest_ip`. Fails if the kernel's memory
// reservation exceeds guest physical memory or includes `data_zbi_off`.
//
// `data_zbi_off` must not be less than `kernel_zbi_off`, or the data ZBI could
// overlap the reservation undetected. This aborts, rather than failing, if no
// valid item follows the ZBI's kernel item, or if the ZBI's headers at
// `kernel_zbi_off` or the data ZBI at `data_zbi_off` do not fit in guest
// physical memory.
zx_status_t read_unified_zbi(fbl::unique_fd zbi_fd, uintptr_t kernel_zbi_off,
                             uintptr_t data_zbi_off, const PhysMem& phys_mem, uintptr_t* guest_ip);

zx_status_t setup_zircon(fuchsia::virtualization::GuestConfig* cfg, const PhysMem& phys_mem,
                         const DevMem& dev_mem, const std::vector<GuestMemoryRegion>& guest_mem,
                         const std::vector<PlatformDevice*>& devices, uintptr_t* guest_ip,
                         uintptr_t* boot_ptr);

#endif  // SRC_VIRTUALIZATION_BIN_VMM_ZIRCON_H_
