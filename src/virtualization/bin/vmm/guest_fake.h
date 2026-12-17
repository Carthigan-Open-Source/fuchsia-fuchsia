// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_VIRTUALIZATION_BIN_VMM_GUEST_FAKE_H_
#define SRC_VIRTUALIZATION_BIN_VMM_GUEST_FAKE_H_

#include "src/virtualization/bin/vmm/guest.h"

// Test-only Guest double that accepts IO trap registrations without calling
// zx_guest_set_trap(), allowing hermetic unit tests to initialize devices
// without HypervisorResource, VmexResource, or hardware virtualization.
class GuestFake : public Guest {
 public:
  using Guest::CreateMapping;

  zx_status_t CreateMapping(TrapType type, uint64_t addr, size_t size, uint64_t offset,
                            IoHandler* handler, async_dispatcher_t* dispatcher) override {
    return ZX_OK;
  }
};

#endif  // SRC_VIRTUALIZATION_BIN_VMM_GUEST_FAKE_H_
