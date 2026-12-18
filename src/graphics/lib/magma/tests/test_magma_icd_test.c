// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <stdint.h>

extern uint32_t vk_icdNegotiateLoaderICDInterfaceVersion(uint32_t* supported_version);

int main(void) {
  uint32_t supported_version = 0;
  return vk_icdNegotiateLoaderICDInterfaceVersion(&supported_version) == 0 ? 0 : 1;
}
